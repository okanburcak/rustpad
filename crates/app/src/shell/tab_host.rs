//! Tab host: a GtkNotebook with one real `SourceEngine` per document.
//!
//! Each tab owns its engine (and therefore its single undo history), the
//! storage `FileState` that remembers path, BOM/encoding and the saved text,
//! one shared file watcher, one document encoding state and one journal draft
//! identity. Split views of the same tab wrap the same GtkSourceBuffer, so a
//! watcher, journal record and undo history are shared while each view keeps
//! its own cursor and scrolling.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use gtk::glib;
use gtk::prelude::*;
use rustpad_contracts::{byte_to_char, char_to_byte, Version};
use rustpad_document::cache::{
    CacheError, DocumentCache, MemoryStats, SharedBytes, SharedText, TextSnapshot,
};
use rustpad_document::{DocumentId as CacheDocumentId, Revision as CacheRevision};
use rustpad_editor::follow::FollowMode;
use rustpad_editor::split::{
    EditorPane, SharedDocument, SplitOrientation as EditorSplit, SplitWorkspace,
};
use rustpad_session::journal::{BaseFingerprint, DraftId};
use rustpad_session::state::{LanguageChoice, TabKey, ViewState};
use rustpad_storage::files::{is_read_only, read_exact, FileState};
use rustpad_storage::watch::{FileVersion, FileWatcher};
use rustpad_storage::{Encoding as LegacyEncoding, FileFormat, LineEnding};
use sourceview5::prelude::ViewExt;

use crate::encoding::{is_auto_detected_encoding, DocumentEncoding, Encoding, EncodingStatus};
use crate::ports::{DocumentId, EditorEngine, FileStore, Language, SourceEngine, StorageError};
use crate::readonly::EditPermissions;

/// Minimum time without a snapshot request before idle trimming.
const MEMORY_IDLE_TRIM_SECONDS: u32 = 5;

fn cache_document(id: DocumentId) -> CacheDocumentId {
    CacheDocumentId::from_raw(id.0)
}

fn cache_revision(version: Version) -> CacheRevision {
    CacheRevision {
        document: cache_document(version.document),
        number: version.revision.0,
    }
}

/// Per-window T086 memory cache shared by every open tab. Snapshots are
/// materialized only when a real consumer (search, tools) asks for one and are
/// released on edit, close and idle/explicit trim. The editor buffer and its
/// GTK undo/recovery data are never duplicated here.
struct EditorMemory {
    cache: RefCell<DocumentCache>,
    last_request: Cell<Option<Instant>>,
}

impl EditorMemory {
    fn new() -> Self {
        Self {
            cache: RefCell::new(DocumentCache::new()),
            last_request: Cell::new(None),
        }
    }

    fn open(&self, document: DocumentId) {
        let _ = self.cache.borrow_mut().open(cache_document(document));
    }

    fn snapshot(
        &self,
        version: Version,
        load: impl FnOnce() -> String,
    ) -> Result<TextSnapshot, CacheError> {
        let document = cache_document(version.document);
        let revision = cache_revision(version);
        let snapshot = self.cache.borrow_mut().snapshot(document, revision, load)?;
        self.last_request.set(Some(Instant::now()));
        Ok(snapshot)
    }

    fn invalidate(&self, document: DocumentId) -> Option<TextSnapshot> {
        self.cache.borrow_mut().invalidate(cache_document(document))
    }

    fn close(&self, document: DocumentId) {
        let _ = self
            .cache
            .borrow_mut()
            .close(cache_document(document), None);
    }

    fn trim_idle(&self) -> usize {
        self.last_request.set(None);
        self.cache.borrow_mut().trim_idle()
    }

    fn trim_if_idle(&self, now: Instant) {
        let delay = Duration::from_secs(u64::from(MEMORY_IDLE_TRIM_SECONDS));
        if self
            .last_request
            .get()
            .is_some_and(|last| now.duration_since(last) >= delay)
        {
            self.trim_idle();
        }
    }

    fn trim_snapshots_to(&self, max_bytes: usize) -> usize {
        self.cache.borrow_mut().trim_snapshots_to(max_bytes)
    }

    fn stats(&self) -> MemoryStats {
        self.cache.borrow().stats()
    }

    fn cached_snapshot(&self, document: DocumentId) -> Option<TextSnapshot> {
        self.cache
            .borrow()
            .cached_snapshot(cache_document(document))
    }
}

struct SplitView {
    workspace: SplitWorkspace,
    orientation: EditorSplit,
    /// This tab's own divider position in permille of the paned extent along
    /// its orientation. Kept per tab so a split tab that is not on screen
    /// (and therefore has no allocation to measure) still reports and
    /// restores its own layout rather than the active tab's.
    ratio: Rc<Cell<u16>>,
    /// True while a restored ratio waits for the paned's first allocation.
    pending: Rc<Cell<bool>>,
}

/// Default divider position in permille.
pub const DEFAULT_SPLIT_RATIO_PERMILLE: u16 = 500;

fn clamp_ratio(ratio: u16) -> u16 {
    ratio.clamp(50, 950)
}

/// Size of `paned` along the axis its divider moves on.
fn paned_extent(paned: &gtk::Paned) -> i32 {
    match paned.orientation() {
        gtk::Orientation::Vertical => paned.height(),
        _ => paned.width(),
    }
}

fn measured_ratio(paned: &gtk::Paned) -> Option<u16> {
    let extent = paned_extent(paned);
    (extent > 0).then(|| {
        clamp_ratio(((i64::from(paned.position().max(0)) * 1000) / i64::from(extent)) as u16)
    })
}

struct FollowState {
    mode: FollowMode,
}

pub struct Tab {
    engine: SourceEngine,
    /// Notebook page container. Normally it contains only the primary scrolled
    /// view; while split it contains the two-pane split workspace instead.
    page: gtk::Box,
    primary_scrolled: gtk::ScrolledWindow,
    label: gtk::Label,
    untitled_name: String,
    file: RefCell<FileState>,
    key: Cell<TabKey>,
    encoding: RefCell<DocumentEncoding>,
    /// Whether the document's current disk codec was chosen explicitly rather
    /// than detected from the file's BOM/UTF-8. Auto-detected tabs must let
    /// watcher reloads re-detect a BOM that was added or removed externally.
    encoding_explicit: Cell<bool>,
    /// T063 policy: the user's explicit read-only mode and the filesystem
    /// restriction of the current path are tracked independently. Log
    /// following adds its own guard on top (see [`Tab::is_read_only`]).
    permissions: Cell<EditPermissions>,
    /// Text restored from the recovery journal that was neither saved nor
    /// deliberately discarded yet. Such a tab counts as dirty even when the
    /// recovered text equals its (empty) baseline.
    recovered: Cell<bool>,
    /// `None` = auto-detect, `Some(None)` = forced plain text,
    /// `Some(Some(lang))` = forced language.
    language_override: RefCell<Option<Option<Language>>>,
    watcher: RefCell<Option<FileWatcher>>,
    /// Exact bytes the buffer was decoded from or last saved as, shared by
    /// reference-counted handles so baseline checks never copy the file again.
    raw_baseline: RefCell<Option<SharedBytes>>,
    /// T086 per-window bounded cache of derived text snapshots.
    memory: Rc<EditorMemory>,
    draft_id: Cell<Option<DraftId>>,
    base: RefCell<Option<BaseFingerprint>>,
    split: RefCell<Option<SplitView>>,
    follow: RefCell<Option<FollowState>>,
    /// True while this (inactive) tab's buffer is detached from the display's
    /// PRIMARY selection clipboard. See [`Tab::release_primary`].
    primary_released: Cell<bool>,
    /// Per-tab rectangular/multicaret controller installed by production
    /// wiring.  Owned by the tab so closing it drops the controller (and its
    /// buffer references) with no global strong retention.
    selection: RefCell<Option<Rc<crate::wiring::selection::SelectionController>>>,
    /// Per-tab search highlighting and search-created bookmark controller
    /// installed by the search wiring. Dropped with the tab.
    search_marks: RefCell<Option<Rc<rustpad_editor::search_marks::LiveSearchMarks>>>,
    /// Per-tab rendering budget controller installed by the performance
    /// wiring (T088). Dropped with the tab; it automatically pauses/restores
    /// syntax highlighting, folding, wrapping and match overlays.
    render_budget: RefCell<Option<Rc<rustpad_editor::budgets::RenderBudgetController>>>,
    /// Large-file policy: a file above the configured viewer threshold opens
    /// read-only so expensive editing is not permitted until another (small)
    /// file replaces the tab's content. This is separate from the user's
    /// explicit read-only mode and filesystem restrictions.
    large_file_mode: Cell<bool>,
    /// T091 virtualized read-only large-file viewer for files above the
    /// viewer threshold. Its GTK buffers hold only the visible viewport.
    large_view: RefCell<Option<crate::wiring::performance::large::LargeFileTab>>,
}

fn codec_encoding_from_legacy(encoding: LegacyEncoding) -> Encoding {
    match encoding {
        LegacyEncoding::Utf8 => Encoding::Utf8,
        LegacyEncoding::Utf8Bom => Encoding::Utf8Bom,
        LegacyEncoding::Utf16LeBom => Encoding::Utf16LeBom,
        LegacyEncoding::Utf16BeBom => Encoding::Utf16BeBom,
    }
}

fn legacy_encoding_from_codec(encoding: Encoding) -> Option<LegacyEncoding> {
    match encoding {
        Encoding::Utf8 => Some(LegacyEncoding::Utf8),
        Encoding::Utf8Bom => Some(LegacyEncoding::Utf8Bom),
        Encoding::Utf16LeBom => Some(LegacyEncoding::Utf16LeBom),
        Encoding::Utf16BeBom => Some(LegacyEncoding::Utf16BeBom),
        _ => None,
    }
}

/// Clamp a saved caret/anchor pair to `text`: each offset is limited to the
/// text length and moved down to the nearest character boundary, and an
/// anchor equal to the caret is dropped.
pub(crate) fn clamped_selection(
    text: &str,
    cursor: usize,
    anchor: Option<usize>,
) -> (usize, Option<usize>) {
    let floor = |offset: usize| {
        let mut offset = offset.min(text.len());
        while !text.is_char_boundary(offset) {
            offset -= 1;
        }
        offset
    };
    let cursor = floor(cursor);
    let anchor = anchor.map(floor).filter(|anchor| *anchor != cursor);
    (cursor, anchor)
}

