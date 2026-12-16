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

use std::cell::RefCell;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::Duration;

use gtk::glib;
use gtk::prelude::*;

use rustpad_session::journal::{
    BaseFingerprint, DraftMeta, Journal, JournalStatus, JournalWriter, PendingSnapshot,
    RetentionPolicy, WriterEvent,
};
use rustpad_session::recovery::{
    apply_choice, draft_id_for, import_legacy, key_source, offer, ChoiceOutcome, RecoveredTab,
    RecoveryChoice, RecoveryOffer, TabContent,
};
use rustpad_session::state::{
    plan_restore, FileStamp, FsProbe, ParkedTab, SplitOrientation as StateSplit, StateStore,
    StateWriter, TabKey, TabState, ViewLayout, WorkspaceState,
};

use crate::encoding::Encoding;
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

/// Single-writer lease for one private profile directory. The lease is a
/// small lock file containing the owner's PID; a stale lock left by a killed
/// process is detected through `/proc` and replaced safely.
pub struct ProfileLease {
    path: PathBuf,
    pid: u32,
}

impl ProfileLease {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ProfileLease {
    fn drop(&mut self) {
        let current = fs::read_to_string(&self.path).unwrap_or_default();
        if current.trim() == self.pid.to_string() {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Acquire the profile lease. Returns `Ok(None)` when another live instance
/// holds it.
pub fn acquire_lock(root: &Path) -> io::Result<Option<ProfileLease>> {
    fs::create_dir_all(root)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(root, fs::Permissions::from_mode(0o700));
    }
    let path = root.join("profile.lock");
    for _ in 0..3 {
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                let pid = std::process::id();
                writeln!(file, "{pid}")?;
                file.sync_all()?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
                }
                return Ok(Some(ProfileLease { path, pid }));
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let existing = fs::read_to_string(&path)
                    .ok()
                    .and_then(|text| text.trim().parse::<u32>().ok());
                let live = existing.is_some_and(|pid| {
                    pid == std::process::id() || Path::new(&format!("/proc/{pid}")).exists()
                });
                if live {
                    return Ok(None);
                }
                let _ = fs::remove_file(&path);
            }
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

/// Live session runtime for one window profile.
pub struct SessionRuntime {
    root: PathBuf,
    _lease: ProfileLease,
    state_store: Arc<StateStore>,
    state_writer: StateWriter,
    journal: Arc<Journal>,
    journal_writer: JournalWriter,
    journal_events: RefCell<Receiver<WriterEvent>>,
    recovery: RefCell<Option<RecoveryOffer>>,
    parked: RefCell<Vec<ParkedTab>>,
    last_error: RefCell<Option<String>>,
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
            _lease: lease,
            state_store,
            state_writer,
            journal,
            journal_writer,
            journal_events: RefCell::new(journal_events),
            recovery: RefCell::new(None),
            parked: RefCell::new(Vec::new()),
            last_error: RefCell::new(None),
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

    /// Submit the current shell state to the background state writer.
    pub fn submit_state(&self, host: &TabHost) {
        let mut state = capture_workspace(host);
        state.parked = self.parked.borrow().clone();
        state.normalize();
        self.state_writer.submit(state);
    }

    /// Persist the current state and flush the journal. Used at quit, never
    /// during ordinary editing.
    pub fn flush(&self, host: &TabHost) -> Result<(), String> {
        let mut state = capture_workspace(host);
        state.parked = self.parked.borrow().clone();
        state.normalize();
        self.state_writer.submit(state);
        self.state_writer
            .flush(Duration::from_secs(5))
            .map_err(|error| {
                *self.last_error.borrow_mut() = Some(error.clone());
                error
            })?;
        self.journal_writer.flush();
        if let Some(message) = self.journal.status().user_message() {
            *self.last_error.borrow_mut() = Some(message.to_owned());
        }
        Ok(())
    }

    /// Queue a durable snapshot of one dirty/untitled document. The journal
    /// writer coalesces bursts and the journal itself skips unchanged text.
    pub fn submit_journal(&self, tab: &Tab) {
        let text = tab.engine().text();
        let path = tab.path();
        if !tab.is_dirty() && (path.is_some() || text.is_empty()) {
            return;
        }
        let id = tab.draft_id().unwrap_or_else(|| draft_id_for(tab.key()));
        tab.set_draft_id(Some(id));
        let meta = DraftMeta {
            origin: path.clone(),
            title: tab.title(),
            encoding: Some(tab.document_encoding().save_encoding().label().to_owned()),
            base: tab.base_fingerprint().or_else(|| {
                path.as_deref()
                    .and_then(|path| BaseFingerprint::of(path).ok())
            }),
        };
        self.journal_writer.submit(PendingSnapshot {
            id,
            source_revision: tab.engine().version().revision.0,
            meta,
            text,
        });
    }

    /// Mark the journal revisions covered by a successful save. The newest
    /// covered revision is retained in the bounded backup history.
    pub fn mark_saved(&self, tab: &Tab, source_revision: u64) {
        let id = tab.draft_id().unwrap_or_else(|| draft_id_for(tab.key()));
        let _ = self.journal.mark_saved(id, source_revision);
    }

    /// Discard recovery content only after a deliberate discard.
    pub fn discard_draft(&self, tab: &Tab) {
        if let Some(id) = tab.draft_id() {
            self.journal_writer.cancel(id);
            let _ = self.journal.discard(id);
        }
    }

    /// Drain writer events on the GTK thread and return the latest health
    /// warning, if any.
    pub fn poll_journal_events(&self) -> Option<String> {
        let mut warning = None;
        let mut receiver = self.journal_events.borrow_mut();
        while let Ok(event) = receiver.try_recv() {
            if let WriterEvent::Failed { message, .. } = event {
                warning = Some(format!(
                    "Unsaved changes could not be protected ({message}). They are only kept in memory."
                ));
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

fn restore_split_ratio(workspace: &rustpad_editor::split::SplitWorkspace, ratio_permille: u16) {
    let paned = workspace.paned().clone();
    let tries = Rc::new(std::cell::Cell::new(0u32));
    glib::timeout_add_local(Duration::from_millis(20), move || {
        let width = paned.width();
        if width > 0 || tries.get() >= 25 {
            let position = if width > 0 {
                ((i64::from(width) * i64::from(ratio_permille)) / 1000) as i32
            } else {
                paned.position()
            };
            paned.set_position(position);
            glib::ControlFlow::Break
        } else {
            tries.set(tries.get() + 1);
            glib::ControlFlow::Continue
        }
    });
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
    let ratio_permille = active_tab
        .as_ref()
        .and_then(|tab| tab.split_workspace())
        .map(|workspace| {
            let paned = workspace.paned();
            let width = paned.width().max(0) as i64;
            if width > 0 {
                ((i64::from(paned.position().max(0)) * 1000) / width).clamp(50, 950) as u16
            } else {
                500
            }
        })
        .unwrap_or(500);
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
        window: None,
    };
    let tabs = tabs
        .iter()
        .map(|tab| TabState {
            key: tab.key(),
            path: tab.path(),
            title: tab.title(),
            language: tab.language_choice(),
            primary: tab.view_state(false),
            secondary: tab.is_split().then(|| tab.view_state(true)),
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
    };
    state.normalize();
    state
}

fn apply_saved_tab_views(tab: &Tab, saved: &TabState, shell: &Shell) {
    let detected = match tab.path() {
        Some(path) => shell.detect_language(&path, &tab.engine().text()),
        None => None,
    };
    tab.apply_language_choice(&saved.language, detected);
    tab.apply_manual_bookmarks(&saved.bookmarks);
    tab.apply_view_state(&saved.primary, false);
}

fn open_recovered_tab(
    shell: &Rc<Shell>,
    recovered: RecoveredTab,
    messages: &mut Vec<String>,
) -> Option<(TabKey, Rc<Tab>, TabState)> {
    let saved = recovered.tab.clone();
    let text_for_detect = match &recovered.content {
        TabContent::Recovered(text) => text.clone(),
        TabContent::LoadFromDisk => String::new(),
    };
    let path = saved.path.clone();
    let title = saved.title.clone();
    let tab = shell.tabs().add_untitled_with_name(title);
    tab.set_key(saved.key);
    shell.tabs().reserve_key(saved.key);
    match recovered.content {
        TabContent::Recovered(text) => match (&path, recovered.draft) {
            (Some(path), Some(_)) => match FileState::open(shell.store().as_ref(), path) {
                Ok((state, _disk_text)) => {
                    tab.set_file_state_and_text(state, &text);
                }
                Err(error) => {
                    messages.push(format!(
                        "Could not read {} while restoring recovery content: {error}",
                        path.display()
                    ));
                    tab.set_file_state_and_text(FileState::untitled(), &text);
                }
            },
            _ => {
                tab.set_file_state_and_text(FileState::untitled(), &text);
            }
        },
        TabContent::LoadFromDisk => match &path {
            Some(path) => match FileState::open(shell.store().as_ref(), path) {
                Ok((state, text)) => {
                    tab.load_file(state, &text);
                }
                Err(error) => {
                    messages.push(format!(
                        "Could not restore {} from disk: {error}",
                        path.display()
                    ));
                    return None;
                }
            },
            None => return None,
        },
    }
    tab.set_draft_id(recovered.draft);
    tab.set_base_fingerprint(recovered.base.or_else(|| {
        path.as_deref()
            .and_then(|path| BaseFingerprint::of(path).ok())
    }));
    if let Some(label) = recovered.encoding.as_deref() {
        if let Some(encoding) = Encoding::from_label(label).or_else(|| {
            Encoding::ALL
                .into_iter()
                .find(|encoding| encoding.display_name() == label)
        }) {
            tab.set_document_encoding(crate::encoding::DocumentEncoding::new(encoding));
        }
    }
    let detected = match &path {
        Some(path) => shell.detect_language(path, &text_for_detect),
        None => None,
    };
    tab.apply_language_choice(&saved.language, detected);
    tab.apply_manual_bookmarks(&saved.bookmarks);
    tab.apply_view_state(&saved.primary, false);
    if let Some(path) = path.as_deref() {
        let _ = shell
            .with_conflicts(|manager| manager.track_opened(tab.id(), shell.store().as_ref(), path));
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

    if !loaded.legacy_drafts.is_empty() {
        if let Err(error) = import_legacy(&runtime.journal, &loaded.legacy_drafts) {
            messages.push(format!("Could not import legacy drafts: {error}"));
        }
    }
    let recovery = match offer(&runtime.journal, &loaded.state) {
        Ok(offer) => offer,
        Err(error) => {
            messages.push(format!("Could not read the draft journal: {error}"));
            RecoveryOffer::default()
        }
    };
    messages.extend(recovery.notices.clone());
    *runtime.recovery.borrow_mut() = Some(recovery.clone());

    let plan = plan_restore(&loaded.state, &FsProbe, &|tab: &TabState| {
        recovery.has_recovery_for(tab)
    });
    messages.extend(plan.notices.clone());
    *runtime.parked.borrow_mut() = plan.parked.clone();

    let placeholder = match shell.tabs().tabs().as_slice() {
        [tab] if tab.is_pristine() => Some(tab.id()),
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
                        if let Some(entry) = open_recovered_tab(shell, recovered, &mut messages) {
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
                tab.apply_view_state(&restored.tab.primary, false);
                tab.apply_manual_bookmarks(&restored.tab.bookmarks);
                tab.apply_language_choice(&restored.tab.language, None);
                opened.push((restored.tab.key, tab, restored.tab.clone()));
            }
            Some(path) => match FileState::open(shell.store().as_ref(), &path) {
                Ok((state, text)) => {
                    let tab = shell
                        .tabs()
                        .add_untitled_with_name(restored.tab.title.clone());
                    tab.set_key(restored.tab.key);
                    shell.tabs().reserve_key(restored.tab.key);
                    tab.load_file(state, &text);
                    apply_saved_tab_views(&tab, &restored.tab, shell);
                    let _ = shell.with_conflicts(|manager| {
                        manager.track_opened(tab.id(), shell.store().as_ref(), &path)
                    });
                    opened.push((restored.tab.key, tab, restored.tab.clone()));
                }
                Err(error) => {
                    messages.push(format!(
                        "Could not restore {}: {error}. The tab was kept as parked.",
                        path.display()
                    ));
                    let mut parked = runtime.parked.borrow_mut();
                    if !parked.iter().any(|item| item.tab.key == restored.tab.key) {
                        parked.push(ParkedTab {
                            tab: restored.tab.clone(),
                            after: None,
                            reason: error.to_string(),
                        });
                    }
                }
            },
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
                    if let Some(entry) = open_recovered_tab(shell, recovered, &mut messages) {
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

    // Restore each tab's split orientation and both independent view states.
    let active_split = orientation_to_editor(plan.layout.split);
    for (key, tab, saved) in &opened {
        let split_orientation = if saved.secondary.is_some() {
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
                if let Some(workspace) = tab.split_workspace() {
                    restore_split_ratio(&workspace, plan.layout.ratio_permille);
                }
            }
        }
    }

    let active = active_key
        .and_then(|key| opened.iter().find(|(tab_key, _, _)| *tab_key == key))
        .map(|(_, tab, _)| tab.clone())
        .or_else(|| opened.first().map(|(_, tab, _)| tab.clone()));
    if let Some(tab) = active {
        shell.show_tab(&tab);
    }
    if shell.tabs().is_empty() {
        shell.tabs().add_untitled();
    }
    runtime.submit_state(&shell.tabs());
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
        assert!(acquire_lock(&root).unwrap().is_some(), "lease released");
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
            let state = capture_workspace(&shell.tabs());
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
