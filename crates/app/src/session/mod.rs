//! Application session integration (T065).
//!
//! Bridges the GTK shell with the versioned workspace state store, the
//! crash-safe journal and recovery decisions in `rustpad-session`:
//!
//! * a private profile directory with a single-writer lease;
//! * background workspace-state and draft-journal writers;
//! * restore of clean tabs only when their files are available, with
//!   unavailable tabs parked and recovery content kept until saved or
//!   deliberately discarded;
//! * split views, independent per-view cursor/scroll positions, language
//!   choice, bookmarks and per-tab keys restored in order;
//! * one shared watcher and one draft record per document, even when it is
//!   shown in a split view.

use std::cell::{Cell, RefCell};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::Duration;

use rustpad_session::journal::{
    DraftId, DraftMeta, Journal, JournalStatus, JournalWriter, PendingSnapshot, RetentionPolicy,
    SkipReason, WriterEvent,
};
use rustpad_session::recovery::{
    apply_choice, draft_id_for, import_legacy, key_source, offer, ChoiceOutcome, RecoveredTab,
    RecoveryChoice, RecoveryOffer, TabContent,
};
use rustpad_session::state::{
    plan_restore, FileStamp, FsProbe, ParkedTab, SplitOrientation as StateSplit, StateStore,
    StateWriter, TabKey, TabState, TabStatus, ViewLayout, WorkspaceState,
};

use crate::encoding::{
    is_auto_detected_encoding, parse_encoding_label, DocumentEncoding, Encoding, OpenedDocument,
};
use crate::ports::{DocumentId, EditorEngine};
use crate::shell::{Shell, Tab, TabHost};
use rustpad_storage::files::FileState;

/// Default debounce for background journal snapshots.
pub const JOURNAL_DEBOUNCE: Duration = Duration::from_millis(120);