/// Apply a restored scroll position once the view has a laid-out adjustment.
fn restore_scroll_adjustment(adjustment: gtk::Adjustment, target: i32) {
    if target <= 0 {
        return;
    }
    let tries = Rc::new(Cell::new(0u32));
    glib::timeout_add_local(Duration::from_millis(20), move || {
        let lower = adjustment.lower();
        let max = (adjustment.upper() - adjustment.page_size()).max(lower);
        if max > lower || tries.get() >= 25 {
            adjustment.set_value(f64::from(target).clamp(lower, max));
            glib::ControlFlow::Break
        } else {
            tries.set(tries.get() + 1);
            glib::ControlFlow::Continue
        }
    });
}

fn recovery_fingerprint(version: &FileVersion) -> Option<BaseFingerprint> {
    version.modified.map(|modified| BaseFingerprint {
        len: version.len,
        modified_ns: modified
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX))
            .unwrap_or(0),
    })
}

impl Tab {
    /// Keep an inactive tab's selection when another tab selects text.
    ///
    /// GTK attaches the buffer of every realized text view to the display's
    /// PRIMARY clipboard, and a buffer that loses PRIMARY ownership collapses
    /// its selection. With several tabs open, selecting in one tab would then
    /// clear the selection of every other tab. Only the current tab takes
    /// part in PRIMARY; the others are detached here, with their caret and
    /// selection restored exactly. Visual-only: no text, undo or dirty change.
    fn release_primary(&self) {
        if self.primary_released.get() {
            return;
        }
        let view = self.engine.view();
        if !view.is_realized() {
            // Not attached yet; the realize hook handles it later.
            return;
        }
        let buffer = self.engine.buffer();
        let insert = buffer.iter_at_mark(&buffer.get_insert()).offset();
        let bound = buffer.iter_at_mark(&buffer.selection_bound()).offset();
        buffer.remove_selection_clipboard(&view.primary_clipboard());
        self.primary_released.set(true);
        buffer.select_range(
            &buffer.iter_at_offset(insert),
            &buffer.iter_at_offset(bound),
        );
    }

    /// Re-attach the buffer to PRIMARY (tab became current or the view is
    /// being unrealized, which removes the attachment GTK added itself).
    fn reclaim_primary(&self) {
        if self.primary_released.replace(false) {
            let view = self.engine.view();
            self.engine
                .buffer()
                .add_selection_clipboard(&view.primary_clipboard());
        }
    }

    pub fn id(&self) -> DocumentId {
        self.engine.version().document
    }

    pub fn key(&self) -> TabKey {
        self.key.get()
    }

    pub fn set_key(&self, key: TabKey) {
        self.key.set(key);
    }

    pub fn draft_id(&self) -> Option<DraftId> {
        self.draft_id.get()
    }

    pub fn set_draft_id(&self, draft: Option<DraftId>) {
        self.draft_id.set(draft);
    }

    pub fn base_fingerprint(&self) -> Option<BaseFingerprint> {
        *self.base.borrow()
    }

    pub fn set_base_fingerprint(&self, base: Option<BaseFingerprint>) {
        *self.base.borrow_mut() = base;
    }

    pub fn engine(&self) -> &SourceEngine {
        &self.engine
    }

    pub fn page(&self) -> &gtk::Box {
        &self.page
    }

    /// The primary scrolled window (also used as the follow viewport).
    pub fn scrolled(&self) -> &gtk::ScrolledWindow {
        &self.primary_scrolled
    }

    /// The live rectangular/multicaret controller for this tab, if installed.
    pub fn selection_controller(
        &self,
    ) -> Option<Rc<crate::wiring::selection::SelectionController>> {
        self.selection.borrow().clone()
    }

    /// Attach the production selection controller to this tab.
    pub fn set_selection_controller(
        &self,
        controller: Rc<crate::wiring::selection::SelectionController>,
    ) {
        *self.selection.borrow_mut() = Some(controller);
    }

    /// The live search marks controller for this tab, if attached.
    pub fn search_marks(&self) -> Option<Rc<rustpad_editor::search_marks::LiveSearchMarks>> {
        self.search_marks.borrow().clone()
    }

    /// Attach the per-tab search marks controller.
    pub fn set_search_marks(&self, marks: Rc<rustpad_editor::search_marks::LiveSearchMarks>) {
        *self.search_marks.borrow_mut() = Some(marks);
    }

    /// The per-tab rendering budget controller, if performance wiring is
    /// attached.
    pub fn render_budget(&self) -> Option<Rc<rustpad_editor::budgets::RenderBudgetController>> {
        self.render_budget.borrow().clone()
    }

    /// Attach the per-tab rendering budget controller.
    pub fn attach_render_budget(
        &self,
        budget: Rc<rustpad_editor::budgets::RenderBudgetController>,
    ) {
        *self.render_budget.borrow_mut() = Some(budget);
    }

    /// Whether this tab is currently in the read-only large-file policy mode.
    pub fn is_large_file_mode(&self) -> bool {
        self.large_file_mode.get()
    }

    /// The active virtualized read-only large-file viewer, when this tab
    /// opened a file above the large-viewer threshold.
    pub fn large_view(&self) -> Option<crate::wiring::performance::large::LargeFileTab> {
        self.large_view.borrow().clone()
    }

    /// True when this tab is backed by the virtualized large-file viewer.
    pub fn is_large_view(&self) -> bool {
        self.large_view.borrow().is_some()
    }

    /// True when this tab owns a real editable editor document. The large-file
    /// viewer tab keeps an empty hidden editor placeholder and no editor
    /// document, so encoding, formatting and tool commands must be refused
    /// instead of silently acting on that placeholder.
    pub fn has_editor_document(&self) -> bool {
        self.large_view.borrow().is_none()
    }

    /// Install a virtualized read-only viewer for `path` without loading the
    /// file into a GtkTextBuffer or a recovery-journal draft.
    pub(crate) fn install_large_view(
        &self,
        path: &Path,
        view: crate::wiring::performance::large::LargeFileTab,
    ) {
        self.detach_large_view();
        self.detach_split();
        self.reset_document_state();
        self.recovered.set(false);
        self.large_file_mode.set(true);
        self.set_draft_id(None);
        *self.language_override.borrow_mut() = None;
        *self.watcher.borrow_mut() = None;
        *self.raw_baseline.borrow_mut() = None;
        *self.base.borrow_mut() = None;
        let mut permissions = self.permissions.get();
        permissions.clear();
        self.permissions.set(permissions);
        let mut state = FileState::untitled();
        state.adopt_saved(
            Some(path),
            "",
            FileFormat {
                encoding: LegacyEncoding::Utf8,
                line_ending: LineEnding::Lf,
            },
        );
        *self.file.borrow_mut() = state;
        *self.encoding.borrow_mut() = DocumentEncoding::new(Encoding::Utf8);
        self.encoding_explicit.set(false);
        self.engine.load("");
        self.engine.view().set_editable(false);
        if self.primary_scrolled.parent().is_some() {
            self.page.remove(&self.primary_scrolled);
        }
        self.page.append(view.widget());
        *self.large_view.borrow_mut() = Some(view);
        self.apply_edit_permissions();
        self.refresh();
    }

    /// Remove a large viewer before the tab is reused for ordinary editable
    /// content or replaced by another large file.
    fn detach_large_view(&self) {
        let Some(view) = self.large_view.borrow_mut().take() else {
            return;
        };
        // A detached viewer must not keep searching or indexing.
        view.cancel_background_work();
        if view.widget().parent().is_some() {
            self.page.remove(view.widget());
        }
        if self.primary_scrolled.parent().is_none() {
            self.page.append(&self.primary_scrolled);
        }
    }

    /// Set or clear the large-file policy mode and apply the edit guard to
    /// every view of this document. Loading new content clears it first, so a
    /// later small file opens in normal editable mode.
    pub fn set_large_file_mode(&self, large: bool) {
        if self.large_file_mode.replace(large) != large {
            self.apply_edit_permissions();
        }
    }

    /// Sorted zero-based lines carrying search-created bookmarks on this tab.
    pub fn search_bookmark_lines(&self) -> Vec<usize> {
        self.search_marks
            .borrow()
            .as_ref()
            .map(|marks| marks.search_bookmark_lines())
            .unwrap_or_default()
    }

    pub fn path(&self) -> Option<PathBuf> {
        self.file.borrow().path().map(Path::to_path_buf)
    }

    /// File name, or "Untitled N".
    pub fn title(&self) -> String {
        self.file
            .borrow()
            .path()
            .and_then(Path::file_name)
            .map_or_else(
                || self.untitled_name.clone(),
                |name| name.to_string_lossy().into_owned(),
            )
    }

    /// Title with a leading `*` while the buffer has unsaved edits.
    pub fn display_title(&self) -> String {
        if self.engine.buffer().is_modified() || self.encoding.borrow().format_dirty() {
            format!("*{}", self.title())
        } else {
            self.title()
        }
    }

    /// Exact check against the last saved text plus pending encoding
    /// conversion. Undoing back to the saved text makes the document clean.
    pub fn is_dirty(&self) -> bool {
        let text_dirty =
            self.engine.buffer().is_modified() && self.file.borrow().is_dirty(&self.engine.text());
        text_dirty || self.encoding.borrow().format_dirty() || self.recovered.get()
    }

    /// Whether this tab holds recovery content that is still pending a
    /// deliberate save or discard.
    pub fn is_recovered(&self) -> bool {
        self.recovered.get()
    }

    /// Mark (or clear) pending recovery content. A recovered tab stays
    /// dirty, so closing it asks to save or discard and a discard removes
    /// the journal record, even when the recovered text is empty.
    pub fn set_recovered(&self, recovered: bool) {
        self.recovered.set(recovered);
        if recovered {
            self.engine.buffer().set_modified(true);
        }
        self.refresh();
    }

    /// Untitled, never edited and empty: may be replaced by an opened file.
    pub fn is_pristine(&self) -> bool {
        let buffer = self.engine.buffer();
        self.file.borrow().path().is_none()
            && buffer.char_count() == 0
            && !buffer.can_undo()
            && !buffer.can_redo()
            && !self.encoding.borrow().format_dirty()
            && !self.recovered.get()
    }

    /// True when any restriction prevents editing: the user's explicit
    /// read-only mode, a filesystem restriction on the current file, or an
    /// active log follow.
    pub fn is_read_only(&self) -> bool {
        self.permissions.get().is_read_only()
            || self.follow.borrow().is_some()
            || self.large_file_mode.get()
    }

    /// The T063 permission state of this document (without the follow
    /// guard, which is reported by [`Tab::is_following`]).
    pub fn edit_permissions(&self) -> EditPermissions {
        self.permissions.get()
    }

    /// Whether the current file is read-only on disk.
    pub fn is_filesystem_read_only(&self) -> bool {
        self.permissions.get().is_filesystem_read_only()
    }

    /// Push the effective guard to every view of this document. Special
    /// selections are non-mutating (they stay usable for Copy); the actual
    /// edit paths in the selection controller check the read-only state.
    fn apply_edit_permissions(&self) {
        let read_only = self.is_read_only();
        let editable = !read_only;
        self.engine.view().set_editable(editable);
        if let Some(split) = self.split.borrow().as_ref() {
            for pane in split.workspace.panes() {
                pane.view().set_editable(editable);
            }
        }
    }

    /// Set the user's explicit read-only mode for every view.
    ///
    /// A filesystem restriction and an active log follow stay in force
    /// whatever the explicit mode is: the follow timer rewrites the buffer
    /// irreversibly, and a read-only file must not become editable.
    pub fn set_read_only(&self, read_only: bool) {
        let mut permissions = self.permissions.get();
        permissions.set_explicit_read_only(read_only);
        self.permissions.set(permissions);
        self.apply_edit_permissions();
    }

    fn set_filesystem_read_only(&self, read_only: bool) {
        let mut permissions = self.permissions.get();
        if permissions.is_filesystem_read_only() != read_only {
            permissions.set_filesystem_read_only(read_only);
            self.permissions.set(permissions);
        }
        self.apply_edit_permissions();
    }

    /// Re-read the current file's permissions. Called after loads, reloads,
    /// renames and saves, and on watcher polls, so a file that became
    /// read-only (or writable) on disk is reflected in the editor. Returns
    /// whether the effective read-only state changed.
    pub fn refresh_filesystem_read_only(&self) -> bool {
        let before = self.is_read_only();
        let read_only = self.path().is_some_and(|path| is_read_only(&path));
        self.set_filesystem_read_only(read_only);
        before != self.is_read_only()
    }

    /// User-facing read-only toggle (File > Read-Only Mode). Refused while
    /// following a log so the live view's guard cannot be switched off, and
    /// refused when only the filesystem keeps the document read-only (the
    /// mode toggle never lifts a filesystem restriction); returns the new
    /// effective read-only state on success.
    pub fn toggle_read_only(&self) -> Result<bool, String> {
        if self.follow.borrow().is_some() {
            return Err(format!(
                "{} is being followed as a log and stays read-only; stop following first",
                self.title()
            ));
        }
        let mut permissions = self.permissions.get();
        if !permissions.is_explicit_read_only() {
            // Re-check the disk first so a stale flag never decides.
            self.refresh_filesystem_read_only();
            permissions = self.permissions.get();
        }
        if !permissions.is_explicit_read_only() && permissions.is_filesystem_read_only() {
            return Err(format!(
                "{} stays read-only: {}. Use Save As to write an editable copy",
                self.title(),
                crate::readonly::ReadOnlyReason::Filesystem.message()
            ));
        }
        self.set_read_only(!permissions.is_explicit_read_only());
        Ok(self.is_read_only())
    }

    pub fn document_encoding(&self) -> DocumentEncoding {
        *self.encoding.borrow()
    }

    pub fn set_document_encoding(&self, encoding: DocumentEncoding) {
        *self.encoding.borrow_mut() = encoding;
    }

    /// Set the document encoding together with whether its codec was chosen
    /// explicitly (as opposed to auto-detected from BOM/UTF-8).
    pub fn set_document_encoding_with_origin(&self, encoding: DocumentEncoding, explicit: bool) {
        *self.encoding.borrow_mut() = encoding;
        self.encoding_explicit.set(explicit);
    }

    pub fn encoding_explicit(&self) -> bool {
        self.encoding_explicit.get()
    }

    pub fn set_encoding_explicit(&self, explicit: bool) {
        self.encoding_explicit.set(explicit);
    }

    /// Codec to decode a changed disk file with while watching. Explicit
    /// codecs and non-auto-detectable encodings keep their codec; an
    /// auto-detected UTF-8/UTF-16 BOM tab returns `None` so storage re-detects
    /// the current BOM instead of decoding with the stale codec.
    pub fn watch_encoding(&self) -> Option<Encoding> {
        let encoding = self.document_encoding().decoded_as();
        if self.encoding_explicit.get() || !is_auto_detected_encoding(encoding) {
            Some(encoding)
        } else {
            None
        }
    }

    pub fn encoding_status(&self) -> EncodingStatus {
        self.encoding.borrow().status(&self.engine.text())
    }

    pub fn language_override(&self) -> Option<Option<Language>> {
        *self.language_override.borrow()
    }

    pub fn language_choice(&self) -> LanguageChoice {
        LanguageChoice::from_override(self.language_override())
    }

    /// Apply an explicit language choice. `None` keeps detection.
    pub fn set_language_override(&self, language: Option<Language>) -> bool {
        let changed = self.engine.set_language(language);
        if changed {
            *self.language_override.borrow_mut() = Some(language);
        }
        changed
    }

    /// Apply a saved language choice. `detected` is used only for `Auto`.
    pub fn apply_language_choice(&self, choice: &LanguageChoice, detected: Option<Language>) {
        match choice.resolve() {
            None => {
                self.engine.set_language(detected);
                *self.language_override.borrow_mut() = None;
            }
            Some(override_lang) => {
                self.engine.set_language(override_lang);
                *self.language_override.borrow_mut() = Some(override_lang);
            }
        }
    }

    /// Set the language from a legacy session language string.
    pub fn set_language_str(&self, language: &Option<String>) {
        if let Some(id) = language {
            let choice = LanguageChoice::from_legacy(id);
            self.apply_language_choice(&choice, None);
        } else {
            self.engine.set_language(None);
            *self.language_override.borrow_mut() = None;
        }
    }

    /// The cursor byte position within the buffer.
    pub fn cursor_byte(&self) -> usize {
        let buffer = self.engine.buffer();
        let text = self.engine.text();
        let mark = buffer.get_insert();
        let iter = buffer.iter_at_mark(&mark);
        char_to_byte(&text, iter.offset() as usize).unwrap_or(0)
    }

    /// Set the cursor position from a byte offset.
    pub fn set_cursor_byte(&self, byte: usize) {
        let buffer = self.engine.buffer();
        let text = self.engine.text();
        let mut byte = byte.min(text.len());
        while byte > 0 && !text.is_char_boundary(byte) {
            byte -= 1;
        }
        let chars = byte_to_char(&text, byte).unwrap_or(0);
        let iter = buffer.iter_at_offset(i32::try_from(chars).unwrap_or(buffer.char_count()));
        buffer.place_cursor(&iter);
    }