/// The private per-user profile. `XDG_STATE_HOME` wins when it is set,
/// non-empty and absolute; otherwise the XDG default below `$HOME` is used.
/// A relative `XDG_STATE_HOME` is ignored.
pub fn state_root() -> Option<PathBuf> {
    if let Some(base) = std::env::var_os("XDG_STATE_HOME").filter(|value| !value.is_empty()) {
        let p = PathBuf::from(base);
        if p.is_absolute() {
            return Some(p.join("rustpad"));
        }
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
        .map(|home| home.join(".local/state/rustpad"))
}

/// Single-writer lease for one private profile directory. The lease is an
/// OS advisory `flock`/`File::try_lock` on the stable regular file
/// `profile.lock`; the PID is written only for diagnostics. The lock is tied
/// to the open file description, so killing the holder releases it in the
/// kernel even though the file is never unlinked.
pub struct ProfileLease {
    path: PathBuf,
    _file: File,
}

impl ProfileLease {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Linux `O_NOFOLLOW`; the numeric value is stable across supported Linux
/// architectures (asm-generic and x86_64 both use 00400000).
#[cfg(target_os = "linux")]
const O_NOFOLLOW: i32 = 0o400000;

fn invalid_lock(path: &Path, what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("the profile lock {} is {what}", path.display()),
    )
}

/// Acquire the profile lease. Returns `Ok(None)` when another live instance
/// holds it. The stable regular `profile.lock` is never unlinked, including on
/// drop; only the kernel releases the advisory lock after the open file is
/// closed (or the process exits).
pub fn acquire_lock(root: &Path) -> io::Result<Option<ProfileLease>> {
    fs::create_dir_all(root)?;
    let root_meta = fs::symlink_metadata(root)?;
    if !root_meta.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the session directory is not a real directory",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(root, fs::Permissions::from_mode(0o700));
    }
    let path = root.join("profile.lock");
    match fs::symlink_metadata(&path) {
        Ok(meta) => {
            let file_type = meta.file_type();
            if file_type.is_symlink() {
                return Err(invalid_lock(&path, "a symlink"));
            }
            if !file_type.is_file() {
                return Err(invalid_lock(&path, "not a regular file"));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
        #[cfg(target_os = "linux")]
        options.custom_flags(O_NOFOLLOW);
    }
    let mut file = options.open(&path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(invalid_lock(&path, "not a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let current = fs::symlink_metadata(&path)?;
        if current.file_type().is_symlink()
            || !current.file_type().is_file()
            || current.dev() != meta.dev()
            || current.ino() != meta.ino()
        {
            return Err(invalid_lock(&path, "not the stable regular file"));
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }

    match file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
        Err(std::fs::TryLockError::Error(error)) => return Err(error),
    }

    let pid = std::process::id();
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    writeln!(file, "{pid}")?;
    file.sync_all()?;
    Ok(Some(ProfileLease { path, _file: file }))
}

/// What the writer confirmed durable for one draft.
struct ConfirmedDraft {
    source_revision: u64,
    meta: DraftMeta,
}

/// The journal metadata currently describing `tab`.
fn draft_meta(tab: &Tab) -> DraftMeta {
    let path = tab.path();
    DraftMeta {
        origin: path.clone(),
        title: tab.title(),
        encoding: Some(tab.document_encoding().save_encoding().label().to_owned()),
        // `None` is meaningful: the buffer was not loaded from the file
        // currently on disk (for example after Keep Local on a deleted file
        // or Reload Disk adopting bytes the file has since changed past).
        // Never replace an unknown base with a fresh fingerprint of the disk,
        // or recovery would misclassify the draft as an unsaved edit of the
        // current file and let a save overwrite the external version.
        base: tab.base_fingerprint(),
        // The codec of the bytes on disk stays separate from a pending
        // "Save with Encoding" conversion of the draft.
        disk_encoding: path
            .as_ref()
            .map(|_| tab.document_encoding().decoded_as().label().to_owned()),
    }
}

/// Live session runtime for one window profile.
pub struct SessionRuntime {
    root: PathBuf,
    state_store: Arc<StateStore>,
    state_writer: StateWriter,
    journal: Arc<Journal>,
    journal_writer: JournalWriter,
    journal_events: RefCell<Receiver<WriterEvent>>,
    recovery: RefCell<Option<RecoveryOffer>>,
    parked: RefCell<Vec<ParkedTab>>,
    workspace_root: RefCell<Option<PathBuf>>,
    folder_panel_hidden: Cell<Option<bool>>,
    last_error: RefCell<Option<String>>,
    /// Newest editor revision and metadata per draft confirmed durable by the
    /// writer. Metadata is part of the check because encoding/BOM, conflict
    /// base and rename updates do not advance the editor revision.
    confirmed: RefCell<std::collections::HashMap<DraftId, ConfirmedDraft>>,
    /// Declared last so both background writers are drained and joined before
    /// the profile lease is released.
    _lease: ProfileLease,
}

impl SessionRuntime {
    /// Open the private profile and spawn the background writers. Returns
    /// `Ok(None)` when another instance holds the profile lease.
    pub fn open(root: &Path) -> Result<Option<Self>, String> {
        let Some(lease) = acquire_lock(root).map_err(|error| error.to_string())? else {
            return Ok(None);
        };
        let state_store = Arc::new(StateStore::open(root).map_err(|error| error.to_string())?);
        let state_writer = StateWriter::spawn(Arc::clone(&state_store))
            .map_err(|error| format!("could not start the workspace writer: {error}"))?;
        let journal = Arc::new(
            Journal::open(root.join("journal"), RetentionPolicy::default())
                .map_err(|error| format!("could not open the draft journal: {error}"))?,
        );
        let (journal_writer, journal_events) =
            JournalWriter::spawn(Arc::clone(&journal), JOURNAL_DEBOUNCE)
                .map_err(|error| format!("could not start the journal writer: {error}"))?;
        Ok(Some(Self {
            root: root.to_path_buf(),
            state_store,
            state_writer,
            journal,
            journal_writer,
            journal_events: RefCell::new(journal_events),
            recovery: RefCell::new(None),
            parked: RefCell::new(Vec::new()),
            workspace_root: RefCell::new(None),
            folder_panel_hidden: Cell::new(None),
            last_error: RefCell::new(None),
            confirmed: RefCell::default(),
            _lease: lease,
        }))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn state_store(&self) -> &Arc<StateStore> {
        &self.state_store
    }

    pub fn journal(&self) -> &Arc<Journal> {
        &self.journal
    }

    pub fn recovery_offer(&self) -> Option<RecoveryOffer> {
        self.recovery.borrow().clone()
    }

    pub fn parked_tabs(&self) -> Vec<ParkedTab> {
        self.parked.borrow().clone()
    }

    pub fn journal_status(&self) -> JournalStatus {
        self.journal.status()
    }

    pub fn last_error(&self) -> Option<String> {
        self.last_error.borrow().clone()
    }

    pub fn workspace_root(&self) -> Option<PathBuf> {
        self.workspace_root.borrow().clone()
    }

    pub fn set_workspace_root(&self, root: Option<PathBuf>) {
        *self.workspace_root.borrow_mut() = root;
    }

    pub(crate) fn folder_panel_hidden(&self) -> Option<bool> {
        self.folder_panel_hidden.get()
    }

    pub(crate) fn set_folder_panel_hidden(&self, hidden: bool) {
        self.folder_panel_hidden.set(Some(hidden));
    }

    fn snapshot(&self, host: &TabHost) -> WorkspaceState {
        let mut state = capture_workspace(host);
        state.parked = self.parked.borrow().clone();
        state.workspace_root = self.workspace_root.borrow().clone();
        state.layout.folder_panel_hidden = self.folder_panel_hidden().unwrap_or_default();
        state.normalize();
        state
    }

    /// Submit the current shell state to the background state writer.
    pub fn submit_state(&self, host: &TabHost) {
        self.state_writer.submit(self.snapshot(host));
    }

    /// Persist the current workspace state only (no journal work).
    pub fn flush_state(&self, host: &TabHost) -> Result<(), String> {
        self.submit_state(host);
        self.state_writer
            .flush(Duration::from_secs(5))
            .inspect_err(|error| {
                *self.last_error.borrow_mut() = Some(error.clone());
            })
    }

    /// Persist the current state and flush the journal. Used at quit, never
    /// during ordinary editing.
    ///
    /// Every document that needs protection is queued here as well, so an
    /// edit whose idle-priority journal callback has not run yet (for example
    /// a keystroke and Ctrl+Q in the same input batch) is still written
    /// before the window closes. `Ok` only means the workspace state was
    /// recorded; use [`SessionRuntime::unprotected_tabs`] to learn whether
    /// every dirty text revision is durable.
    pub fn flush(&self, host: &TabHost) -> Result<(), String> {
        self.flush_state(host)?;
        for tab in host.tabs() {
            self.submit_journal(&tab);
        }
        self.journal_writer.flush();
        if let Some(warning) = self.poll_journal_events() {
            *self.last_error.borrow_mut() = Some(warning);
        }
        if let Some(message) = self.journal.status().user_message() {
            *self.last_error.borrow_mut() = Some(message.to_owned());
        }
        Ok(())
    }

    /// Whether `tab` holds text that only exists in memory unless journaled.
    fn needs_protection(tab: &Tab) -> bool {
        tab.is_dirty() || (tab.path().is_none() && !tab.engine().text().is_empty())
    }

    /// Tabs whose current editor revision and metadata are not confirmed as
    /// durable in the journal. Closing the window must ask before discarding
    /// these.
    pub fn unprotected_tabs(&self, host: &TabHost) -> Vec<Rc<Tab>> {
        let _ = self.poll_journal_events();
        let confirmed = self.confirmed.borrow();
        host.tabs()
            .into_iter()
            .filter(|tab| Self::needs_protection(tab))
            .filter(|tab| {
                let revision = tab.engine().version().revision.0;
                let meta = draft_meta(tab);
                !tab.draft_id()
                    .and_then(|id| confirmed.get(&id))
                    .is_some_and(|durable| {
                        durable.source_revision >= revision && durable.meta == meta
                    })
            })
            .collect()
    }

    /// Queue a durable snapshot of one dirty/untitled document. The journal
    /// writer coalesces bursts and the journal itself skips unchanged text.
    pub fn submit_journal(&self, tab: &Tab) {
        let text = tab.engine().text();
        if !Self::needs_protection(tab) {
            // Undoing back to the saved text (or clearing an untitled buffer)
            // makes the tab clean. Remove any recovery draft left by the
            // earlier edit so it cannot be resurrected after restart. The
            // clean revision itself is not discarded, because a conversion
            // made without advancing the editor revision must still journal.
            if tab.draft_id().is_some() {
                let through = tab.engine().version().revision.0.saturating_sub(1);
                self.discard_draft_through(tab, through);
            }
            return;
        }
        let id = tab.draft_id().unwrap_or_else(|| draft_id_for(tab.key()));
        tab.set_draft_id(Some(id));
        self.journal_writer.submit(PendingSnapshot {
            id,
            source_revision: tab.engine().version().revision.0,
            meta: draft_meta(tab),
            text,
        });
    }

    /// Mark the journal revisions covered by a successful save. The newest
    /// covered revision is retained in the bounded backup history.
    pub fn mark_saved(&self, tab: &Tab, source_revision: u64) {
        let id = tab.draft_id().unwrap_or_else(|| draft_id_for(tab.key()));
        // Any snapshot still queued for this draft was taken from the text
        // and metadata that this save just wrote; drop it before marking the
        // save so stale pre-save metadata cannot be re-journaled afterwards.
        self.journal_writer.cancel(id);
        let text = tab.engine().text();
        let meta = draft_meta(tab);
        if self
            .journal
            .mark_saved_snapshot(id, source_revision, &meta, &text)
            .is_ok()
        {
            // The save settled this draft. A later edit derives the same
            // identity from the tab key and journals again.
            tab.set_draft_id(None);
        }
    }

    /// Discard recovery content only after a deliberate discard.
    ///
    /// Only the revisions up to the tab's current editor revision are
    /// discarded. The tab keeps the same draft identity, so edits made after
    /// a Reload Disk or Discard and Reopen are journaled again and remain
    /// recoverable after a forced exit.
    pub fn discard_draft(&self, tab: &Tab) {
        let through = tab.engine().version().revision.0;
        self.discard_draft_through(tab, through);
    }

    fn discard_draft_through(&self, tab: &Tab, through: u64) {
        if let Some(id) = tab.draft_id() {
            self.journal_writer.cancel(id);
            if self.journal.discard_through(id, through).is_ok() {
                tab.set_draft_id(None);
            }
            self.confirmed.borrow_mut().remove(&id);
        }
    }

    /// Drain writer events on the GTK thread and return the latest health
    /// warning, if any.
    pub fn poll_journal_events(&self) -> Option<String> {
        let mut warning = None;
        let receiver = self.journal_events.borrow();
        let mut confirmed = self.confirmed.borrow_mut();
        while let Ok(event) = receiver.try_recv() {
            match event {
                WriterEvent::Confirmed {
                    id,
                    source_revision,
                    meta,
                    ..
                } => {
                    let entry = confirmed.entry(id).or_insert_with(|| ConfirmedDraft {
                        source_revision,
                        meta: meta.clone(),
                    });
                    if source_revision >= entry.source_revision {
                        entry.source_revision = source_revision;
                        entry.meta = meta;
                    }
                }
                // Both mean an equal or newer revision is already durable
                // (or already saved to the file itself). Only a confirmation
                // with matching metadata proves the current document state
                // is protected, especially for metadata-only updates.
                WriterEvent::Skipped {
                    id,
                    source_revision,
                    reason: SkipReason::Stale | SkipReason::AlreadySaved,
                    meta,
                } => match confirmed.get_mut(&id) {
                    Some(entry) if entry.meta == meta => {
                        entry.source_revision = entry.source_revision.max(source_revision);
                    }
                    Some(_) => {}
                    None => {
                        confirmed.insert(
                            id,
                            ConfirmedDraft {
                                source_revision,
                                meta,
                            },
                        );
                    }
                },
                WriterEvent::Skipped { .. } => {}
                WriterEvent::Failed { message, .. } => {
                    warning = Some(format!(
                        "Unsaved changes could not be protected ({message}). They are only kept in memory."
                    ));
                }
            }
        }
        warning
    }
}

/// Open the profile at `root`. A held or unusable profile returns `None` with
/// visible notices and leaves the original Save/Discard prompts in place.
pub fn open_at(root: &Path) -> (Option<Rc<SessionRuntime>>, Vec<String>) {
    match SessionRuntime::open(root) {
        Ok(Some(runtime)) => (Some(Rc::new(runtime)), Vec::new()),
        Ok(None) => (
            None,
            vec![format!(
                "Another RustPad instance is using the session profile at {}. \
                 Session recording is disabled; closing still asks before discarding edits.",
                root.display()
            )],
        ),
        Err(error) => (
            None,
            vec![format!(
                "Could not use the session profile at {}: {error}. \
                 Session recording is disabled; closing still asks before discarding edits.",
                root.display()
            )],
        ),
    }
}

fn orientation_to_state(orientation: rustpad_editor::split::SplitOrientation) -> StateSplit {
    match orientation {
        rustpad_editor::split::SplitOrientation::Horizontal => StateSplit::Horizontal,
        rustpad_editor::split::SplitOrientation::Vertical => StateSplit::Vertical,
    }
}

fn orientation_to_editor(
    orientation: StateSplit,
) -> Option<rustpad_editor::split::SplitOrientation> {
    match orientation {
        StateSplit::None => None,
        StateSplit::Horizontal => Some(rustpad_editor::split::SplitOrientation::Horizontal),
        StateSplit::Vertical => Some(rustpad_editor::split::SplitOrientation::Vertical),
    }
}

/// Capture tab, view, language, bookmark and split-layout state. Dirty text
/// belongs to the journal and is intentionally absent here.
pub fn capture_workspace(host: &TabHost) -> WorkspaceState {
    let tabs = host.tabs();
    let current = host.current();
    let active = current
        .as_ref()
        .and_then(|current| tabs.iter().find(|tab| tab.id() == current.id()))
        .map(|tab| tab.key());
    let active_tab = current.clone();
    let split = active_tab
        .as_ref()
        .and_then(|tab| tab.split_orientation())
        .map(orientation_to_state)
        .unwrap_or(StateSplit::None);
    // The layout record keeps the active tab's values for readers of older
    // snapshots; each tab record below carries its own direction and ratio.
    let ratio_permille = active_tab
        .as_ref()
        .and_then(|tab| tab.split_ratio_permille())
        .unwrap_or(rustpad_session::state::DEFAULT_SPLIT_RATIO);
    let focus_secondary = active_tab
        .as_ref()
        .and_then(|tab| tab.split_workspace())
        .map(|workspace| {
            let focused = workspace.focused().map(|pane| pane.id());
            let secondary = workspace.secondary().map(|pane| pane.id());
            focused.is_some() && focused == secondary
        })
        .unwrap_or(false);
    let layout = ViewLayout {
        split,
        ratio_permille,
        secondary: if split != StateSplit::None {
            active_tab.as_ref().map(|tab| tab.key())
        } else {
            None
        },
        focus_secondary,
        folder_panel_hidden: false,
        window: None,
    };
    let tabs = tabs
        .iter()
        .map(|tab| TabState {
            key: tab.key(),
            path: tab.path(),
            encoding: tab
                .path()
                .map(|_| tab.document_encoding().decoded_as().label().to_owned()),
            title: tab.title(),
            language: tab.language_choice(),
            primary: tab.view_state(false),
            secondary: tab.is_split().then_some(tab.view_state(true)),
            split: tab
                .split_orientation()
                .map(orientation_to_state)
                .unwrap_or(StateSplit::None),
            split_ratio: tab.split_ratio_permille(),
            bookmarks: tab.manual_bookmark_lines(),
            stamp: tab
                .path()
                .as_deref()
                .and_then(|path| FileStamp::of(path).ok()),
        })
        .collect();
    let mut state = WorkspaceState {
        tabs,
        active,
        layout,
        parked: Vec::new(),
        workspace_root: None,
    };
    state.normalize();
    state
}

fn apply_saved_tab_views(tab: &Tab, saved: &TabState, shell: &Shell) {
    // The file may have changed while RustPad was closed, so saved offsets
    // are clamped to character boundaries of the text actually loaded.
    let mut clamped = saved.clone();
    clamped.clamp_to(&tab.engine().text());
    let detected = match tab.path() {
        Some(path) => shell.detect_language(&path, &tab.engine().text()),
        None => None,
    };
    tab.apply_language_choice(&clamped.language, detected);
    tab.apply_manual_bookmarks(&clamped.bookmarks);
    tab.apply_view_state(&clamped.primary, false);
}

/// Keep a saved tab that could not be reopened as parked and report it.
///
/// Every restore path that tells the user "the tab was kept as parked" must
/// go through this helper so the promise holds: the parked record is what
/// `submit_state` writes back, so a tab missing from it would silently drop
/// out of the saved workspace on the next save.
fn park_unrestorable_tab(
    runtime: &SessionRuntime,
    saved: &TabState,
    path: &Path,
    error: String,
    messages: &mut Vec<String>,
) {
    messages.push(format!(
        "Could not restore {}: {error}. The tab was kept as parked.",
        path.display()
    ));
    let mut parked = runtime.parked.borrow_mut();
    if !parked.iter().any(|item| item.tab.key == saved.key) {
        parked.push(ParkedTab {
            tab: saved.clone(),
            after: None,
            reason: error,
        });
    }
}

fn open_recovered_tab(
    shell: &Rc<Shell>,
    runtime: &SessionRuntime,
    recovered: RecoveredTab,
    messages: &mut Vec<String>,
) -> Option<(TabKey, Rc<Tab>, TabState)> {
    let mut saved = recovered.tab.clone();
    let recovered_content = matches!(&recovered.content, TabContent::Recovered(_));
    if matches!(
        &recovered.content,
        TabContent::Recovered(text) if text.contains('\0')
    ) {
        // Fail closed: an editable GtkTextBuffer cannot hold U+0000. Do not
        // open a truncated/empty tab and do not delete the journal record,
        // so the unsaved text remains available for explicit recovery.
        messages.push(format!(
            "Could not restore recovered content for {}: decoded text contains a NUL character (U+0000), which cannot be shown in the editable editor; the journal record was kept.",
            saved.title
        ));
        return None;
    }
    let text_for_detect = match &recovered.content {
        TabContent::Recovered(text) => text.clone(),
        TabContent::LoadFromDisk => String::new(),
    };
    let path = saved.path.clone();
    let title = saved.title.clone();
    // `recorded_encoding` is what the draft will be saved with;
    // `disk_encoding` is how the file's bytes were decoded. They differ while
    // an unsaved "Save with Encoding" conversion is pending, and disk reads
    // (watcher, conflicts, Reload) must keep using the disk codec.
    let recorded_encoding = recovered.encoding.as_deref().and_then(parse_encoding_label);
    let disk_encoding = recovered
        .disk_encoding
        .as_deref()
        .and_then(parse_encoding_label);
    let saved_encoding = saved.encoding.as_deref().and_then(parse_encoding_label);
    // Auto-detectable UTF-8/UTF-16 BOM codecs are re-detected from the current
    // file so a BOM added or removed while RustPad was closed is handled.
    let preferred_encoding = saved_encoding
        .or(disk_encoding)
        .or(recorded_encoding)
        .filter(|encoding| !is_auto_detected_encoding(*encoding));
    let draft_encoding = |decoded_as: Encoding| {
        DocumentEncoding::converting(decoded_as, recorded_encoding.unwrap_or(decoded_as))
    };
    let tab = shell.tabs().add_untitled_with_name(title);
    tab.set_key(saved.key);
    shell.tabs().reserve_key(saved.key);
    // Clean large files restored from the workspace use the bounded viewer
    // instead of reading the complete file into the editor buffer.
    let large_restore_path = if matches!(&recovered.content, TabContent::LoadFromDisk) {
        path.as_deref()
            .filter(|path| shell.large_view_applicable(path).is_some())
    } else {
        None
    };
    if let Some(path) = large_restore_path {
        if let Err(error) = shell.install_large_view_into(&tab, path, preferred_encoding) {
            shell.tabs().close(tab.id());
            park_unrestorable_tab(runtime, &saved, path, error, messages);
            return None;
        }
        tab.set_draft_id(recovered.draft);
        saved.clamp_to(&tab.engine().text());
        let detected = shell.detect_language(path, "");
        tab.apply_language_choice(&saved.language, detected);
        tab.apply_manual_bookmarks(&saved.bookmarks);
        tab.apply_view_state(&saved.primary, false);
        return Some((saved.key, tab, saved));
    }
    // The exact bytes the tab's saved text was decoded from.
    let mut loaded_bytes: Option<Vec<u8>> = None;
    match recovered.content {
        TabContent::Recovered(text) => match (&path, recovered.draft) {
            (Some(path), Some(_)) => match shell.read_editable_document(path, preferred_encoding) {
                Ok(OpenedDocument {
                    state,
                    encoding,
                    bytes,
                    ..
                }) => {
                    tab.set_file_state_with_bytes(state, &text, bytes.as_deref());
                    tab.set_document_encoding_with_origin(
                        draft_encoding(encoding),
                        !is_auto_detected_encoding(encoding),
                    );
                    loaded_bytes = bytes;
                }
                Err(error) => {
                    messages.push(format!(
                        "Could not read {} while restoring recovery content: {error}",
                        path.display()
                    ));
                    tab.set_file_state_and_text(FileState::untitled(), &text);
                    if let Some(encoding) = recorded_encoding {
                        tab.set_document_encoding_with_origin(
                            DocumentEncoding::new(encoding),
                            !is_auto_detected_encoding(encoding),
                        );
                    }
                }
            },
            _ => {
                tab.set_file_state_and_text(FileState::untitled(), &text);
                if let Some(encoding) = recorded_encoding {
                    let disk = disk_encoding.unwrap_or(encoding);
                    tab.set_document_encoding_with_origin(
                        DocumentEncoding::converting(disk, encoding),
                        !is_auto_detected_encoding(disk),
                    );
                }
            }
        },
        TabContent::LoadFromDisk => {
            let Some(path) = path.as_ref() else {
                shell.tabs().close(tab.id());
                return None;
            };
            match shell.read_editable_document(path, preferred_encoding) {
                Ok(OpenedDocument {
                    state,
                    text,
                    encoding,
                    bytes,
                }) => {
                    tab.load_file_with_bytes(state, &text, bytes.as_deref());
                    // A clean disk copy has no pending conversion: it is
                    // saved in the codec it was decoded with.
                    tab.set_document_encoding_with_origin(
                        DocumentEncoding::new(encoding),
                        !is_auto_detected_encoding(encoding),
                    );
                    loaded_bytes = bytes;
                }
                Err(error) => {
                    shell.tabs().close(tab.id());
                    park_unrestorable_tab(runtime, &saved, path, error, messages);
                    return None;
                }
            }
        }
    }
    tab.set_draft_id(recovered.draft);
    if recovered_content {
        // Recovery content counts as dirty even when the recovered text is
        // empty and matches an untitled baseline, until it is saved or
        // deliberately discarded. Otherwise closing the tab would neither
        // prompt nor remove the journal record.
        tab.set_recovered(true);
    }
    let restored_path = tab.path();
    if let Some(base) = recovered.base {
        if restored_path.is_some() && loaded_bytes.is_none() {
            tab.set_base_fingerprint(Some(base));
        }
    }
    saved.clamp_to(&tab.engine().text());
    let detected = match &path {
        Some(path) => shell.detect_language(path, &text_for_detect),
        None => None,
    };
    tab.apply_language_choice(&saved.language, detected);
    tab.apply_manual_bookmarks(&saved.bookmarks);
    tab.apply_view_state(&saved.primary, false);
    if let Some(path) = restored_path.as_deref() {
        let tab_encoding = tab.document_encoding().decoded_as();
        let _ = shell.with_conflicts(|manager| {
            manager.track_loaded_with_encoding(
                tab.id(),
                shell.store().as_ref(),
                path,
                loaded_bytes.as_deref(),
                Some(tab_encoding),
            )
        });
    }
    Some((saved.key, tab, saved))
}

/// Restore the newest usable workspace and journal into `shell`.
///
/// Clean tabs are restored only when their files are available; unavailable
/// clean tabs are parked and remembered. Recovery drafts are opened with both
/// versions preserved when the disk copy changed, and the journal records are
/// kept until the document is saved or deliberately discarded.
pub fn restore_from(shell: &Rc<Shell>, runtime: &SessionRuntime) -> Vec<String> {
    let mut messages = Vec::new();
    let loaded = runtime.state_store.load();
    messages.extend(loaded.notices.clone());
    let panel_hidden = loaded.state.layout.folder_panel_hidden;
    if let Some(workspace) = shell.workspace() {
        workspace.restore_panel_visibility(panel_hidden, runtime);
    } else {
        runtime.set_folder_panel_hidden(panel_hidden);
    }
    runtime.set_workspace_root(loaded.state.workspace_root.clone());
    if let Some(root) = loaded.state.workspace_root.as_deref() {
        if let Some(workspace) = shell.workspace() {
            if let Err(error) = workspace.apply_root(root) {
                messages.push(format!(
                    "Could not restore the folder workspace {}: {error}",
                    root.display()
                ));
                runtime.set_workspace_root(Some(workspace.panel().root()));
            }
        }
    }

    if !loaded.legacy_drafts.is_empty() {
        if let Err(error) = import_legacy(&runtime.journal, &loaded.legacy_drafts) {
            messages.push(format!("Could not import legacy drafts: {error}"));
        }
    }
    let mut recovery = match offer(&runtime.journal, &loaded.state) {
        Ok(offer) => offer,
        Err(error) => {
            messages.push(format!("Could not read the draft journal: {error}"));
            RecoveryOffer::default()
        }
    };
    let plan = plan_restore(&loaded.state, &FsProbe, &|tab: &TabState| {
        recovery.has_recovery_for(tab)
    });
    // A saved tab whose file was renamed while RustPad was closed follows the
    // moved file in `plan_restore`. Re-join the journal with that moved path
    // so a dirty draft is classified against the current file (as unsaved or
    // externally changed) instead of being mistaken for a missing origin.
    if plan
        .tabs
        .iter()
        .any(|restored| matches!(&restored.status, TabStatus::Moved { .. }))
    {
        let mut moved_state = loaded.state.clone();
        for restored in &plan.tabs {
            if !matches!(&restored.status, TabStatus::Moved { .. }) {
                continue;
            }
            let key = restored.tab.key;
            let mut updated = false;
            for saved in moved_state.tabs.iter_mut() {
                if saved.key == key {
                    saved.path = restored.tab.path.clone();
                    saved.title = restored.tab.title.clone();
                    saved.stamp = restored.tab.stamp;
                    updated = true;
                    break;
                }
            }
            if !updated {
                if let Some(parked) = moved_state
                    .parked
                    .iter_mut()
                    .find(|parked| parked.tab.key == key)
                {
                    parked.tab.path = restored.tab.path.clone();
                    parked.tab.title = restored.tab.title.clone();
                    parked.tab.stamp = restored.tab.stamp;
                }
            }
        }
        match offer(&runtime.journal, &moved_state) {
            Ok(retargeted) => recovery = retargeted,
            Err(error) => messages.push(format!(
                "Could not re-read recovery content for moved files: {error}"
            )),
        }
    }
    messages.extend(recovery.notices.clone());
    *runtime.recovery.borrow_mut() = Some(recovery.clone());
    messages.extend(plan.notices.clone());
    *runtime.parked.borrow_mut() = plan.parked.clone();

    let placeholder = match shell.tabs().tabs().as_slice() {
        [tab] if tab.is_pristine() && !shell.is_open_pending(tab) => Some(tab.id()),
        _ => None,
    };
    let active_key = plan.active.map(|index| plan.tabs[index].tab.key);
    let mut key_source = key_source(&loaded.state, &recovery);
    let mut opened: Vec<(TabKey, Rc<Tab>, TabState)> = Vec::new();

    for restored in &plan.tabs {
        let candidate = recovery
            .candidates
            .iter()
            .find(|candidate| candidate.from_session && candidate.tab.key == restored.tab.key);
        if let Some(candidate) = candidate {
            match apply_choice(
                &runtime.journal,
                candidate,
                RecoveryChoice::Restore,
                &mut key_source,
            ) {
                Ok(ChoiceOutcome::Restored(tabs)) => {
                    for recovered in tabs {
                        if let Some(entry) =
                            open_recovered_tab(shell, runtime, recovered, &mut messages)
                        {
                            opened.push(entry);
                        }
                    }
                }
                Ok(ChoiceOutcome::Kept) | Ok(ChoiceOutcome::Discarded) => {}
                Err(error) => messages.push(format!(
                    "Could not restore recovery content for {}: {error}",
                    restored.tab.title
                )),
            }
            continue;
        }
        match restored.tab.path.clone() {
            None => {
                let tab = shell
                    .tabs()
                    .add_untitled_with_name(restored.tab.title.clone());
                tab.set_key(restored.tab.key);
                shell.tabs().reserve_key(restored.tab.key);
                let mut saved = restored.tab.clone();
                saved.clamp_to(&tab.engine().text());
                tab.apply_view_state(&saved.primary, false);
                tab.apply_manual_bookmarks(&saved.bookmarks);
                tab.apply_language_choice(&saved.language, None);
                opened.push((restored.tab.key, tab, saved));
            }
            Some(path) => {
                let explicit = restored
                    .tab
                    .encoding
                    .as_deref()
                    .and_then(parse_encoding_label)
                    .filter(|encoding| !is_auto_detected_encoding(*encoding));
                if shell.large_view_applicable(&path).is_some() {
                    let tab = shell
                        .tabs()
                        .add_untitled_with_name(restored.tab.title.clone());
                    tab.set_key(restored.tab.key);
                    shell.tabs().reserve_key(restored.tab.key);
                    match shell.install_large_view_into(&tab, &path, explicit) {
                        Ok(()) => {
                            let mut saved = restored.tab.clone();
                            saved.clamp_to(&tab.engine().text());
                            apply_saved_tab_views(&tab, &saved, shell);
                            opened.push((restored.tab.key, tab, saved));
                        }
                        Err(error) => {
                            shell.tabs().close(tab.id());
                            park_unrestorable_tab(
                                runtime,
                                &restored.tab,
                                &path,
                                error,
                                &mut messages,
                            );
                        }
                    }
                    continue;
                }
                match shell.read_editable_document(&path, explicit) {
                    Ok(OpenedDocument {
                        state,
                        text,
                        encoding,
                        bytes,
                    }) => {
                        let tab = shell
                            .tabs()
                            .add_untitled_with_name(restored.tab.title.clone());
                        tab.set_key(restored.tab.key);
                        shell.tabs().reserve_key(restored.tab.key);
                        tab.load_file_with_bytes(state, &text, bytes.as_deref());
                        tab.set_document_encoding_with_origin(
                            DocumentEncoding::new(encoding),
                            !is_auto_detected_encoding(encoding),
                        );
                        let mut saved = restored.tab.clone();
                        saved.clamp_to(&text);
                        apply_saved_tab_views(&tab, &saved, shell);
                        let _ = shell.with_conflicts(|manager| {
                            manager.track_loaded_with_encoding(
                                tab.id(),
                                shell.store().as_ref(),
                                &path,
                                bytes.as_deref(),
                                Some(encoding),
                            )
                        });
                        opened.push((restored.tab.key, tab, saved));
                    }
                    Err(error) => {
                        park_unrestorable_tab(runtime, &restored.tab, &path, error, &mut messages);
                    }
                }
            }
        }
    }

    // Drafts without any saved tab record (for example after a damaged state
    // snapshot) are still restored, never hidden.
    for candidate in recovery
        .candidates
        .iter()
        .filter(|candidate| !candidate.from_session)
    {
        match apply_choice(
            &runtime.journal,
            candidate,
            RecoveryChoice::Restore,
            &mut key_source,
        ) {
            Ok(ChoiceOutcome::Restored(tabs)) => {
                for recovered in tabs {
                    if let Some(entry) =
                        open_recovered_tab(shell, runtime, recovered, &mut messages)
                    {
                        opened.push(entry);
                    }
                }
            }
            Ok(ChoiceOutcome::Kept) | Ok(ChoiceOutcome::Discarded) => {}
            Err(error) => messages.push(format!(
                "Could not restore orphan recovery content: {error}"
            )),
        }
    }

    if !opened.is_empty() {
        if let Some(id) = placeholder {
            if shell.tabs().tab(id).is_some() && opened.iter().all(|(_, tab, _)| tab.id() != id) {
                shell.tabs().close(id);
            }
        }
    }

    // Restore each tab's own split orientation, divider position and both
    // independent view states. The layout record (the active tab's values)
    // is only a fallback for snapshots written before per-tab layout.
    let active_split = orientation_to_editor(plan.layout.split);
    for (key, tab, saved) in &opened {
        let own_split = orientation_to_editor(saved.split);
        let split_orientation = if own_split.is_some() {
            own_split
        } else if saved.secondary.is_some() {
            active_split.or(Some(rustpad_editor::split::SplitOrientation::Horizontal))
        } else if Some(*key) == active_key
            && active_split.is_some()
            && plan
                .layout
                .secondary
                .is_none_or(|secondary| secondary == *key)
        {
            active_split
        } else {
            None
        };
        if let Some(orientation) = split_orientation {
            if let Err(error) = tab.split(orientation) {
                messages.push(format!("Could not restore split view: {error}"));
            } else {
                if saved.secondary.is_some() {
                    tab.apply_view_state(&saved.primary, false);
                    if let Some(secondary) = &saved.secondary {
                        tab.apply_view_state(secondary, true);
                    }
                } else if Some(*key) == active_key && plan.layout.focus_secondary {
                    tab.focus_secondary();
                }
                tab.set_split_ratio_permille(
                    saved.split_ratio.unwrap_or(plan.layout.ratio_permille),
                );
            }
        }
    }

    let active = active_key
        .and_then(|key| opened.iter().find(|(tab_key, _, _)| *tab_key == key))
        .map(|(_, tab, _)| tab.clone())
        .or_else(|| opened.first().map(|(_, tab, _)| tab.clone()));
    let active_folder = active
        .as_ref()
        .and_then(|tab| tab.path())
        .and_then(|path| path.parent().map(Path::to_path_buf));
    if let Some(tab) = active {
        shell.show_tab(&tab);
    }
    if shell.tabs().is_empty() {
        shell.tabs().add_untitled();
    }
    // With no saved workspace root, start the folder panel at the active
    // file's folder rather than leaving it at the process working directory.
    if loaded.state.workspace_root.is_none() {
        if let (Some(parent), Some(workspace)) = (active_folder, shell.workspace()) {
            if workspace.apply_root(&parent).is_ok() {
                runtime.set_workspace_root(Some(workspace.panel().root()));
            }
        }
    }
    runtime.submit_state(shell.tabs());
    messages
}

/// Convenience used by launch: open `root`, attach the runtime to `shell`,
/// restore the session and show any notices. Returns the visible messages.
pub fn restore_shell(shell: &Rc<Shell>, root: Option<&Path>) -> Vec<String> {
    let Some(root) = root else {
        let messages = vec![
            "Session restore needs an absolute XDG_STATE_HOME or HOME. Closing still asks before discarding edits."
                .to_owned(),
        ];
        shell.set_session_messages(messages.clone());
        return messages;
    };
    let (runtime, mut messages) = open_at(root);
    if let Some(runtime) = runtime {
        shell.attach_session(runtime.clone());
        messages.extend(restore_from(shell, &runtime));
    }
    shell.set_session_messages(messages.clone());
    messages
}

/// Find an open tab's document identity matching `path` (helper for callers
/// that reconcile watched files with tabs).
pub fn tab_for_path(host: &TabHost, path: &Path) -> Option<(DocumentId, Rc<Tab>)> {
    host.tabs()
        .into_iter()
        .find(|tab| tab.path().is_some_and(|open| open == path))
        .map(|tab| (tab.id(), tab))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::{gtk_thread, EditorEngine};
    use gtk::prelude::*;
    use rustpad_session::journal::BaseFingerprint;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            static N: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "rustpad-t065-session-{tag}-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn t065_profile_lease_is_private_and_exclusive() {
        let scratch = Scratch::new("lease");
        let root = scratch.path("profile");
        let first = acquire_lock(&root).unwrap().expect("first lease");
        assert!(
            acquire_lock(&root).unwrap().is_none(),
            "second lease refused"
        );
        assert!(first.path().is_file());
        drop(first);
        assert!(
            root.join("profile.lock").is_file(),
            "the stable lock file is never unlinked on drop"
        );
        assert!(acquire_lock(&root).unwrap().is_some(), "lease released");
    }

    #[cfg(unix)]
    #[test]
    fn t066_profile_lease_rejects_symlink_and_special_files() {
        use std::os::unix::fs::symlink;
        let scratch = Scratch::new("lease-special");
        let target = scratch.path("target.txt");
        fs::write(&target, b"untouched").unwrap();

        let symlink_root = scratch.path("symlink-profile");
        fs::create_dir_all(&symlink_root).unwrap();
        symlink(&target, symlink_root.join("profile.lock")).unwrap();
        assert!(
            acquire_lock(&symlink_root).is_err(),
            "a symlink at the lock path must be rejected"
        );
        assert_eq!(fs::read(&target).unwrap(), b"untouched");

        let directory_root = scratch.path("directory-profile");
        fs::create_dir_all(directory_root.join("profile.lock")).unwrap();
        assert!(
            acquire_lock(&directory_root).is_err(),
            "a directory is not a regular lock file"
        );

        let root = scratch.path("profile");
        let lease = acquire_lock(&root).unwrap().expect("regular lock");
        let pid = fs::read_to_string(root.join("profile.lock")).unwrap();
        assert_eq!(pid.trim(), std::process::id().to_string());
        drop(lease);
        assert!(root.join("profile.lock").is_file());
        let again = acquire_lock(&root).unwrap().expect("lock released on drop");
        drop(again);
        assert!(root.join("profile.lock").is_file());
    }

    #[test]
    fn t066_empty_recovered_draft_is_dirty_and_discard_removes_journal() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("empty-recovered");
            let profile = scratch.path("profile");
            let path = scratch.path("a.txt");
            fs::write(&path, b"x").unwrap();

            let state = WorkspaceState {
                tabs: vec![TabState::file(TabKey(1), &path)],
                active: Some(TabKey(1)),
                ..WorkspaceState::default()
            };
            StateStore::open(&profile).unwrap().save(&state).unwrap();
            let meta = DraftMeta {
                origin: Some(path.clone()),
                title: "a.txt".to_owned(),
                encoding: Some("utf-8".to_owned()),
                base: BaseFingerprint::of(&path).ok(),
                disk_encoding: Some("utf-8".to_owned()),
            };
            {
                let journal =
                    Journal::open(profile.join("journal"), RetentionPolicy::default()).unwrap();
                let outcome = journal
                    .snapshot(rustpad_session::journal::SnapshotRequest {
                        id: draft_id_for(TabKey(1)),
                        source_revision: 1,
                        meta: &meta,
                        text: "",
                    })
                    .unwrap();
                assert!(outcome.confirmed_revision().is_some());
            }
            // The original changes externally while the recovered buffer is
            // empty, so the recovered copy opens as an untitled draft.
            fs::write(&path, b"changed").unwrap();

            let window = gtk::Window::new();
            let shell = crate::launch::main_window_at(&window, Some(&profile));
            shell.present();
            let context = gtk::glib::MainContext::default();
            for _ in 0..20 {
                while context.iteration(false) {}
            }
            let recovered = shell
                .tabs()
                .tabs()
                .into_iter()
                .find(|tab| tab.is_recovered() && tab.engine().text().is_empty())
                .expect("empty recovered draft restored");
            assert!(recovered.is_dirty(), "empty recovery content stays dirty");
            assert_eq!(recovered.path(), None);
            assert!(!recovered.is_pristine());
            assert!(recovered.display_title().starts_with('*'));

            shell.show_tab(&recovered);
            shell.close_current();
            assert!(
                shell.has_save_prompt(),
                "closing an empty recovered draft must prompt before discarding"
            );
            let dialog = shell.prompt.borrow().clone().unwrap();
            dialog.response(gtk::ResponseType::Reject);
            for _ in 0..20 {
                while context.iteration(false) {}
            }
            assert!(shell.tabs().tab(recovered.id()).is_none());
            let runtime = shell.session().unwrap();
            assert!(
                runtime.journal().recover().unwrap().drafts.is_empty(),
                "deliberate discard removes the empty draft record"
            );
            window.destroy();
            drop(shell);
            drop(window);
        });
    }

    /// Run the GTK main context until `done` holds or `limit` elapses.
    fn pump_until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
        let context = gtk::glib::MainContext::default();
        let deadline = std::time::Instant::now() + limit;
        loop {
            while context.iteration(false) {}
            if done() {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Divider positions survive a pixel round trip only up to rounding.
    fn near(actual: Option<u16>, expected: u16) -> bool {
        actual.is_some_and(|ratio| ratio.abs_diff(expected) <= 10)
    }

    #[test]
    fn t066_background_split_tab_keeps_own_direction_and_divider_after_restart() {
        use rustpad_editor::split::SplitOrientation as EditorSplit;
        gtk_thread::run(|| {
            // Session 1: a.txt split vertically at ~20%, b.txt split
            // horizontally and active. Capture must record both tabs' own
            // layouts, not just the active tab's.
            let window = gtk::Window::new();
            window.set_default_size(900, 700);
            let shell = Shell::new(&window);
            crate::wiring::core::install_wiring(&shell);
            shell.present();
            let a = shell.current().unwrap();
            a.engine().load("one\ntwo\nthree\n");
            a.split(EditorSplit::Vertical).unwrap();
            assert!(a.set_split_ratio_permille(200));
            pump_until(Duration::from_secs(3), || {
                a.split_workspace()
                    .is_some_and(|w| w.paned().height() > 0 && w.paned().position() > 0)
            });
            let b = shell.tabs().add_untitled();
            b.engine().load("alpha\nbeta\n");
            shell.show_tab(&b);
            b.split(EditorSplit::Horizontal).unwrap();
            pump_until(Duration::from_millis(300), || false);

            let captured = capture_workspace(shell.tabs());
            let cap_a = captured.tab(a.key()).unwrap();
            let cap_b = captured.tab(b.key()).unwrap();
            assert_eq!(captured.active, Some(b.key()));
            assert_eq!(captured.layout.split, StateSplit::Horizontal);
            assert_eq!(cap_a.split, StateSplit::Vertical);
            assert!(near(cap_a.split_ratio, 200), "{:?}", cap_a.split_ratio);
            assert!(cap_a.secondary.is_some());
            assert_eq!(cap_b.split, StateSplit::Horizontal);
            assert!(cap_b.split_ratio.is_some());
            window.destroy();
            drop(shell);

            // Session 2: restart from a saved profile in which the non-active
            // tab has its own direction and divider.
            let scratch = Scratch::new("per-tab-split");
            let profile = scratch.path("profile");
            let path_a = scratch.path("a.txt");
            let path_b = scratch.path("b.txt");
            fs::write(&path_a, b"one\ntwo\nthree\n").unwrap();
            fs::write(&path_b, b"alpha\nbeta\n").unwrap();
            let mut tab_a = TabState::file(TabKey(1), &path_a);
            tab_a.secondary = cap_a.secondary.clone();
            tab_a.split = cap_a.split;
            tab_a.split_ratio = Some(200);
            let mut tab_b = TabState::file(TabKey(2), &path_b);
            tab_b.secondary = cap_b.secondary.clone();
            tab_b.split = StateSplit::Horizontal;
            tab_b.split_ratio = Some(650);
            let state = WorkspaceState {
                tabs: vec![tab_a, tab_b],
                active: Some(TabKey(2)),
                layout: ViewLayout {
                    split: StateSplit::Horizontal,
                    ratio_permille: 650,
                    secondary: Some(TabKey(2)),
                    ..ViewLayout::default()
                },
                ..WorkspaceState::default()
            };
            StateStore::open(&profile).unwrap().save(&state).unwrap();

            let window = gtk::Window::new();
            window.set_default_size(900, 700);
            let shell = crate::launch::main_window_at(&window, Some(&profile));
            shell.present();
            pump_until(Duration::from_millis(300), || false);
            let (_, a) = tab_for_path(shell.tabs(), &path_a).expect("a.txt restored");
            let (_, b) = tab_for_path(shell.tabs(), &path_b).expect("b.txt restored");
            assert_eq!(shell.current().map(|t| t.id()), Some(b.id()));
            assert_eq!(a.split_orientation(), Some(EditorSplit::Vertical));
            assert_eq!(b.split_orientation(), Some(EditorSplit::Horizontal));
            assert!(near(a.split_ratio_permille(), 200));
            assert!(near(b.split_ratio_permille(), 650));

            // Quitting again without visiting a.txt must keep its layout.
            let again = capture_workspace(shell.tabs());
            let again_a = again.tab(a.key()).unwrap();
            assert_eq!(again_a.split, StateSplit::Vertical);
            assert!(near(again_a.split_ratio, 200), "{:?}", again_a.split_ratio);
            assert_eq!(again.tab(b.key()).unwrap().split, StateSplit::Horizontal);

            // Showing a.txt applies its own divider position to the live paned.
            shell.show_tab(&a);
            let applied = pump_until(Duration::from_secs(3), || {
                a.split_workspace().is_some_and(|w| {
                    let paned = w.paned();
                    let height = i64::from(paned.height());
                    height > 0 && {
                        let ratio = i64::from(paned.position().max(0)) * 1000 / height;
                        near(Some(ratio as u16), 200)
                    }
                })
            });
            assert!(applied, "a.txt's divider was not restored near 20%");
            assert!(near(a.split_ratio_permille(), 200));
            window.destroy();
            drop(shell);
            drop(window);
        });
    }

    #[test]
    fn t066_undo_to_saved_text_discards_recovery_draft() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("undo-clean");
            let profile = scratch.path("profile");
            let path = scratch.path("a.txt");
            fs::write(&path, b"base\n").unwrap();

            let window = gtk::Window::new();
            let shell = crate::launch::main_window_at(&window, Some(&profile));
            shell.present();
            let context = gtk::glib::MainContext::default();
            for _ in 0..20 {
                while context.iteration(false) {}
            }
            let tab = shell.open_path(&path).unwrap();
            let version = tab.engine().version();
            tab.engine()
                .replace(
                    version,
                    &rustpad_contracts::Edit {
                        range: 5..5,
                        replacement: "X".into(),
                    },
                )
                .unwrap();
            assert_eq!(tab.engine().text(), "base\nX");
            assert!(tab.is_dirty());
            let runtime = shell.session().unwrap();
            runtime.submit_journal(&tab);
            runtime.flush(shell.tabs()).unwrap();
            assert_eq!(runtime.journal().recover().unwrap().drafts.len(), 1);

            assert!(tab.engine().undo());
            assert_eq!(tab.engine().text(), "base\n");
            assert!(!tab.is_dirty());
            runtime.submit_journal(&tab);
            runtime.flush(shell.tabs()).unwrap();
            assert!(
                runtime.journal().recover().unwrap().drafts.is_empty(),
                "undoing back to the saved text must remove the recovery draft"
            );
            window.destroy();
            drop(shell);
            drop(window);
        });
    }

    #[test]
    fn t066_format_conversion_after_save_is_journaled() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("conversion-journal");
            let profile = scratch.path("profile");
            let path = scratch.path("a.txt");
            fs::write(&path, b"base\n").unwrap();

            let window = gtk::Window::new();
            let shell = crate::launch::main_window_at(&window, Some(&profile));
            shell.present();
            let context = gtk::glib::MainContext::default();
            for _ in 0..20 {
                while context.iteration(false) {}
            }
            let tab = shell.open_path(&path).unwrap();
            shell.save_current();
            window
                .activate_action("win.convert-encoding", Some(&"windows-1254".to_variant()))
                .unwrap();
            for _ in 0..10 {
                while context.iteration(false) {}
            }
            window
                .activate_action("win.convert-encoding", Some(&"windows-1252".to_variant()))
                .unwrap();
            for _ in 0..10 {
                while context.iteration(false) {}
            }
            let runtime = shell.session().unwrap();
            runtime.flush(shell.tabs()).unwrap();
            let recovery = runtime.journal().recover().unwrap();
            let draft = recovery
                .draft(draft_id_for(tab.key()))
                .expect("conversion metadata journaled");
            assert_eq!(draft.snapshot.text, "base\n");
            assert_eq!(
                draft.snapshot.meta.encoding.as_deref(),
                Some("windows-1252")
            );
            assert_eq!(draft.snapshot.meta.disk_encoding.as_deref(), Some("utf-8"));
            assert!(
                runtime.unprotected_tabs(shell.tabs()).is_empty(),
                "the latest conversion metadata is confirmed durable"
            );
            window.destroy();
            drop(shell);
            drop(window);
        });
    }

    #[test]
    fn t066_moved_dirty_file_is_restored_at_new_path() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("moved-restore");
            let profile = scratch.path("profile");
            let a = scratch.path("a.txt");
            let b = scratch.path("b.txt");
            fs::write(&a, b"base\n").unwrap();

            let mut tab = TabState::file(TabKey(1), &a);
            tab.stamp = FileStamp::of(&a).ok();
            let state = WorkspaceState {
                tabs: vec![tab],
                active: Some(TabKey(1)),
                ..WorkspaceState::default()
            };
            StateStore::open(&profile).unwrap().save(&state).unwrap();
            let meta = DraftMeta {
                origin: Some(a.clone()),
                title: "a.txt".into(),
                encoding: Some("utf-8".into()),
                base: BaseFingerprint::of(&a).ok(),
                disk_encoding: Some("utf-8".into()),
            };
            {
                let journal =
                    Journal::open(profile.join("journal"), RetentionPolicy::default()).unwrap();
                journal
                    .snapshot(rustpad_session::journal::SnapshotRequest {
                        id: draft_id_for(TabKey(1)),
                        source_revision: 1,
                        meta: &meta,
                        text: "base\nedited\n",
                    })
                    .unwrap();
            }
            fs::rename(&a, &b).unwrap();

            let window = gtk::Window::new();
            let shell = crate::launch::main_window_at(&window, Some(&profile));
            shell.present();
            let context = gtk::glib::MainContext::default();
            for _ in 0..20 {
                while context.iteration(false) {}
            }
            let tabs = shell.tabs().tabs();
            let moved = tab_for_path(shell.tabs(), &b)
                .map(|(_, tab)| tab)
                .expect("the moved file is restored at its new path");
            assert_eq!(moved.engine().text(), "base\nedited\n");
            assert!(moved.is_dirty());
            assert_eq!(moved.title(), "b.txt");
            assert!(
                tabs.iter()
                    .all(|tab| tab.path().is_some() || tab.is_pristine()),
                "no disconnected untitled recovered draft was opened"
            );
            window.destroy();
            drop(shell);
            drop(window);
        });
    }

    #[test]
    fn t066_unknown_base_draft_recovers_as_externally_changed() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("unknown-base");
            let profile = scratch.path("profile");
            let path = scratch.path("a.txt");
            fs::write(&path, b"base\n").unwrap();

            let window = gtk::Window::new();
            let shell = crate::launch::main_window_at(&window, Some(&profile));
            shell.present();
            let context = gtk::glib::MainContext::default();
            for _ in 0..20 {
                while context.iteration(false) {}
            }
            let tab = shell.open_path(&path).unwrap();
            assert!(tab.base_fingerprint().is_some());
            let end = tab.engine().text().len();
            tab.engine()
                .replace(
                    tab.engine().version(),
                    &rustpad_contracts::Edit {
                        range: end..end,
                        replacement: "local\n".into(),
                    },
                )
                .unwrap();
            assert_eq!(tab.engine().text(), "base\nlocal\n");
            assert!(tab.is_dirty());

            // Delete the file while dirty, then Keep Local. The missing-file
            // baseline is deliberately unknown.
            fs::remove_file(&path).unwrap();
            let modes = shell.file_modes().unwrap();
            modes.poll_watchers(&shell);
            assert!(modes.has_prompt(tab.id()));
            modes.resolve_conflict(tab.id(), crate::conflicts::ConflictChoice::KeepLocal);
            assert!(!modes.has_prompt(tab.id()));
            assert!(
                tab.base_fingerprint().is_none(),
                "Keep Local on a deleted file leaves the recovery base unknown"
            );

            // Recreate the file externally and make another local edit. The
            // journal must keep the unknown base instead of fingerprinting the
            // recreated disk file as if the buffer came from it.
            fs::write(&path, b"external recreated\n").unwrap();
            let end = tab.engine().text().len();
            tab.engine()
                .replace(
                    tab.engine().version(),
                    &rustpad_contracts::Edit {
                        range: end..end,
                        replacement: "after recreate\n".into(),
                    },
                )
                .unwrap();
            let expected = "base\nlocal\nafter recreate\n";
            assert_eq!(tab.engine().text(), expected);
            let runtime = shell.session().expect("session runtime");
            runtime.submit_journal(&tab);
            runtime.flush(shell.tabs()).unwrap();
            let recovery = runtime.journal().recover().unwrap();
            let draft = recovery
                .draft(draft_id_for(tab.key()))
                .expect("journal draft for the edited tab");
            assert!(
                draft.snapshot.meta.base.is_none(),
                "an unknown base must stay unknown in the journal"
            );
            assert_eq!(draft.snapshot.text, expected);

            drop(modes);
            drop(runtime);
            window.destroy();
            drop(tab);
            drop(shell);
            drop(window);

            // Restart from the same profile. The draft's base is unknown, so
            // the recreated file is an external change: keep both versions.
            let window = gtk::Window::new();
            let shell = crate::launch::main_window_at(&window, Some(&profile));
            shell.present();
            for _ in 0..20 {
                while context.iteration(false) {}
            }
            let tabs = shell.tabs().tabs();
            let disk = tabs
                .iter()
                .find(|tab| tab.path().as_deref() == Some(path.as_path()))
                .cloned()
                .expect("current disk copy reopened separately");
            assert_eq!(disk.engine().text(), "external recreated\n");
            assert!(!disk.is_dirty());
            let recovered = tabs
                .iter()
                .find(|tab| tab.path().is_none() && tab.engine().text() == expected)
                .cloned()
                .expect("recovered draft kept separate from the disk version");
            assert!(recovered.is_dirty());
            assert!(recovered.title().contains("recovered draft"));
            let runtime = shell.session().expect("session runtime");
            let offer = runtime.recovery_offer().expect("recovery offer retained");
            let candidate = offer
                .candidates
                .iter()
                .find(|candidate| candidate.snapshot.text == expected)
                .expect("recovery candidate for the draft");
            assert_eq!(
                candidate.kind,
                rustpad_session::recovery::RecoveryKind::ExternallyChanged
            );

            let external_bytes = fs::read(&path).unwrap();
            let copy = scratch.path("recovered-copy.txt");
            assert!(shell.save_tab(&recovered, Some(&copy)));
            assert_eq!(
                fs::read(&path).unwrap(),
                external_bytes,
                "saving the recovered draft must not overwrite the external file"
            );
            assert_eq!(fs::read(&copy).unwrap(), expected.as_bytes());
            window.destroy();
            drop(runtime);
            drop(shell);
            drop(window);
        });
    }

    /// A recovered draft whose disk copy grew past the large-file threshold
    /// and was decoded with a non-UTF-8 codec cannot open in the viewer. The
    /// disk copy must really be parked (not just reported as parked), so it
    /// survives the next workspace save and is retried on the next launch.
    #[test]
    fn t091_large_recovered_disk_copy_failure_is_parked_and_saved() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("large-recovered-parked");
            let profile = scratch.path("profile");
            let path = scratch.path("a.txt");
            // "ğ" in Windows-1254.
            fs::write(&path, b"base \xF0\n").unwrap();

            let mut saved_tab = TabState::file(TabKey(1), &path);
            saved_tab.encoding = Some("windows-1254".to_owned());
            let state = WorkspaceState {
                tabs: vec![saved_tab],
                active: Some(TabKey(1)),
                ..WorkspaceState::default()
            };
            StateStore::open(&profile).unwrap().save(&state).unwrap();
            let meta = DraftMeta {
                origin: Some(path.clone()),
                title: "a.txt".to_owned(),
                encoding: Some("windows-1254".to_owned()),
                base: BaseFingerprint::of(&path).ok(),
                disk_encoding: Some("windows-1254".to_owned()),
            };
            let draft_text = "base ğ\nlocal edit\n";
            {
                let journal =
                    Journal::open(profile.join("journal"), RetentionPolicy::default()).unwrap();
                let outcome = journal
                    .snapshot(rustpad_session::journal::SnapshotRequest {
                        id: draft_id_for(TabKey(1)),
                        source_revision: 1,
                        meta: &meta,
                        text: draft_text,
                    })
                    .unwrap();
                assert!(outcome.confirmed_revision().is_some());
            }
            // Replace the file with one above the large-file threshold while
            // RustPad is closed: recovery classifies the draft as externally
            // changed and loads the disk copy with the recorded codec.
            let large_len =
                crate::wiring::performance::DEFAULT_LARGE_FILE_BYTES as usize + 1024 * 1024;
            let mut large = Vec::with_capacity(large_len);
            while large.len() < large_len {
                large.extend_from_slice(b"external large line\n");
            }
            large.truncate(large_len);
            fs::write(&path, &large).unwrap();

            let window = gtk::Window::new();
            let shell = crate::launch::main_window_at(&window, Some(&profile));
            shell.present();
            let context = gtk::glib::MainContext::default();
            for _ in 0..20 {
                while context.iteration(false) {}
            }

            let runtime = shell.session().expect("session runtime");
            let offer = runtime.recovery_offer().expect("recovery offer retained");
            let externally_changed = rustpad_session::recovery::RecoveryKind::ExternallyChanged;
            assert!(
                offer
                    .candidates
                    .iter()
                    .any(|candidate| candidate.kind == externally_changed),
                "the replaced file makes the draft an external change"
            );
            let tabs = shell.tabs().tabs();
            let recovered = tabs
                .iter()
                .find(|tab| tab.path().is_none() && tab.engine().text() == draft_text)
                .cloned()
                .expect("recovered draft still restored");
            assert!(recovered.is_dirty());
            let disk_tab_open = tabs
                .iter()
                .any(|tab| tab.path().as_deref() == Some(path.as_path()));
            assert!(
                !disk_tab_open,
                "the non-UTF-8 large disk copy cannot open in the viewer"
            );
            let parked = runtime.parked_tabs();
            let entry = parked
                .iter()
                .find(|item| item.tab.path.as_deref() == Some(path.as_path()))
                .expect("the failed large disk copy is kept as parked");
            assert!(
                entry.reason.contains("UTF-8"),
                "the parked reason explains the failure: {}",
                entry.reason
            );

            // The next workspace save keeps the parked file.
            runtime.flush_state(shell.tabs()).unwrap();
            let reloaded = StateStore::open(&profile).unwrap().load();
            assert!(
                reloaded
                    .state
                    .parked
                    .iter()
                    .any(|item| item.tab.path.as_deref() == Some(path.as_path())),
                "the saved workspace still remembers the parked large file"
            );
            assert_eq!(
                fs::read(&path).unwrap().len(),
                large_len,
                "restore never rewrites the disk copy"
            );

            window.destroy();
            drop(recovered);
            drop(runtime);
            drop(shell);
            drop(window);
        });
    }

    /// Regression (T091 fix-21): if the disk copy read during recovery now
    /// decodes to text containing U+0000, fail closed: never load it into the
    /// editable buffer, keep the recovered unsaved text as an untitled dirty
    /// draft and leave both the draft journal and the disk bytes intact.
    #[test]
    fn t091_nul_disk_copy_recovery_read_fails_closed_and_keeps_draft_text() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("nul-recovered");
            let profile = scratch.path("profile");
            let path = scratch.path("a.txt");
            fs::write(&path, b"base\n").unwrap();

            let mut saved_tab = TabState::file(TabKey(1), &path);
            saved_tab.encoding = Some("utf-8".to_owned());
            let state = WorkspaceState {
                tabs: vec![saved_tab],
                active: Some(TabKey(1)),
                ..WorkspaceState::default()
            };
            StateStore::open(&profile).unwrap().save(&state).unwrap();
            let meta = DraftMeta {
                origin: Some(path.clone()),
                title: "a.txt".to_owned(),
                encoding: Some("utf-8".to_owned()),
                base: BaseFingerprint::of(&path).ok(),
                disk_encoding: Some("utf-8".to_owned()),
            };
            let draft_text = "base\nunsaved draft\n";
            {
                let journal =
                    Journal::open(profile.join("journal"), RetentionPolicy::default()).unwrap();
                let outcome = journal
                    .snapshot(rustpad_session::journal::SnapshotRequest {
                        id: draft_id_for(TabKey(1)),
                        source_revision: 1,
                        meta: &meta,
                        text: draft_text,
                    })
                    .unwrap();
                assert!(outcome.confirmed_revision().is_some());
            }
            let disk_bytes = b"head\0tail\n";
            fs::write(&path, disk_bytes).unwrap();

            let window = gtk::Window::new();
            let shell = crate::launch::main_window_at(&window, Some(&profile));
            shell.present();
            let context = gtk::glib::MainContext::default();
            for _ in 0..20 {
                while context.iteration(false) {}
            }

            let recovered = shell
                .tabs()
                .tabs()
                .into_iter()
                .find(|tab| tab.is_recovered() && tab.engine().text() == draft_text)
                .expect("recovered draft keeps its unsaved text");
            assert_eq!(
                recovered.path(),
                None,
                "invalid disk read falls back to an untitled recovered draft"
            );
            assert!(recovered.is_dirty());
            assert!(!recovered.is_pristine());
            let runtime = shell.session().expect("session runtime");
            assert!(
                runtime
                    .journal()
                    .recover()
                    .unwrap()
                    .draft(draft_id_for(TabKey(1)))
                    .is_some(),
                "the recovery journal record was kept"
            );
            assert_eq!(fs::read(&path).unwrap(), disk_bytes);

            window.destroy();
            drop(recovered);
            drop(runtime);
            drop(shell);
            drop(window);
        });
    }

    #[test]
    fn t065_capture_records_tab_and_independent_view_state_without_dirty_text() {
        gtk_thread::run(|| {
            let window = gtk::Window::new();
            let shell = Shell::new(&window);
            crate::wiring::core::install_wiring(&shell);
            shell.present();
            let tab = shell.current().unwrap();
            tab.engine().load("alpha\nbeta\ngamma\n");
            tab.set_cursor_byte(6);
            assert!(tab
                .split(rustpad_editor::split::SplitOrientation::Horizontal)
                .is_ok());
            assert!(tab.secondary_pane().is_some());
            tab.apply_view_state(&rustpad_session::state::ViewState::at(12), false);
            tab.apply_view_state(&rustpad_session::state::ViewState::at(6), true);
            let state = capture_workspace(shell.tabs());
            assert_eq!(state.tabs.len(), 1);
            assert_eq!(state.layout.split, StateSplit::Horizontal);
            assert!(state.tabs[0].secondary.is_some());
            assert_ne!(
                state.tabs[0].primary.cursor,
                state.tabs[0].secondary.as_ref().unwrap().cursor
            );
            window.destroy();
        });
    }
}