    /// The file state (path, format, saved text) of this tab.
    pub fn file_state(&self) -> std::cell::Ref<'_, FileState> {
        self.file.borrow()
    }

    /// The exact saved/loaded raw bytes as a shared handle (no copy).
    pub fn raw_baseline(&self) -> Option<SharedBytes> {
        self.raw_baseline.borrow().clone()
    }

    pub fn set_raw_baseline(&self, bytes: Option<Vec<u8>>) {
        *self.raw_baseline.borrow_mut() = bytes.map(SharedBytes::new);
    }

    /// Return a revision-checked shared snapshot of the current buffer text.
    ///
    /// The first request at a revision materializes the text once; repeated
    /// requests at the same revision share that allocation. The window cache
    /// keeps at most one current snapshot per open document, bounded globally
    /// and per entry, and releases it on edit/close/idle trim.
    pub fn text_snapshot_with_version(&self) -> (Version, TextSnapshot) {
        let version = self.engine.version();
        let snapshot = match self.memory.snapshot(version, || self.engine.text()) {
            Ok(snapshot) => snapshot,
            Err(_) => TextSnapshot::new(
                cache_document(version.document),
                cache_revision(version),
                self.engine.text(),
            ),
        };
        (version, snapshot)
    }

    /// Shared revision-checked text snapshot for consumers that only need the
    /// immutable text and revision.
    pub fn text_snapshot(&self) -> TextSnapshot {
        self.text_snapshot_with_version().1
    }

    /// Shared text handle for the current revision.
    pub fn shared_text(&self) -> SharedText {
        self.text_snapshot().shared()
    }

    /// The cached snapshot for this tab, if the current revision is resident.
    pub fn cached_text_snapshot(&self) -> Option<TextSnapshot> {
        self.memory.cached_snapshot(self.id())
    }

    /// Release this tab's cached derived text (edit/load invalidation).
    pub fn release_cached_text(&self) -> Option<TextSnapshot> {
        self.memory.invalidate(self.id())
    }

    pub fn watcher(&self) -> Option<FileWatcher> {
        self.watcher.borrow().clone()
    }

    /// Adopt `bytes` — the exact content the buffer text was decoded from or
    /// acknowledged against — as the raw save baseline and the shared
    /// watcher's baseline, without trusting a second read of the file. If
    /// another program wrote between that read and now, the watcher reports
    /// the change on its next poll and the pre-save check blocks the write.
    /// Returns whether the disk still holds exactly `bytes`.
    pub fn adopt_loaded_bytes(&self, path: &Path, bytes: &[u8]) -> bool {
        let watcher = self.watcher_for_loaded_bytes(path, bytes);
        let version = watcher.rebase_to_matching_bytes(bytes);
        *self.watcher.borrow_mut() = Some(watcher);
        *self.raw_baseline.borrow_mut() = Some(SharedBytes::new(bytes.to_vec()));
        *self.base.borrow_mut() = version.as_ref().and_then(recovery_fingerprint);
        version.is_some()
    }

    fn watcher_for_loaded_bytes(&self, path: &Path, bytes: &[u8]) -> FileWatcher {
        self.watcher
            .borrow()
            .as_ref()
            .filter(|watcher| watcher.path().as_path() == path)
            .cloned()
            .unwrap_or_else(|| {
                FileWatcher::with_loaded_version(
                    path,
                    FileVersion::of_loaded_bytes(bytes, None, None),
                )
            })
    }

    /// Canonical bytes of `text` in the codec encoding that was actually used
    /// to decode (or save) the document. Single-byte encodings and BOM-less
    /// UTF-16 cannot be represented by the legacy storage format.
    fn bytes_for_codec_text(text: &str, encoding: Encoding) -> Vec<u8> {
        encoding
            .encode_checked(text)
            .or_else(|_| encoding.encode(text))
            .unwrap_or_default()
    }

    /// Resolve the codec encoding for a disk version described by a legacy
    /// format. Custom encodings fall back to UTF-8 in `FileFormat`, so keep
    /// the tab's explicit codec when the legacy value is that fallback.
    fn codec_for_legacy_format(&self, format: FileFormat) -> Encoding {
        let legacy = codec_encoding_from_legacy(format.encoding);
        if format.encoding == LegacyEncoding::Utf8 {
            let current = self.document_encoding().decoded_as();
            if !matches!(current, Encoding::Utf8 | Encoding::Utf8Bom) {
                return current;
            }
        }
        legacy
    }

    pub fn has_watcher(&self) -> bool {
        self.watcher.borrow().is_some()
    }

    fn sync_document_metadata_from_path(&self, path: Option<&Path>) {
        match path {
            Some(path) => {
                let existing = self
                    .watcher
                    .borrow()
                    .as_ref()
                    .is_some_and(|watcher| watcher.path().as_path() == path);
                if !existing {
                    *self.watcher.borrow_mut() = Some(FileWatcher::new(path));
                }
                *self.raw_baseline.borrow_mut() = read_exact(path).ok().map(SharedBytes::new);
                *self.base.borrow_mut() = BaseFingerprint::of(path).ok();
                // Only the filesystem restriction follows the path; the
                // user's explicit mode and an active follow guard stay.
                self.set_filesystem_read_only(is_read_only(path));
            }
            None => {
                *self.watcher.borrow_mut() = None;
                *self.raw_baseline.borrow_mut() = None;
                *self.base.borrow_mut() = None;
                self.set_filesystem_read_only(false);
            }
        }
    }

    /// Safety wrapper used by `load_file` so a read-only target also disables
    /// the buffer view and split panes.
    fn reset_document_state(&self) {
        crate::wiring::editing::reset_document_state(self);
    }

    /// Replace the content with a loaded file, outside the undo history.
    pub fn load_file(&self, state: FileState, text: &str) {
        self.load_file_with_bytes(state, text, None);
    }

    pub(crate) fn load_file_with_bytes(&self, state: FileState, text: &str, bytes: Option<&[u8]>) {
        let path = self.load_file_content(state, text);
        self.sync_loaded_metadata(path.as_deref(), bytes);
        self.refresh();
    }

    fn sync_loaded_metadata(&self, path: Option<&Path>, bytes: Option<&[u8]>) {
        if let (Some(path), Some(bytes)) = (path, bytes) {
            self.adopt_loaded_bytes(path, bytes);
            self.set_filesystem_read_only(is_read_only(path));
        } else {
            self.sync_document_metadata_from_path(path);
        }
    }

    /// Like [`Self::load_file`] for a document that a background worker
    /// already read: the raw save baseline, watcher baseline, recovery base
    /// fingerprint and filesystem read-only flag all come from the worker's
    /// `bytes`, `version` and descriptor metadata. Nothing is read, stat'ed
    /// or hashed here, so installing an async open never blocks the GTK
    /// thread on file I/O.
    pub(crate) fn load_file_from_worker(
        &self,
        state: FileState,
        text: &str,
        bytes: Vec<u8>,
        version: rustpad_storage::watch::FileVersion,
        read_only: bool,
    ) {
        let Some(path) = self.load_file_content(state, text) else {
            self.sync_document_metadata_from_path(None);
            self.refresh();
            return;
        };
        let base = recovery_fingerprint(&version);
        // Keep a watcher shared with split panes for the same path.
        let existing = self
            .watcher
            .borrow()
            .as_ref()
            .filter(|watcher| watcher.path() == path)
            .cloned();
        match existing {
            Some(watcher) => watcher.rebase_to_version(version),
            None => {
                *self.watcher.borrow_mut() = Some(FileWatcher::with_loaded_version(&path, version));
            }
        }
        *self.raw_baseline.borrow_mut() = Some(SharedBytes::new(bytes));
        *self.base.borrow_mut() = base;
        self.set_filesystem_read_only(read_only);
        self.refresh();
    }

    /// Shared part of loading new file content; returns the file's path.
    fn load_file_content(&self, state: FileState, text: &str) -> Option<PathBuf> {
        self.detach_large_view();
        self.reset_document_state();
        let path = state.path().map(Path::to_path_buf);
        let encoding = codec_encoding_from_legacy(state.format().encoding);
        *self.file.borrow_mut() = state;
        // New content always leaves the large-file policy mode; the caller
        // may apply it again after inspecting the new file's size.
        self.large_file_mode.set(false);
        self.engine.load(text);
        self.recovered.set(false);
        self.engine.view().set_editable(!self.is_read_only());
        *self.encoding.borrow_mut() = DocumentEncoding::new(encoding);
        self.encoding_explicit.set(false);
        self.set_draft_id(None);
        *self.language_override.borrow_mut() = None;
        path
    }

    /// Set the file state and replace the buffer content. If the content
    /// differs from `file_state`'s saved text, the buffer is marked modified.
    /// This does NOT write anything to disk.
    pub fn set_file_state_and_text(&self, file_state: FileState, text: &str) {
        self.set_file_state_with_bytes(file_state, text, None);
    }

    pub(crate) fn set_file_state_with_bytes(
        &self,
        file_state: FileState,
        text: &str,
        bytes: Option<&[u8]>,
    ) {
        self.detach_large_view();
        let path = file_state.path().map(Path::to_path_buf);
        let encoding = codec_encoding_from_legacy(file_state.format().encoding);
        let is_dirty = file_state.is_dirty(text);
        *self.file.borrow_mut() = file_state;
        self.large_file_mode.set(false);
        self.engine.load(text);
        self.recovered.set(false);
        if is_dirty {
            self.engine.buffer().set_modified(true);
        }
        *self.encoding.borrow_mut() = DocumentEncoding::new(encoding);
        self.encoding_explicit.set(false);
        self.sync_loaded_metadata(path.as_deref(), bytes);
        self.refresh();
    }

    pub fn set_file_state_only(&self, file_state: FileState) {
        *self.file.borrow_mut() = file_state;
        self.refresh();
    }

    /// Replace the content with a loaded file, outside the undo history.
    pub fn replace_loaded_text(&self, text: &str) {
        self.detach_large_view();
        self.large_file_mode.set(false);
        self.engine.load(text);
        self.apply_edit_permissions();
        self.refresh();
    }

    pub fn apply_view_state(&self, view: &ViewState, secondary: bool) {
        let text = self.engine.text();
        // Saved offsets may point past the end or inside a multibyte scalar
        // when the file changed while RustPad was closed: clamp both down to
        // a character boundary instead of falling back to offset 0.
        let (cursor, anchor) = clamped_selection(&text, view.cursor, view.anchor);
        let anchor = anchor.unwrap_or(cursor);
        if secondary {
            if let Some(split) = self.split.borrow().as_ref() {
                if let Some(pane) = split.workspace.secondary() {
                    if pane.set_caret_and_anchor(cursor, anchor).is_err() {
                        let _ = pane.set_caret_and_anchor(cursor, cursor);
                    }
                    if view.scroll_line > 0 {
                        let buffer = pane.buffer();
                        if let Some(iter) =
                            buffer.iter_at_line(i32::try_from(view.scroll_line).unwrap_or(i32::MAX))
                        {
                            let mark = buffer.create_mark(None, &iter, true);
                            pane.view().scroll_to_mark(&mark, 0.0, true, 0.0, 0.0);
                            buffer.delete_mark(&mark);
                        }
                    }
                    if view.scroll_offset != 0 {
                        let adj = pane.scrolled_window().vadjustment();
                        let lower = adj.lower();
                        let max = (adj.upper() - adj.page_size()).max(lower);
                        adj.set_value((view.scroll_offset as f64).clamp(lower, max));
                        restore_scroll_adjustment(adj, view.scroll_offset);
                    }
                }
            }
            return;
        }
        if let Some(split) = self.split.borrow().as_ref() {
            if let Some(pane) = split.workspace.primary() {
                if pane.set_caret_and_anchor(cursor, anchor).is_err() {
                    let _ = pane.set_caret_and_anchor(cursor, cursor);
                }
                if view.scroll_line > 0 {
                    let buffer = pane.buffer();
                    if let Some(iter) =
                        buffer.iter_at_line(i32::try_from(view.scroll_line).unwrap_or(i32::MAX))
                    {
                        let mark = buffer.create_mark(None, &iter, true);
                        pane.view().scroll_to_mark(&mark, 0.0, true, 0.0, 0.0);
                        buffer.delete_mark(&mark);
                    }
                }
                if view.scroll_offset != 0 {
                    restore_scroll_adjustment(
                        pane.scrolled_window().vadjustment(),
                        view.scroll_offset,
                    );
                }
                return;
            }
        }
        self.set_cursor_byte(cursor);
        if anchor != cursor {
            let buffer = self.engine.buffer();
            // Both offsets are character boundaries of `text` here.
            if let (Some(cursor_chars), Some(anchor_chars)) =
                (byte_to_char(&text, cursor), byte_to_char(&text, anchor))
            {
                let iter_cursor = buffer
                    .iter_at_offset(i32::try_from(cursor_chars).unwrap_or(buffer.char_count()));
                let iter_anchor = buffer
                    .iter_at_offset(i32::try_from(anchor_chars).unwrap_or(buffer.char_count()));
                // GTK: the first iter is the insert mark (the caret), the
                // second the selection bound, so the direction is kept.
                buffer.select_range(&iter_cursor, &iter_anchor);
            }
        }
        if view.scroll_line > 0 {
            let buffer = self.engine.buffer();
            if let Some(iter) =
                buffer.iter_at_line(i32::try_from(view.scroll_line).unwrap_or(i32::MAX))
            {
                let mark = buffer.create_mark(None, &iter, true);
                self.engine
                    .view()
                    .scroll_to_mark(&mark, 0.0, true, 0.0, 0.0);
                buffer.delete_mark(&mark);
            }
        }
        if view.scroll_offset != 0 {
            restore_scroll_adjustment(self.primary_scrolled.vadjustment(), view.scroll_offset);
        }
    }

    pub fn view_state(&self, secondary: bool) -> ViewState {
        if secondary {
            if let Some(split) = self.split.borrow().as_ref() {
                if let Some(pane) = split.workspace.secondary() {
                    let caret = pane.caret().unwrap_or(0);
                    let anchor = pane.selection().map(|range| {
                        if caret == range.start {
                            range.end
                        } else {
                            range.start
                        }
                    });
                    let adj = pane.scrolled_window().vadjustment();
                    let (iter, _) = pane.view().line_at_y(0);
                    return ViewState {
                        cursor: caret,
                        anchor,
                        scroll_line: iter.line().max(0) as u64,
                        scroll_offset: adj.value() as i32,
                    };
                }
            }
            return ViewState::default();
        }
        if let Some(split) = self.split.borrow().as_ref() {
            if let Some(pane) = split.workspace.primary() {
                let caret = pane.caret().unwrap_or(0);
                let anchor = pane.selection().map(|range| {
                    if caret == range.start {
                        range.end
                    } else {
                        range.start
                    }
                });
                let adj = pane.scrolled_window().vadjustment();
                let (iter, _) = pane.view().line_at_y(0);
                return ViewState {
                    cursor: caret,
                    anchor,
                    scroll_line: iter.line().max(0) as u64,
                    scroll_offset: adj.value() as i32,
                };
            }
        }
        let text = self.engine.text();
        let buffer = self.engine.buffer();
        let insert = buffer.iter_at_mark(&buffer.get_insert());
        let bound = buffer.iter_at_mark(&buffer.selection_bound());
        let cursor = char_to_byte(&text, insert.offset() as usize).unwrap_or(0);
        let anchor = char_to_byte(&text, bound.offset() as usize).unwrap_or(cursor);
        let adj = self.primary_scrolled.vadjustment();
        let (iter, _) = self.engine.view().line_at_y(0);
        ViewState {
            cursor,
            anchor: (anchor != cursor).then_some(anchor),
            scroll_line: iter.line().max(0) as u64,
            scroll_offset: adj.value() as i32,
        }
    }

    pub fn split_orientation(&self) -> Option<EditorSplit> {
        self.split.borrow().as_ref().map(|split| split.orientation)
    }

    pub fn split_workspace(&self) -> Option<SplitWorkspace> {
        self.split
            .borrow()
            .as_ref()
            .map(|split| split.workspace.clone())
    }

    pub fn primary_pane(&self) -> Option<EditorPane> {
        self.split
            .borrow()
            .as_ref()
            .and_then(|split| split.workspace.primary())
    }

    pub fn secondary_pane(&self) -> Option<EditorPane> {
        self.split
            .borrow()
            .as_ref()
            .and_then(|split| split.workspace.secondary())
    }

    pub fn is_split(&self) -> bool {
        self.split.borrow().is_some()
    }

    /// This tab's divider position in permille (50..=950), or `None` when the
    /// tab is not split. Measured from the live paned when it is allocated;
    /// otherwise the last measured or restored value of this tab.
    pub fn split_ratio_permille(&self) -> Option<u16> {
        let split = self.split.borrow();
        let split = split.as_ref()?;
        if !split.pending.get() {
            if let Some(measured) = measured_ratio(split.workspace.paned()) {
                split.ratio.set(measured);
            }
        }
        Some(split.ratio.get())
    }

    /// Set this tab's divider position in permille. Applied immediately when
    /// the paned is allocated, otherwise on its first allocated frame (for
    /// example when a restored background tab is first shown).
    pub fn set_split_ratio_permille(&self, ratio_permille: u16) -> bool {
        let split = self.split.borrow();
        let Some(split) = split.as_ref() else {
            return false;
        };
        let ratio_permille = clamp_ratio(ratio_permille);
        split.ratio.set(ratio_permille);
        split.pending.set(true);
        let apply = {
            let pending = split.pending.clone();
            move |paned: &gtk::Paned| -> bool {
                if !pending.get() {
                    // A newer request or an explicit change superseded this one.
                    return true;
                }
                let extent = paned_extent(paned);
                if extent <= 0 {
                    return false;
                }
                paned.set_position(((i64::from(extent) * i64::from(ratio_permille)) / 1000) as i32);
                pending.set(false);
                true
            }
        };
        let paned = split.workspace.paned().clone();
        if !apply(&paned) {
            let ratio = split.ratio.clone();
            paned.add_tick_callback(move |paned, _clock| {
                if ratio.get() != ratio_permille {
                    // Superseded by a later request with its own callback.
                    return glib::ControlFlow::Break;
                }
                if apply(paned) {
                    glib::ControlFlow::Break
                } else {
                    glib::ControlFlow::Continue
                }
            });
        }
        true
    }

    /// Split this document into two independent views sharing its buffer,
    /// watcher, encoding state, journal draft and undo history.
    pub fn split(&self, orientation: EditorSplit) -> Result<(), String> {
        if self.large_view.borrow().is_some() {
            return Err("The read-only large-file viewer cannot be split".to_owned());
        }
        if self.split.borrow().is_some() {
            return Err("The view is already split".to_owned());
        }
        let document = SharedDocument::from_source_engine(&self.engine);
        let workspace = SplitWorkspace::new(document);
        let result = match orientation {
            EditorSplit::Horizontal => workspace.split_horizontal(),
            EditorSplit::Vertical => workspace.split_vertical(),
        };
        if let Err(error) = result {
            return Err(error.to_string());
        }
        self.page.remove(&self.primary_scrolled);
        self.page.append(workspace.widget());
        let editable = !self.is_read_only();
        let source = self.engine.view();
        for pane in workspace.panes() {
            let view = pane.view();
            view.set_editable(editable);
            view.set_show_line_numbers(source.shows_line_numbers());
            view.set_wrap_mode(source.wrap_mode());
            view.set_tab_width(source.tab_width());
            view.set_insert_spaces_instead_of_tabs(source.is_insert_spaces_instead_of_tabs());
            view.set_auto_indent(source.is_auto_indent());
            view.set_smart_home_end(source.smart_home_end());
            view.set_highlight_current_line(source.is_highlight_current_line());
            rustpad_editor::markers::set_whitespace_visible(
                view,
                rustpad_editor::markers::whitespace_visible(source),
            );
            if source.has_css_class("rustpad-editor-font") {
                view.add_css_class("rustpad-editor-font");
            }
        }
        let secondary_view = workspace.secondary().map(|pane| pane.view().clone());
        let ratio = Rc::new(Cell::new(DEFAULT_SPLIT_RATIO_PERMILLE));
        let pending = Rc::new(Cell::new(false));
        {
            // Track the user's divider moves while the paned is allocated so
            // the tab keeps its own ratio once it is no longer on screen.
            let ratio = ratio.clone();
            let pending = pending.clone();
            workspace.paned().connect_position_notify(move |paned| {
                if pending.get() {
                    return;
                }
                if let Some(measured) = measured_ratio(paned) {
                    ratio.set(measured);
                }
            });
        }
        *self.split.borrow_mut() = Some(SplitView {
            workspace,
            orientation,
            ratio,
            pending,
        });
        // The split widget is attached to the page now, so the new pane can
        // actually receive keyboard focus (and retry after mapping).
        if let Some(view) = secondary_view {
            let _ = view.grab_focus();
            glib::idle_add_local_once(move || {
                let _ = view.grab_focus();
            });
        }
        Ok(())
    }

    fn detach_split(&self) -> bool {
        let taken = self.split.borrow_mut().take();
        let Some(split) = taken else {
            return false;
        };
        self.page.remove(split.workspace.widget());
        true
    }

    pub fn unsplit(&self) -> bool {
        if !self.detach_split() {
            return false;
        }
        self.page.append(&self.primary_scrolled);
        let view = self.engine.view().clone();
        let _ = view.grab_focus();
        glib::idle_add_local_once(move || {
            let _ = view.grab_focus();
        });
        true
    }

    pub fn close_focused_pane(&self) -> bool {
        let Some(workspace) = self.split_workspace() else {
            return false;
        };
        let closed = workspace.close_focused();
        if closed {
            self.unsplit();
        }
        closed
    }

    pub fn focus_secondary(&self) -> bool {
        if let Some(pane) = self.secondary_pane() {
            pane.focus();
            true
        } else {
            false
        }
    }

    pub fn focus_primary_pane(&self) -> bool {
        if let Some(pane) = self.primary_pane() {
            pane.focus();
            true
        } else {
            self.engine.focus();
            true
        }
    }

    /// Give keyboard focus to the visible editor surface. For a split tab the
    /// workspace's focused pane is used; the original `SourceEngine::view` is
    /// detached from the widget tree while split.
    pub fn focus_editor(&self) {
        if let Some(view) = self.large_view() {
            view.focus();
            return;
        }
        if let Some(workspace) = self.split_workspace() {
            if let Some(pane) = workspace.focused() {
                pane.focus();
                return;
            }
        }
        self.engine.focus();
    }

    /// Whether any visible editor view of this tab currently has focus.
    pub fn has_editor_focus(&self) -> bool {
        if let Some(view) = self.large_view() {
            return view.viewer().text_view().is_focus();
        }
        if let Some(workspace) = self.split_workspace() {
            workspace.panes().iter().any(|pane| pane.is_focused())
        } else {
            self.engine.view().is_focus()
        }
    }

    pub fn start_follow(&self) -> Result<(), String> {
        if self.large_view.borrow().is_some() {
            return Err(
                "The large-file viewer is already a bounded read-only view; follow is unavailable"
                    .to_owned(),
            );
        }
        let Some(path) = self.path() else {
            return Err("Save the document before following a log".to_owned());
        };
        // Following replaces the buffer with the log tail in an irreversible
        // action and resets the modified flag, which would drop unsaved edits,
        // their undo history and their journal draft. Refuse instead.
        if self.follow.borrow().is_none() && self.is_dirty() {
            return Err(format!(
                "{} has unsaved changes; save or discard them before following it as a log",
                self.title()
            ));
        }
        // The follow guard is separate from the user's explicit mode and the
        // filesystem restriction, so restarting or stopping a follow never
        // changes either of them.
        let existing = self.follow.borrow_mut().take();
        if let Some(existing) = existing {
            existing.mode.stop();
        }
        let mode = match FollowMode::start(&path, self.engine.view(), &self.primary_scrolled) {
            Ok(mode) => mode,
            Err(error) => {
                self.apply_edit_permissions();
                return Err(error.to_string());
            }
        };
        *self.follow.borrow_mut() = Some(FollowState { mode });
        self.apply_edit_permissions();
        Ok(())
    }

    pub fn stop_follow(&self) -> bool {
        let Some(state) = self.follow.borrow_mut().take() else {
            return false;
        };
        let stopped = state.mode.stop();
        // The displayed log snapshot is kept after stopping, not silently
        // discarded or reloaded by the file watcher. An unmodified full-file
        // view stays bound to its file. A view that differs from the full
        // text last loaded or saved (a bounded tail, or content from a
        // rotated or appended log) is not that file: an ordinary Save would
        // replace the whole log with the retained tail while the unchanged
        // disk baseline still matched. Detach it first, then mark it dirty,
        // so it becomes an untitled draft that can only be written with a
        // deliberate Save As and is never recovered against the old path.
        let differs = self.file.borrow().is_dirty(&self.engine.text());
        if differs {
            self.detach_stopped_snapshot();
            self.engine.buffer().set_modified(true);
        } else {
            // The untouched full file stays bound to its path, so its
            // filesystem restriction may have changed while following.
            self.refresh_filesystem_read_only();
        }
        self.apply_edit_permissions();
        self.refresh();
        stopped
    }

    /// Turn a stopped log snapshot into an untitled buffer: forget the
    /// original path, saved text, watcher, raw byte baseline and journal base
    /// fingerprint. The file format, document encoding, language and undo
    /// history are kept. The snapshot is a new, editable document that must
    /// be written with Save As, so neither the old file's filesystem
    /// restriction nor an explicit read-only mode of the followed file
    /// carries over to it.
    fn detach_stopped_snapshot(&self) {
        let format = self.file.borrow().format();
        self.file.borrow_mut().adopt_saved(None, "", format);
        *self.watcher.borrow_mut() = None;
        *self.raw_baseline.borrow_mut() = None;
        *self.base.borrow_mut() = None;
        let mut permissions = self.permissions.get();
        permissions.clear();
        self.permissions.set(permissions);
    }

    pub fn follow_mode(&self) -> Option<FollowMode> {
        self.follow
            .borrow()
            .as_ref()
            .map(|state| state.mode.clone())
    }

    pub fn pause_follow(&self) -> bool {
        if let Some(mode) = self.follow_mode() {
            mode.pause();
            true
        } else {
            false
        }
    }

    pub fn resume_follow(&self) -> bool {
        if let Some(mode) = self.follow_mode() {
            mode.resume();
            true
        } else {
            false
        }
    }

    pub fn is_following(&self) -> bool {
        self.follow_mode().is_some_and(|mode| mode.is_following())
    }

    /// Save to the current path, or to `path` when given (Save As). On
    /// failure the text and dirty state are untouched. This lower-level path
    /// is kept for direct storage tests; the shell uses the codec-aware save
    /// with pre-write rechecks.
    pub fn save(&self, store: &dyn FileStore, path: Option<&Path>) -> Result<(), StorageError> {
        let text = self.engine.text();
        {
            let mut file = self.file.borrow_mut();
            match path {
                Some(path) => file.save_as(store, path, &text)?,
                None => file.save(store, &text)?,
            }
        }
        self.engine.buffer().set_modified(false);
        let saved_path = self.path();
        self.sync_document_metadata_from_path(saved_path.as_deref());
        self.refresh();
        Ok(())
    }

    pub fn encode_for_save(&self) -> Result<Vec<u8>, String> {
        let text = self.engine.text();
        self.encode_text_for_save(&text)
    }

    /// Encode and validate `text` with the codec this tab would save with.
    /// Nothing is written and the document is unchanged on error.
    pub fn encode_text_for_save(&self, text: &str) -> Result<Vec<u8>, String> {
        self.encoding
            .borrow()
            .encode_for_save(text)
            .map_err(|error| error.to_string())
    }

    pub fn legacy_format_for_encoding(&self, encoding: Encoding, text: &str) -> Option<FileFormat> {
        legacy_encoding_from_codec(encoding).map(|legacy| FileFormat {
            encoding: legacy,
            line_ending: LineEnding::detect(text),
        })
    }

    /// Encode a decoded disk version with the codec this tab uses for that
    /// disk format (keeping an explicit custom codec when the legacy format
    /// falls back to UTF-8).
    pub(crate) fn disk_version_bytes(&self, text: &str, format: FileFormat) -> Vec<u8> {
        let encoding = self.codec_for_legacy_format(format);
        Self::bytes_for_codec_text(text, encoding)
    }

    /// Commit metadata only after the native disk still matches the completed
    /// write. Keep local text dirty if another process replaced those bytes
    /// before confirmation so the caller can keep its recovery record.
    ///
    /// When the saved text was normalized on the way to disk (for example
    /// trailing horizontal whitespace was trimmed), apply that difference to
    /// the live buffer as exactly one undoable edit only after the write was
    /// confirmed. Failed or conflicting saves never reach this point, so their
    /// buffer text and undo history stay intact.
    pub fn commit_saved(
        &self,
        path: &Path,
        text: &str,
        encoding: Encoding,
        legacy_format: FileFormat,
        bytes: &[u8],
        confirm_on_disk: bool,
    ) -> bool {
        let watcher = self.watcher_for_loaded_bytes(path, bytes);
        let version = watcher.rebase_to_matching_bytes(bytes);
        if confirm_on_disk && version.is_none() {
            return false;
        }
        let current = self.engine.text();
        if current != text {
            let buffer = self.engine.buffer();
            let caret = buffer.iter_at_mark(&buffer.get_insert());
            let anchor = buffer.iter_at_mark(&buffer.selection_bound());
            let caret = (caret.line(), caret.line_offset());
            let anchor = (anchor.line(), anchor.line_offset());
            let expected = self.engine.version();
            let edit = crate::encoding::minimal_edit(&current, text);
            if self.engine.replace(expected, &edit).is_err() {
                return false;
            }
            let restore = |(line, column): (i32, i32)| {
                let Some(start) = buffer.iter_at_line(line) else {
                    return buffer.end_iter();
                };
                let mut end = start;
                if !end.ends_line() {
                    end.forward_to_line_end();
                }
                buffer.iter_at_offset((start.offset() + column).min(end.offset()))
            };
            buffer.select_range(&restore(caret), &restore(anchor));
        }
        self.file
            .borrow_mut()
            .adopt_saved(Some(path), text, legacy_format);
        {
            let mut state = self.encoding.borrow_mut();
            *state = DocumentEncoding::new(encoding);
            state.mark_saved();
        }
        self.engine.buffer().set_modified(false);
        *self.watcher.borrow_mut() = Some(watcher);
        *self.raw_baseline.borrow_mut() = Some(SharedBytes::new(bytes.to_vec()));
        *self.base.borrow_mut() = version.as_ref().and_then(recovery_fingerprint);
        // Recovery content is settled once it was written to a file.
        self.recovered.set(false);
        // Save As may target another file, and permissions may have changed.
        self.refresh_filesystem_read_only();
        self.refresh();
        true
    }

    /// Commit a successful reopen from disk (decoded with a chosen encoding).
    pub fn commit_reopened(&self, encoding: Encoding, text: &str, bytes: &[u8]) {
        let legacy = legacy_encoding_from_codec(encoding)
            .map(|legacy| FileFormat {
                encoding: legacy,
                line_ending: LineEnding::detect(text),
            })
            .unwrap_or(FileFormat {
                encoding: LegacyEncoding::Utf8,
                line_ending: LineEnding::detect(text),
            });
        let path = self.path();
        self.file
            .borrow_mut()
            .adopt_saved(path.as_deref(), text, legacy);
        *self.encoding.borrow_mut() = DocumentEncoding::new(encoding);
        self.encoding_explicit.set(true);
        self.engine.buffer().set_modified(false);
        self.recovered.set(false);
        if let Some(path) = path.as_deref() {
            // Rebase on the exact bytes the buffer was decoded from, not a
            // fresh read that could absorb a concurrent external write.
            self.adopt_loaded_bytes(path, bytes);
        }
        self.refresh_filesystem_read_only();
        self.refresh();
    }

    /// Adopt a disk version that was already loaded into the engine by the
    /// conflict manager (automatic clean reload, followed rename, or explicit
    /// Reload from Disk). No file is written.
    pub fn adopt_disk_version(&self, path: &Path, text: &str, format: FileFormat) {
        let encoding = self.codec_for_legacy_format(format);
        let current_encoding = self.document_encoding().decoded_as();
        let explicit = self.encoding_explicit.get()
            && (encoding == current_encoding || !is_auto_detected_encoding(encoding));
        self.adopt_disk_version_with_origin(path, text, format, encoding, explicit);
    }

    /// Adopt a disk version decoded with `encoding` (which may be an explicit
    /// single-byte or BOM-less UTF-16 codec). The tab keeps that encoding for
    /// the next reload and save.
    pub fn adopt_disk_version_with_encoding(
        &self,
        path: &Path,
        text: &str,
        format: FileFormat,
        encoding: Encoding,
    ) {
        let explicit = self.encoding_explicit.get() || !is_auto_detected_encoding(encoding);
        self.adopt_disk_version_with_origin(path, text, format, encoding, explicit);
    }

    fn adopt_disk_version_with_origin(
        &self,
        path: &Path,
        text: &str,
        format: FileFormat,
        encoding: Encoding,
        explicit: bool,
    ) {
        self.file.borrow_mut().adopt_saved(Some(path), text, format);
        self.set_document_encoding_with_origin(DocumentEncoding::new(encoding), explicit);
        self.engine.buffer().set_modified(false);
        // The baseline must describe the version that was loaded into the
        // buffer, not whatever a later read finds on disk.
        let bytes = Self::bytes_for_codec_text(text, encoding);
        self.adopt_loaded_bytes(path, &bytes);
        self.recovered.set(false);
        // A reload or followed rename re-checks the file's permissions.
        self.refresh_filesystem_read_only();
        self.refresh();
    }

    /// Follow an acknowledged disk rename without replacing the editor buffer
    /// or marking its unsaved text as saved.
    pub(crate) fn rebind_renamed_draft(&self, path: &Path, acknowledged: Vec<u8>) {
        self.rebind_renamed_draft_with(path, Some(acknowledged));
    }

    /// Follow an acknowledged rename whose new path has no readable bytes:
    /// clear the raw baseline so the next deliberate save treats the target
    /// as a fresh file instead of retaining the old path's stale baseline.
    pub(crate) fn rebind_renamed_draft_missing(&self, path: &Path) {
        self.rebind_renamed_draft_with(path, None);
    }

    fn rebind_renamed_draft_with(&self, path: &Path, acknowledged: Option<Vec<u8>>) {
        let previous_base = self.base_fingerprint();
        {
            let mut file = self.file.borrow_mut();
            let saved = file.saved_text().to_owned();
            let format = file.format();
            file.adopt_saved(Some(path), &saved, format);
        }
        match acknowledged {
            Some(acknowledged) => {
                if !self.adopt_loaded_bytes(path, &acknowledged) {
                    *self.base.borrow_mut() = previous_base;
                }
            }
            None => {
                *self.watcher.borrow_mut() = Some(FileWatcher::with_missing_version(path));
                *self.raw_baseline.borrow_mut() = None;
                *self.base.borrow_mut() = None;
            }
        }
        self.set_filesystem_read_only(is_read_only(path));
        self.refresh();
    }

    /// Acknowledge that `path` is missing on disk after an explicit Keep Local
    /// on a deleted file. Existing files are never re-read here.
    pub fn acknowledge_missing_disk(&self, path: &Path) -> bool {
        match std::fs::metadata(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if self.path().as_deref() == Some(path) {
                    *self.raw_baseline.borrow_mut() = None;
                    *self.base.borrow_mut() = None;
                    if let Some(watcher) = self.watcher.borrow().as_ref() {
                        if watcher.path().as_path() == path {
                            watcher.rebase_to_missing();
                        }
                    }
                }
                true
            }
            _ => false,
        }
    }

    /// Re-read the current file as the new baseline. Prefer
    /// [`Tab::acknowledge_disk_version`] or [`Tab::adopt_loaded_bytes`] when
    /// the acknowledged content is known, so a write after it is not absorbed.
    pub fn refresh_watcher(&self) {
        if let Some(watcher) = self.watcher.borrow().as_ref() {
            watcher.refresh();
        }
        if let Some(path) = self.path() {
            *self.raw_baseline.borrow_mut() = read_exact(&path).ok().map(SharedBytes::new);
            *self.base.borrow_mut() = BaseFingerprint::of(&path).ok();
        }
    }

    /// Make the acknowledged disk version (`text` in `format`, as captured by
    /// the conflict manager) the baseline for the next save and watch poll.
    pub fn acknowledge_disk_version(&self, path: &Path, text: &str, format: FileFormat) {
        let current = self.document_encoding();
        let encoding = self.codec_for_legacy_format(format);
        if encoding != current.decoded_as() {
            let next = if current.format_dirty() {
                DocumentEncoding::converting(encoding, current.save_encoding())
            } else {
                DocumentEncoding::new(encoding)
            };
            let explicit = self.encoding_explicit.get()
                && (encoding == current.decoded_as() || !is_auto_detected_encoding(encoding));
            self.set_document_encoding_with_origin(next, explicit);
        }
        let bytes = Self::bytes_for_codec_text(text, encoding);
        self.adopt_loaded_bytes(path, &bytes);
    }

    /// Make a disk version decoded with an explicit codec encoding the exact
    /// save/watch baseline without re-reading the file.
    pub fn acknowledge_disk_version_with_encoding(
        &self,
        path: &Path,
        text: &str,
        _format: FileFormat,
        encoding: Encoding,
    ) {
        let bytes = Self::bytes_for_codec_text(text, encoding);
        self.adopt_loaded_bytes(path, &bytes);
    }

    /// Acknowledge the exact bytes currently on disk after Keep Local when no
    /// decoded disk version was available (for example an encoding error), or
    /// clear the baseline when the file is gone. Existing readable files are
    /// rebased to their exact bytes so a later deliberate save is not blocked.
    pub fn acknowledge_current_disk(&self, path: &Path) -> bool {
        if self.path().as_deref() != Some(path) {
            return false;
        }
        match read_exact(path) {
            Ok(bytes) => {
                self.adopt_loaded_bytes(path, &bytes);
                true
            }
            Err(StorageError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                self.acknowledge_missing_disk(path)
            }
            Err(_) => false,
        }
    }

    pub fn apply_manual_bookmarks(&self, lines: &[u64]) {
        if lines.is_empty() {
            return;
        }
        if let Some(marks) = crate::wiring::editing::live_bookmarks_for(&self.engine) {
            let existing = marks.controller().bookmarks().all();
            for line in lines {
                let line = *line as usize;
                if !existing.contains(&line) {
                    marks.toggle(line);
                }
            }
        }
    }

    pub fn manual_bookmark_lines(&self) -> Vec<u64> {
        crate::wiring::editing::live_bookmarks_for(&self.engine)
            .map(|marks| {
                marks
                    .controller()
                    .bookmarks()
                    .all()
                    .into_iter()
                    .map(|line| line as u64)
                    .collect()
            })
            .unwrap_or_default()
    }

    fn refresh(&self) {
        let title = self.display_title();
        self.label.set_text(&title);
        self.label
            .set_tooltip_text(self.path().map(|p| p.display().to_string()).as_deref());
    }
}

impl Drop for Tab {
    fn drop(&mut self) {
        self.memory.close(self.id());
    }
}

type Listener = Rc<dyn Fn()>;
type CloseListener = Rc<dyn Fn(&Tab)>;
type CloseRequest = Rc<dyn Fn(DocumentId)>;

pub struct TabHost {
    notebook: gtk::Notebook,
    tabs: RefCell<Vec<Rc<Tab>>>,
    untitled: Cell<u32>,
    untitled_language: RefCell<LanguageChoice>,
    next_key: Cell<u64>,
    listener: RefCell<Option<Listener>>,
    close_listener: RefCell<Option<CloseListener>>,
    close_request: RefCell<Option<CloseRequest>>,
    /// Shared T086 port for every tab in this window.
    memory: Rc<EditorMemory>,
}

impl TabHost {
    /// Requires an initialised GTK main thread.
    pub fn new() -> Rc<Self> {
        let notebook = gtk::Notebook::builder()
            .scrollable(true)
            .show_border(false)
            .hexpand(true)
            .vexpand(true)
            .build();
        let memory = Rc::new(EditorMemory::new());
        let host = Rc::new(Self {
            notebook,
            tabs: RefCell::default(),
            untitled: Cell::new(0),
            untitled_language: RefCell::default(),
            next_key: Cell::new(0),
            listener: RefCell::default(),
            close_listener: RefCell::default(),
            close_request: RefCell::default(),
            memory,
        });
        // Idle release: derived snapshots are only useful while a consumer is
        // active. Keep the timer weak so it never extends a window's lifetime.
        let weak_memory = Rc::downgrade(&host);
        glib::timeout_add_seconds_local(MEMORY_IDLE_TRIM_SECONDS, move || {
            if let Some(host) = weak_memory.upgrade() {
                host.memory.trim_if_idle(Instant::now());
                glib::ControlFlow::Continue
            } else {
                glib::ControlFlow::Break
            }
        });
        let weak = Rc::downgrade(&host);
        host.notebook.connect_page_reordered(move |_, page, index| {
            if let Some(host) = weak.upgrade() {
                let mut tabs = host.tabs.borrow_mut();
                if let Some(old) = tabs
                    .iter()
                    .position(|tab| tab.page.upcast_ref::<gtk::Widget>() == page)
                {
                    let moved = tabs.remove(old);
                    tabs.insert(index as usize, moved);
                }
            }
        });
        // Only the current tab owns the PRIMARY selection, so inactive tabs
        // keep their selections (see `Tab::release_primary`).
        let weak = Rc::downgrade(&host);
        host.notebook.connect_switch_page(move |notebook, page, _| {
            let Some(host) = weak.upgrade() else {
                return;
            };
            let incoming = host.tab_for_page(page);
            let outgoing = notebook
                .nth_page(notebook.current_page())
                .and_then(|old| host.tab_for_page(&old));
            if let Some(old) = outgoing {
                if incoming.as_ref().map(|t| t.id()) != Some(old.id()) {
                    old.release_primary();
                }
            }
            if let Some(new) = incoming {
                new.reclaim_primary();
            }
        });
        host
    }

    fn is_current(&self, tab: &Tab) -> bool {
        self.notebook.current_page().is_some()
            && self.notebook.page_num(&tab.page) == self.notebook.current_page()
    }

    pub fn notebook(&self) -> &gtk::Notebook {
        &self.notebook
    }

    /// Called whenever a tab title or dirty marker changes.
    pub fn set_listener(&self, listener: Listener) {
        *self.listener.borrow_mut() = Some(listener);
    }

    /// Called just before a tab is removed from the host.
    pub fn set_close_listener(&self, listener: CloseListener) {
        *self.close_listener.borrow_mut() = Some(listener);
    }

    pub(crate) fn set_close_request(&self, request: CloseRequest) {
        *self.close_request.borrow_mut() = Some(request);
    }

    fn notify(&self) {
        let listener = self.listener.borrow().clone();
        if let Some(listener) = listener {
            listener();
        }
    }

    /// Release all cached derived text snapshots immediately (explicit/idle
    /// trim). Open identities, editor buffers, GTK undo history and recovery
    /// drafts are untouched. Returns bytes released from cache ownership.
    pub fn trim_memory_cache(&self) -> usize {
        self.memory.trim_idle()
    }

    /// Trim cached snapshots to a lower ceiling without changing configured
    /// budgets. Returns bytes released.
    pub fn trim_memory_cache_to(&self, max_bytes: usize) -> usize {
        self.memory.trim_snapshots_to(max_bytes)
    }

    /// Current and cumulative T086 cache statistics for diagnostics/tests.
    pub fn memory_cache_stats(&self) -> MemoryStats {
        self.memory.stats()
    }

    pub fn len(&self) -> usize {
        self.tabs.borrow().len()
    }

    pub fn is_empty(&self) -> bool {
        self.tabs.borrow().is_empty()
    }

    pub fn tabs(&self) -> Vec<Rc<Tab>> {
        self.tabs.borrow().clone()
    }

    pub fn tab(&self, id: DocumentId) -> Option<Rc<Tab>> {
        self.tabs.borrow().iter().find(|t| t.id() == id).cloned()
    }

    /// Iterate over all tabs.
    pub fn iter(&self) -> Vec<Rc<Tab>> {
        self.tabs.borrow().iter().cloned().collect()
    }

    pub fn tab_for_page(&self, page: &gtk::Widget) -> Option<Rc<Tab>> {
        self.tabs
            .borrow()
            .iter()
            .find(|t| t.page.upcast_ref::<gtk::Widget>() == page)
            .cloned()
    }

    pub fn current(&self) -> Option<Rc<Tab>> {
        let page = self.notebook.nth_page(self.notebook.current_page())?;
        self.tab_for_page(&page)
    }

    pub fn fresh_key(&self) -> TabKey {
        let next = self.next_key.get().saturating_add(1);
        self.next_key.set(next);
        TabKey(next)
    }

    pub fn reserve_key(&self, key: TabKey) {
        if key.0 > self.next_key.get() {
            self.next_key.set(key.0);
        }
    }

    pub(crate) fn set_untitled_language(&self, language: &str) {
        let choice = match language {
            "plain" => LanguageChoice::Plain,
            id => LanguageChoice::from_override(Language::from_source_id(id).map(Some)),
        };
        *self.untitled_language.borrow_mut() = choice;
    }

    pub(crate) fn apply_untitled_language(&self, tab: &Tab) {
        tab.apply_language_choice(&self.untitled_language.borrow(), None);
    }

    /// Add a blank, editable, untitled document and make it current.
    pub fn add_untitled(self: &Rc<Self>) -> Rc<Tab> {
        let n = self.untitled.get() + 1;
        self.untitled.set(n);
        let language = self.untitled_language.borrow().clone();
        self.add_untitled_tab(format!("Untitled {n}"), &language)
    }

    /// Append an untitled tab with an explicit name (used by session restore).
    pub fn add_untitled_with_name(self: &Rc<Self>, untitled_name: String) -> Rc<Tab> {
        self.add_untitled_tab(untitled_name, &LanguageChoice::Auto)
    }

    fn add_untitled_tab(
        self: &Rc<Self>,
        untitled_name: String,
        language: &LanguageChoice,
    ) -> Rc<Tab> {
        if let Some(number) = untitled_name
            .strip_prefix("Untitled ")
            .and_then(|name| name.parse::<u32>().ok())
        {
            self.untitled.set(self.untitled.get().max(number));
        }
        let engine = SourceEngine::new();
        self.memory.open(engine.version().document);
        engine.view().set_editable(true);
        let primary_scrolled = gtk::ScrolledWindow::builder()
            .child(engine.view())
            .hexpand(true)
            .vexpand(true)
            .build();
        let page = gtk::Box::new(gtk::Orientation::Vertical, 0);
        page.set_hexpand(true);
        page.set_vexpand(true);
        page.append(&primary_scrolled);
        let label = gtk::Label::new(Some(&untitled_name));
        let key = self.fresh_key();
        let tab = Rc::new(Tab {
            engine,
            page,
            primary_scrolled,
            label,
            untitled_name,
            file: RefCell::new(FileState::untitled()),
            key: Cell::new(key),
            encoding: RefCell::new(DocumentEncoding::new(Encoding::Utf8)),
            encoding_explicit: Cell::new(false),
            permissions: Cell::new(EditPermissions::editable()),
            recovered: Cell::new(false),
            language_override: RefCell::new(None),
            watcher: RefCell::default(),
            raw_baseline: RefCell::default(),
            memory: self.memory.clone(),
            draft_id: Cell::new(None),
            base: RefCell::default(),
            split: RefCell::default(),
            follow: RefCell::default(),
            primary_released: Cell::new(false),
            selection: RefCell::default(),
            search_marks: RefCell::default(),
            render_budget: RefCell::default(),
            large_file_mode: Cell::new(false),
            large_view: RefCell::default(),
        });
        tab.apply_language_choice(language, None);
        // GtkTextView attaches PRIMARY in its realize handler; detach again
        // right after when the tab is not current.
        let weak_tab = Rc::downgrade(&tab);
        let weak_host: Weak<Self> = Rc::downgrade(self);
        tab.engine.view().connect_local("realize", true, move |_| {
            if let (Some(tab), Some(host)) = (weak_tab.upgrade(), weak_host.upgrade()) {
                if !host.is_current(&tab) {
                    tab.release_primary();
                }
            }
            None
        });
        // GtkTextView removes its PRIMARY attachment in its (run-last)
        // unrealize handler; restore it first so the counts stay balanced.
        let weak_tab = Rc::downgrade(&tab);
        tab.engine.view().connect_unrealize(move |_| {
            if let Some(tab) = weak_tab.upgrade() {
                tab.reclaim_primary();
            }
        });
        let weak_tab = Rc::downgrade(&tab);
        let weak_host: Weak<Self> = Rc::downgrade(self);
        tab.engine.buffer().connect_modified_changed(move |_| {
            if let Some(tab) = weak_tab.upgrade() {
                tab.refresh();
            }
            if let Some(host) = weak_host.upgrade() {
                host.notify();
            }
        });
        // Any content change (edit, undo/redo, load, reload, format/replace)
        // advances the revision and releases the old derived snapshot at once.
        let weak_tab = Rc::downgrade(&tab);
        tab.engine.buffer().connect_changed(move |_| {
            if let Some(tab) = weak_tab.upgrade() {
                let _ = tab.release_cached_text();
            }
        });
        self.tabs.borrow_mut().push(tab.clone());
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let close = gtk::Button::from_icon_name("window-close-symbolic");
        close.set_has_frame(false);
        close.set_focus_on_click(false);
        close.set_tooltip_text(Some("Close tab"));
        close.update_property(&[gtk::accessible::Property::Label("Close tab")]);
        let weak_host = Rc::downgrade(self);
        let id = tab.id();
        close.connect_clicked(move |_| {
            if let Some(host) = weak_host.upgrade() {
                let request = host.close_request.borrow().clone();
                if let Some(request) = request {
                    request(id);
                }
            }
        });
        header.append(&tab.label);
        header.append(&close);
        let index = self.notebook.append_page(&tab.page, Some(&header));
        self.notebook.set_tab_reorderable(&tab.page, true);
        self.notebook.set_current_page(Some(index));
        tab.refresh();
        self.notify();
        tab
    }

    /// Notify after a file was loaded into or saved from a tab.
    pub fn changed(&self) {
        self.notify();
    }

    /// Remove a tab. The host always keeps one blank document open.
    pub fn close(self: &Rc<Self>, id: DocumentId) -> bool {
        let Some(tab) = self.tab(id) else {
            return false;
        };
        if let Some(listener) = self.close_listener.borrow().clone() {
            listener(&tab);
        }
        self.memory.close(id);
        if let Some(index) = self.notebook.page_num(&tab.page) {
            self.notebook.remove_page(Some(index));
        }
        self.tabs.borrow_mut().retain(|t| t.id() != id);
        // GtkSourceView 5.12 can retain a detached editor through its gutter.
        // Clear its text and undo data after GTK removes the PRIMARY selection,
        // then detach the original buffer from the view.
        tab.engine.load("");
        tab.engine.view().set_buffer(None::<&gtk::TextBuffer>);
        // Close listeners have finished. Release the file bytes even if a
        // deferred callback still holds the closed tab.
        tab.set_raw_baseline(None);
        if self.is_empty() {
            self.add_untitled();
        }
        self.notify();
        true
    }
}

#[cfg(test)]
mod memory_tests {
    use super::*;

    #[test]
    fn t086_idle_trim_waits_for_recent_snapshot_requests() {
        let memory = EditorMemory::new();
        let version = Version {
            document: DocumentId(7),
            revision: rustpad_contracts::Revision(3),
        };
        memory.open(version.document);
        memory.snapshot(version, || String::from("text")).unwrap();
        let now = memory.last_request.get().unwrap();
        let delay = Duration::from_secs(u64::from(MEMORY_IDLE_TRIM_SECONDS));

        memory.trim_if_idle(now + delay - Duration::from_millis(1));
        assert!(memory.cached_snapshot(version.document).is_some());
        memory.trim_if_idle(now + delay);
        assert!(memory.cached_snapshot(version.document).is_none());
        memory.trim_if_idle(now + 2 * delay);
        assert_eq!(memory.stats().idle_trims, 1);
    }

    #[test]
    fn t086_close_releases_raw_baseline_while_tab_rc_is_retained() {
        crate::ports::gtk_thread::run(|| {
            let host = TabHost::new();
            let tab = host.add_untitled();
            tab.set_raw_baseline(Some(b"closed tab bytes".to_vec()));
            let baseline = tab.raw_baseline().expect("raw baseline");
            assert!(tab.raw_baseline().unwrap().shares_allocation(&baseline));

            // The close listener still sees the baseline before removal.
            let seen = Rc::new(Cell::new(false));
            {
                let seen = seen.clone();
                let expected = baseline.clone();
                host.set_close_listener(Rc::new(move |closing: &Tab| {
                    seen.set(
                        closing
                            .raw_baseline()
                            .is_some_and(|bytes| bytes.shares_allocation(&expected)),
                    );
                }));
            }

            // Simulate deferred work that still holds the tab after close.
            let retained = tab.clone();
            drop(tab);
            assert!(host.close(retained.id()));
            assert!(seen.get(), "close listener saw the raw baseline");
            // Drop the listener's own handle before checking ownership.
            *host.close_listener.borrow_mut() = None;
            assert!(retained.raw_baseline().is_none());
            assert_eq!(baseline.strong_count(), 1, "closed tab released baseline");
            assert_eq!(host.len(), 1, "host keeps one blank document");
        });
    }
}
