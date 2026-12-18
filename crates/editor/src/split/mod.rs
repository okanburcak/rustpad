//! T056: two independent editor views (horizontal and vertical splits).
//!
//! A [`SharedDocument`] owns one GtkSourceBuffer (and therefore one text, one
//! undo history, one language and one identity).  Every [`EditorPane`] is a
//! separate GtkSourceView with its own [`gtk::ScrolledWindow`], so scrolling
//! adjustments are naturally independent, and its own pair of GTK marks for
//! the cursor/selection.  Because GtkTextBuffer has only one native
//! insert/selection pair, the document remembers the active pane per document
//! and swaps the saved selection marks into the buffer when focus moves.
//! Selecting or scrolling in one pane therefore never destroys the saved
//! location of the other pane.
//!
//! [`SplitWorkspace`] arranges one or two panes in a [`gtk::Paned`] (start
//! child = first/primary view, end child = secondary view), supporting both
//! horizontal (side-by-side) and vertical (top/bottom) splits.  The two panes
//! may show the same [`SharedDocument`] or two different ones.  Edits performed
//! through the workspace, and undo/redo, are routed to the focused pane.
//! Closing one pane leaves the other pane, its document, text, history and
//! selection intact.
//!
//! Selections cross this module as zero-based UTF-8 byte ranges, like the rest
//! of the editor crate.  All GTK objects must be created and used on the GTK
//! main thread.

use std::cell::{Cell, RefCell};
use std::fmt;
use std::ops::Range;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicU64, Ordering};

use rustpad_contracts::{
    byte_to_char, char_to_byte, CommandError, DocumentId, Edit, Language, Revision, Version,
};
use sourceview5::prelude::*;

use crate::EditorEngine;

// ---------------------------------------------------------------------------
// Orientation
// ---------------------------------------------------------------------------

/// Orientation of a split: `Horizontal` places the panes side by side, while
/// `Vertical` places one above the other (matching GtkPaned's orientation).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SplitOrientation {
    Horizontal,
    Vertical,
}

impl SplitOrientation {
    pub fn gtk_orientation(self) -> gtk::Orientation {
        match self {
            SplitOrientation::Horizontal => gtk::Orientation::Horizontal,
            SplitOrientation::Vertical => gtk::Orientation::Vertical,
        }
    }

    fn default_position(self) -> i32 {
        match self {
            SplitOrientation::Horizontal => 480,
            SplitOrientation::Vertical => 300,
        }
    }
}

/// Errors from split layout operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplitError {
    /// Only two views are supported: this workspace already has a split.
    AlreadySplit,
    /// The workspace is not split, so there is no secondary pane to close.
    NotSplit,
    /// The pane does not belong to this workspace.
    UnknownPane,
    /// The workspace always keeps at least one view open.
    LastPane,
}

impl fmt::Display for SplitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SplitError::AlreadySplit => f.write_str("the view is already split"),
            SplitError::NotSplit => f.write_str("the view is not split"),
            SplitError::UnknownPane => f.write_str("the pane belongs to another view"),
            SplitError::LastPane => f.write_str("the last view cannot be closed"),
        }
    }
}

impl std::error::Error for SplitError {}

// ---------------------------------------------------------------------------
// Shared document
// ---------------------------------------------------------------------------

/// One open document shared by one or more independent views.
///
/// Cloning a `SharedDocument` yields another handle to the same GtkSourceBuffer
/// and the same [`DocumentId`], so a watcher, journal record and undo history
/// can be keyed by the document ID and shared between panes.
#[derive(Clone)]
pub struct SharedDocument {
    inner: Rc<DocumentInner>,
}

impl PartialEq for SharedDocument {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.inner, &other.inner)
    }
}

impl Eq for SharedDocument {}

impl fmt::Debug for SharedDocument {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedDocument")
            .field("id", &self.inner.id)
            .field("revision", &self.inner.revision.get())
            .field("panes", &self.inner.live_panes().len())
            .finish()
    }
}

struct DocumentInner {
    id: DocumentId,
    revision: Rc<Cell<u64>>,
    buffer: sourceview5::Buffer,
    /// Live panes on this document, in registration order. Weak avoids the
    /// document keeping closed views alive.
    panes: RefCell<Vec<Weak<PaneInner>>>,
    /// The pane whose selection currently occupies the buffer's native
    /// insert/selection_bound marks.
    active: RefCell<Option<Weak<PaneInner>>>,
}

impl SharedDocument {
    /// Create an empty shared document. Requires an initialised GTK thread.
    pub fn new() -> Self {
        let buffer = sourceview5::Buffer::new(None);
        buffer.set_highlight_syntax(true);
        buffer.set_enable_undo(true);
        // 0 means unlimited undo levels (GTK4 uses a guint here).
        buffer.set_max_undo_levels(0);
        let revision = Rc::new(Cell::new(0_u64));
        let counter = Rc::clone(&revision);
        buffer.connect_changed(move |_| counter.set(counter.get().wrapping_add(1)));
        Self {
            inner: Rc::new(DocumentInner {
                id: DocumentId::fresh(),
                revision,
                buffer,
                panes: RefCell::default(),
                active: RefCell::default(),
            }),
        }
    }

    /// Create a shared document preloaded with `text` (outside undo history).
    pub fn with_text(text: &str) -> Self {
        let document = Self::new();
        document.load(text);
        document
    }

    /// Wrap the buffer, identity and revision counter of an existing
    /// [`crate::SourceEngine`] so split views share that engine's live text and
    /// undo history instead of creating a second document.
    pub fn from_source_engine(engine: &crate::SourceEngine) -> Self {
        Self {
            inner: Rc::new(DocumentInner {
                id: engine.document,
                revision: Rc::clone(&engine.revision),
                buffer: engine.buffer.clone(),
                panes: RefCell::default(),
                active: RefCell::default(),
            }),
        }
    }

    /// Stable identity, shared by all panes displaying this document.
    pub fn id(&self) -> DocumentId {
        self.inner.id
    }

    pub fn version(&self) -> Version {
        Version {
            document: self.inner.id,
            revision: Revision(self.inner.revision.get()),
        }
    }

    pub fn text(&self) -> String {
        let buffer = &self.inner.buffer;
        buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), true)
            .to_string()
    }

    /// Replace the whole content outside the undo history (opening a file).
    /// Every pane's saved cursor/selection is reset to the start.
    pub fn load(&self, text: &str) {
        self.inner.load(text);
    }

    /// The single underlying source buffer.
    pub fn buffer(&self) -> &sourceview5::Buffer {
        &self.inner.buffer
    }

    pub fn can_undo(&self) -> bool {
        self.inner.buffer.can_undo()
    }

    pub fn undo(&self) -> bool {
        self.inner.undo()
    }

    pub fn redo(&self) -> bool {
        self.inner.redo()
    }

    pub fn language(&self) -> Option<Language> {
        self.inner
            .buffer
            .language()
            .and_then(|language| Language::from_source_id(&language.id()))
    }

    /// Manual language selection, shared by all views of the document.
    pub fn set_language(&self, language: Option<Language>) -> bool {
        let Some(language) = language else {
            self.inner.buffer.set_language(None);
            return true;
        };
        match sourceview5::LanguageManager::default().language(language.source_id()) {
            Some(source) => {
                self.inner.buffer.set_language(Some(&source));
                true
            }
            None => false,
        }
    }

    /// Number of live views currently displaying this document.
    pub fn pane_count(&self) -> usize {
        self.inner.live_panes().len()
    }

    fn register(&self, pane: &Rc<PaneInner>) {
        self.inner.panes.borrow_mut().push(Rc::downgrade(pane));
        if self.inner.active_pane().is_none() {
            // First view: adopt any existing native selection, which matters
            // when wrapping an already-open SourceEngine.
            pane.sync_from_buffer();
            *self.inner.active.borrow_mut() = Some(Rc::downgrade(pane));
        }
    }
}

impl Default for SharedDocument {
    fn default() -> Self {
        Self::new()
    }
}

impl From<&str> for SharedDocument {
    fn from(text: &str) -> Self {
        Self::with_text(text)
    }
}

impl From<&crate::SourceEngine> for SharedDocument {
    fn from(engine: &crate::SourceEngine) -> Self {
        Self::from_source_engine(engine)
    }
}

impl DocumentInner {
    fn live_panes(&self) -> Vec<Rc<PaneInner>> {
        self.panes
            .borrow()
            .iter()
            .filter_map(|weak| weak.upgrade())
            .collect()
    }

    fn active_pane(&self) -> Option<Rc<PaneInner>> {
        self.active
            .borrow()
            .as_ref()
            .and_then(|weak| weak.upgrade())
    }

    fn is_active(&self, id: PaneId) -> bool {
        self.active_pane().is_some_and(|pane| pane.id == id)
    }

    fn activate(&self, pane: &Rc<PaneInner>) {
        if let Some(current) = self.active_pane() {
            if Rc::ptr_eq(&current, pane) {
                // Same owner: capture any native cursor/selection movement
                // instead of overwriting it with saved marks.
                current.sync_from_buffer();
                return;
            }
            current.sync_from_buffer();
        }
        *self.active.borrow_mut() = Some(Rc::downgrade(pane));
        pane.restore_to_buffer();
    }

    fn unregister(&self, id: PaneId) {
        self.panes
            .borrow_mut()
            .retain(|weak| weak.upgrade().is_some_and(|pane| pane.id != id));
        // During `Drop` the last Rc to the active pane may already be in the
        // process of being dropped, so `upgrade()` can return None even though
        // the active slot still refers to it.
        let active_slot_present = self.active.borrow().is_some();
        let was_active = self
            .active_pane()
            .map_or(active_slot_present, |pane| pane.id == id);
        if was_active {
            let _ = self.active.replace(None);
            // Promote another live view of the same document, if any.
            let next = self.panes.borrow().iter().find_map(|weak| weak.upgrade());
            if let Some(next) = next {
                *self.active.borrow_mut() = Some(Rc::downgrade(&next));
                next.restore_to_buffer();
            }
        }
    }

    fn load(&self, text: &str) {
        let panes = self.live_panes();
        self.buffer.begin_irreversible_action();
        self.buffer.set_text(text);
        self.buffer.end_irreversible_action();
        self.buffer.set_modified(false);
        self.buffer.place_cursor(&self.buffer.start_iter());
        for pane in panes {
            pane.reset_marks_to_start();
        }
    }

    fn undo(&self) -> bool {
        if !self.buffer.can_undo() {
            return false;
        }
        self.buffer.undo();
        if let Some(active) = self.active_pane() {
            active.sync_from_buffer();
        }
        true
    }

    fn redo(&self) -> bool {
        if !self.buffer.can_redo() {
            return false;
        }
        self.buffer.redo();
        if let Some(active) = self.active_pane() {
            active.sync_from_buffer();
        }
        true
    }
}

// ---------------------------------------------------------------------------
// Pane
// ---------------------------------------------------------------------------

/// Stable identifier for one view within a document/workspace.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PaneId(u64);

impl PaneId {
    fn fresh() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let mut current = NEXT.load(Ordering::Relaxed);
        loop {
            let next = current.checked_add(1).expect("pane IDs exhausted");
            match NEXT.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(previous) => return Self(previous),
                Err(actual) => current = actual,
            }
        }
    }

    pub fn raw(self) -> u64 {
        self.0
    }
}

/// One independent editable view of a [`SharedDocument`].
///
/// The pane owns its GtkSourceView, its scrolled window (and therefore its own
/// horizontal/vertical adjustments) and its saved cursor/selection marks.  It
/// implements [`EditorEngine`], delegating text, version and undo history to
/// the shared document while keeping selection and scrolling independent.
#[derive(Clone)]
pub struct EditorPane {
    inner: Rc<PaneInner>,
}

/// Convenience alias used in split-oriented call sites.
pub type SplitPane = EditorPane;

impl PartialEq for EditorPane {
    fn eq(&self, other: &Self) -> bool {
        self.inner.id == other.inner.id
    }
}

impl Eq for EditorPane {}

impl fmt::Debug for EditorPane {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EditorPane")
            .field("id", &self.inner.id)
            .field("document", &self.inner.document.id())
            .finish()
    }
}

struct PaneInner {
    id: PaneId,
    document: SharedDocument,
    view: sourceview5::View,
    scrolled: gtk::ScrolledWindow,
    /// Insert/caret mark. Right gravity so typing at the caret leaves the
    /// caret after the inserted text.
    caret_mark: gtk::TextMark,
    /// Selection anchor mark. Left gravity so an edit at the anchor keeps the
    /// anchor before inserted text.
    anchor_mark: gtk::TextMark,
    workspace: RefCell<Weak<WorkspaceInner>>,
    cleaned: Cell<bool>,
}

impl EditorPane {
    /// Create a new view of `document`. Requires an initialised GTK thread.
    pub fn new(document: SharedDocument) -> Self {
        let id = PaneId::fresh();
        let buffer = document.buffer().clone();
        let view = sourceview5::View::with_buffer(&buffer);
        view.set_monospace(true);
        view.set_show_line_numbers(true);
        view.set_editable(true);
        view.set_cursor_visible(true);
        view.set_wrap_mode(gtk::WrapMode::None);
        view.set_tab_width(crate::columns::TAB_WIDTH as u32);
        // Each pane owns a separate scrolled window, hence separate
        // adjustments and independent scrolling.
        let scrolled = gtk::ScrolledWindow::builder()
            .hexpand(true)
            .vexpand(true)
            .child(&view)
            .build();
        let caret_name = format!("rustpad-pane-{}-caret", id.0);
        let anchor_name = format!("rustpad-pane-{}-anchor", id.0);
        let start = buffer.start_iter();
        let caret_mark = buffer.create_mark(Some(&caret_name), &start, false);
        let anchor_mark = buffer.create_mark(Some(&anchor_name), &start, true);
        let inner = Rc::new(PaneInner {
            id,
            document: document.clone(),
            view,
            scrolled,
            caret_mark,
            anchor_mark,
            workspace: RefCell::new(Weak::<WorkspaceInner>::new()),
            cleaned: Cell::new(false),
        });
        document.register(&inner);

        // Native focus changes should update the document's active pane and
        // the workspace's focused-pane routing target.
        let focus = gtk::EventControllerFocus::new();
        let weak = Rc::downgrade(&inner);
        focus.connect_enter(move |_| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            inner.document.inner.activate(&inner);
            let workspace = inner.workspace.borrow().upgrade();
            if let Some(workspace) = workspace {
                workspace.focus_by_id(inner.id);
            }
        });
        inner.view.add_controller(focus);
        EditorPane { inner }
    }

    pub fn id(&self) -> PaneId {
        self.inner.id
    }

    pub fn document(&self) -> SharedDocument {
        self.inner.document.clone()
    }

    pub fn document_id(&self) -> DocumentId {
        self.inner.document.id()
    }

    /// The underlying GtkSourceView (same as [`EditorPane::view`]).
    pub fn gtk_view(&self) -> &sourceview5::View {
        &self.inner.view
    }

    pub fn view(&self) -> &sourceview5::View {
        &self.inner.view
    }

    pub fn gtk_buffer(&self) -> &sourceview5::Buffer {
        self.inner.document.buffer()
    }

    pub fn buffer(&self) -> &sourceview5::Buffer {
        self.inner.document.buffer()
    }

    /// The scrolled window wrapping this pane's view.
    pub fn scrolled_window(&self) -> &gtk::ScrolledWindow {
        &self.inner.scrolled
    }

    /// Widget to insert into a container.
    pub fn widget(&self) -> &gtk::Widget {
        self.inner.scrolled.upcast_ref()
    }

    /// Transfer the document's native selection to this pane (saving the
    /// previous active pane's selection first).
    pub fn activate(&self) {
        self.inner.document.inner.activate(&self.inner);
    }

    /// Save the live native selection into this pane's marks if it currently
    /// owns the buffer selection.
    pub fn save_selection(&self) {
        if self.inner.document.inner.is_active(self.inner.id) {
            self.inner.sync_from_buffer();
        }
    }

    pub fn is_active(&self) -> bool {
        self.inner.document.inner.is_active(self.inner.id)
    }

    /// True when the GTK view itself currently has keyboard focus.
    pub fn is_focused(&self) -> bool {
        self.inner.view.is_focus()
    }

    pub fn version(&self) -> Version {
        self.inner.document.version()
    }

    pub fn text(&self) -> String {
        self.inner.document.text()
    }

    /// Replace the whole shared document outside undo history.
    pub fn load(&self, text: &str) {
        self.inner.document.load(text);
    }

    /// The non-empty selected byte range of this pane.
    pub fn selection(&self) -> Option<Range<usize>> {
        if self.is_active() {
            self.inner.sync_from_buffer();
        }
        let text = self.inner.document.text();
        let buffer = self.inner.document.buffer();
        let caret = PaneInner::byte_at_mark(&text, buffer, &self.inner.caret_mark)?;
        let anchor = PaneInner::byte_at_mark(&text, buffer, &self.inner.anchor_mark)?;
        (caret != anchor).then_some(caret.min(anchor)..caret.max(anchor))
    }

    /// Byte offset of this pane's insertion caret.
    pub fn caret(&self) -> Option<usize> {
        if self.is_active() {
            self.inner.sync_from_buffer();
        }
        let text = self.inner.document.text();
        PaneInner::byte_at_mark(&text, self.inner.document.buffer(), &self.inner.caret_mark)
    }

    /// Select a UTF-8 byte range in this pane without disturbing any other
    /// pane's saved cursor/selection.
    pub fn select(&self, range: Range<usize>) -> Result<(), CommandError> {
        let text = self.inner.document.text();
        text.get(range.clone())
            .ok_or(CommandError::InvalidSelection)?;
        self.inner.set_selection_marks(range.start, range.end)
    }

    /// Place this pane's caret at `caret` with the selection's other end at
    /// `anchor` (UTF-8 byte offsets), keeping the selection direction. Used
    /// to restore saved view state; other panes are not disturbed.
    pub fn set_caret_and_anchor(&self, caret: usize, anchor: usize) -> Result<(), CommandError> {
        let text = self.inner.document.text();
        if !text.is_char_boundary(caret) || !text.is_char_boundary(anchor) {
            return Err(CommandError::InvalidSelection);
        }
        self.inner.set_selection_marks(caret, anchor)
    }

    /// Apply one edit as one undo unit on the shared document. Checked against
    /// `expected`; the document's other views update automatically.
    pub fn replace(&self, expected: Version, edit: &Edit) -> Result<Version, CommandError> {
        self.inner.replace(expected, edit)
    }

    pub fn undo(&self) -> bool {
        self.inner.document.undo()
    }

    pub fn redo(&self) -> bool {
        self.inner.document.redo()
    }

    pub fn language(&self) -> Option<Language> {
        self.inner.document.language()
    }

    pub fn set_language(&self, language: Option<Language>) -> bool {
        self.inner.document.set_language(language)
    }

    /// Make this pane the focused view (activating its document selection and
    /// grabbing GTK focus when a window is realized).
    pub fn focus(&self) {
        self.activate();
        let workspace = self.inner.workspace.borrow().upgrade();
        if let Some(workspace) = workspace {
            workspace.focus_by_id(self.inner.id);
        }
        let _ = self.inner.view.grab_focus();
    }

    fn attach_workspace(&self, workspace: Weak<WorkspaceInner>) {
        *self.inner.workspace.borrow_mut() = workspace;
    }

    fn detach_workspace(&self) {
        *self.inner.workspace.borrow_mut() = Weak::<WorkspaceInner>::new();
    }
}

impl PaneInner {
    fn check_version(&self, expected: Version) -> Result<(), CommandError> {
        let current = self.document.version();
        if current.document != expected.document {
            return Err(CommandError::WrongDocument);
        }
        if current.revision != expected.revision {
            return Err(CommandError::StaleRevision);
        }
        Ok(())
    }

    fn byte_at_mark(
        text: &str,
        buffer: &sourceview5::Buffer,
        mark: &gtk::TextMark,
    ) -> Option<usize> {
        let iter = buffer.iter_at_mark(mark);
        char_to_byte(text, usize::try_from(iter.offset()).ok()?)
    }

    fn char_offset(text: &str, byte: usize) -> Result<i32, CommandError> {
        byte_to_char(text, byte)
            .and_then(|chars| i32::try_from(chars).ok())
            .ok_or(CommandError::InvalidSelection)
    }

    /// Move the pane's saved marks to byte positions and, when this pane owns
    /// the native selection, update the native buffer selection too.
    fn set_selection_marks(
        &self,
        caret_byte: usize,
        anchor_byte: usize,
    ) -> Result<(), CommandError> {
        let text = self.document.text();
        let buffer = self.document.buffer();
        let caret_char = Self::char_offset(&text, caret_byte)?;
        let anchor_char = Self::char_offset(&text, anchor_byte)?;
        let caret_iter = buffer.iter_at_offset(caret_char);
        let anchor_iter = buffer.iter_at_offset(anchor_char);
        buffer.move_mark(&self.caret_mark, &caret_iter);
        buffer.move_mark(&self.anchor_mark, &anchor_iter);
        if self.document.inner.is_active(self.id) {
            let caret_iter = buffer.iter_at_mark(&self.caret_mark);
            let anchor_iter = buffer.iter_at_mark(&self.anchor_mark);
            buffer.select_range(&caret_iter, &anchor_iter);
        }
        Ok(())
    }

    fn sync_from_buffer(&self) {
        let buffer = self.document.buffer();
        let insert = buffer.iter_at_mark(&buffer.get_insert());
        let bound = buffer.iter_at_mark(&buffer.selection_bound());
        buffer.move_mark(&self.caret_mark, &insert);
        buffer.move_mark(&self.anchor_mark, &bound);
    }

    fn restore_to_buffer(&self) {
        let buffer = self.document.buffer();
        let caret = buffer.iter_at_mark(&self.caret_mark);
        let anchor = buffer.iter_at_mark(&self.anchor_mark);
        buffer.select_range(&caret, &anchor);
    }

    fn reset_marks_to_start(&self) {
        let buffer = self.document.buffer();
        let start = buffer.start_iter();
        buffer.move_mark(&self.caret_mark, &start);
        buffer.move_mark(&self.anchor_mark, &start);
    }

    fn replace(&self, expected: Version, edit: &Edit) -> Result<Version, CommandError> {
        self.check_version(expected)?;
        let text = self.document.text();
        text.get(edit.range.clone())
            .ok_or(CommandError::InvalidSelection)?;
        let first = Self::char_offset(&text, edit.range.start)?;
        let last = Self::char_offset(&text, edit.range.end)?;

        // Materialise any native selection movement before marks follow the edit.
        if let Some(active) = self.document.inner.active_pane() {
            active.sync_from_buffer();
        }

        let buffer = self.document.buffer();
        let mut start = buffer.iter_at_offset(first);
        let mut end = buffer.iter_at_offset(last);
        buffer.begin_user_action();
        if first != last {
            buffer.delete(&mut start, &mut end);
        }
        if !edit.replacement.is_empty() {
            buffer.insert(&mut start, &edit.replacement);
        }
        buffer.end_user_action();

        let (caret, anchor) = match selection_after(edit, text.len()) {
            Some(range) => (range.start, range.end),
            None => (edit.range.start, edit.range.start),
        };
        self.set_selection_marks(caret, anchor)?;
        Ok(self.document.version())
    }

    fn cleanup(&self) {
        if self.cleaned.replace(true) {
            return;
        }
        self.document.inner.unregister(self.id);
        let mark_safe = |mark: &gtk::TextMark| !mark.is_deleted();
        let buffer = self.document.buffer();
        if mark_safe(&self.caret_mark) {
            buffer.delete_mark(&self.caret_mark);
        }
        if mark_safe(&self.anchor_mark) {
            buffer.delete_mark(&self.anchor_mark);
        }
    }
}

impl Drop for PaneInner {
    fn drop(&mut self) {
        self.cleanup();
        // A detached GtkSourceView may outlive this pane through its gutter
        // snapshot. Other panes keep their own references to the document.
        self.view.set_buffer(None::<&gtk::TextBuffer>);
    }
}

fn selection_after(edit: &Edit, old_len: usize) -> Option<Range<usize>> {
    let end = edit.range.start + edit.replacement.len();
    (edit.range != (0..old_len) && end > edit.range.start).then_some(edit.range.start..end)
}

impl EditorEngine for EditorPane {
    fn version(&self) -> Version {
        self.inner.document.version()
    }

    fn text(&self) -> String {
        self.inner.document.text()
    }

    fn load(&self, text: &str) {
        self.inner.document.load(text);
    }

    fn selection(&self) -> Option<Range<usize>> {
        EditorPane::selection(self)
    }

    fn select(&self, range: Range<usize>) -> Result<(), CommandError> {
        EditorPane::select(self, range)
    }

    fn caret(&self) -> Option<usize> {
        EditorPane::caret(self)
    }

    fn replace(&self, expected: Version, edit: &Edit) -> Result<Version, CommandError> {
        self.inner.replace(expected, edit)
    }

    fn undo(&self) -> bool {
        self.inner.document.undo()
    }

    fn language(&self) -> Option<Language> {
        self.inner.document.language()
    }

    fn set_language(&self, language: Option<Language>) -> bool {
        self.inner.document.set_language(language)
    }

    fn focus(&self) {
        EditorPane::focus(self);
    }
}

// ---------------------------------------------------------------------------
// Split workspace
// ---------------------------------------------------------------------------

/// A window-level split container holding one or two independent panes.
///
/// The primary pane is the paned start child; the optional secondary pane is
/// the end child.  `split`/`split_with` create the secondary pane; `close_pane`
/// removes either pane while keeping the other alive.  The focused pane is the
/// routing target for pointer/focus events and for the workspace's own
/// `EditorEngine` implementation.
#[derive(Clone)]
pub struct SplitWorkspace {
    inner: Rc<WorkspaceInner>,
}

impl fmt::Debug for SplitWorkspace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.inner.state.borrow();
        f.debug_struct("SplitWorkspace")
            .field("panes", &state.panes.len())
            .field("orientation", &state.orientation)
            .field("focused", &state.focused)
            .finish()
    }
}

struct WorkspaceInner {
    paned: gtk::Paned,
    state: RefCell<WorkspaceState>,
}

struct WorkspaceState {
    panes: Vec<EditorPane>,
    focused: PaneId,
    orientation: Option<SplitOrientation>,
}

impl WorkspaceInner {
    fn focus_by_id(&self, id: PaneId) -> bool {
        let pane = {
            let state = self.state.borrow();
            state.panes.iter().find(|pane| pane.id() == id).cloned()
        };
        let Some(pane) = pane else {
            return false;
        };
        let old = {
            let state = self.state.borrow();
            state
                .panes
                .iter()
                .find(|pane| pane.id() == state.focused)
                .cloned()
        };
        if let Some(old) = old {
            if old.id() != id {
                old.save_selection();
            }
        }
        pane.activate();
        self.state.borrow_mut().focused = id;
        true
    }
}

impl SplitWorkspace {
    /// Create a workspace containing a single primary view of `document`.
    pub fn new(document: SharedDocument) -> Self {
        let paned = gtk::Paned::new(gtk::Orientation::Horizontal);
        paned.set_hexpand(true);
        paned.set_vexpand(true);

        let primary = EditorPane::new(document);
        paned.set_start_child(Some(primary.widget()));
        let inner = Rc::new(WorkspaceInner {
            paned,
            state: RefCell::new(WorkspaceState {
                focused: primary.id(),
                panes: vec![primary.clone()],
                orientation: None,
            }),
        });
        primary.attach_workspace(Rc::downgrade(&inner));
        Self { inner }
    }

    /// Create a workspace already split into two views.
    pub fn with_split_documents(
        orientation: SplitOrientation,
        first: SharedDocument,
        second: SharedDocument,
    ) -> Result<Self, SplitError> {
        let workspace = Self::new(first);
        workspace.split_with(orientation, &second)?;
        Ok(workspace)
    }

    /// The paned container widget to add to a window.
    pub fn widget(&self) -> &gtk::Widget {
        self.inner.paned.upcast_ref()
    }

    pub fn paned(&self) -> &gtk::Paned {
        &self.inner.paned
    }

    pub fn len(&self) -> usize {
        self.inner.state.borrow().panes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.state.borrow().panes.is_empty()
    }

    pub fn is_split(&self) -> bool {
        self.len() > 1
    }

    /// Current split orientation, or `None` while unsplit.
    pub fn orientation(&self) -> Option<SplitOrientation> {
        self.inner.state.borrow().orientation
    }

    /// All panes in layout order (start child first).
    pub fn panes(&self) -> Vec<EditorPane> {
        self.inner.state.borrow().panes.clone()
    }

    pub fn pane(&self, id: PaneId) -> Option<EditorPane> {
        self.inner
            .state
            .borrow()
            .panes
            .iter()
            .find(|pane| pane.id() == id)
            .cloned()
    }

    /// The start-child pane (always present).
    pub fn primary(&self) -> Option<EditorPane> {
        self.inner.state.borrow().panes.first().cloned()
    }

    /// The end-child pane, if the workspace is split.
    pub fn secondary(&self) -> Option<EditorPane> {
        self.inner.state.borrow().panes.get(1).cloned()
    }

    /// The pane that receives routed edits.
    pub fn focused(&self) -> Option<EditorPane> {
        let state = self.inner.state.borrow();
        state
            .panes
            .iter()
            .find(|pane| pane.id() == state.focused)
            .cloned()
            .or_else(|| state.panes.first().cloned())
    }

    pub fn focused_pane(&self) -> Option<EditorPane> {
        self.focused()
    }

    pub fn focused_document(&self) -> Option<SharedDocument> {
        self.focused().map(|pane| pane.document())
    }

    /// Route edits/commands to `pane` (which must belong to this workspace)
    /// and make its saved selection the active one for its document.
    pub fn set_focused(&self, pane: &EditorPane) -> bool {
        self.inner.focus_by_id(pane.id())
    }

    /// Like [`SplitWorkspace::set_focused`] and also grabs GTK keyboard focus.
    pub fn focus_pane(&self, pane: &EditorPane) -> bool {
        if !self.inner.focus_by_id(pane.id()) {
            return false;
        }
        if let Some(found) = self.pane(pane.id()) {
            let _ = found.view().grab_focus();
        }
        true
    }

    /// Split the focused document in two. The new secondary view becomes
    /// focused. Fails with [`SplitError::AlreadySplit`] when already split.
    pub fn split(&self, orientation: SplitOrientation) -> Result<EditorPane, SplitError> {
        let document = self.focused_document().ok_or(SplitError::UnknownPane)?;
        self.split_with(orientation, &document)
    }

    /// Split with the secondary view showing `document` (which may be the same
    /// shared document as the focused view or a different document).
    pub fn split_with(
        &self,
        orientation: SplitOrientation,
        document: &SharedDocument,
    ) -> Result<EditorPane, SplitError> {
        if self.is_split() {
            return Err(SplitError::AlreadySplit);
        }
        let pane = EditorPane::new(document.clone());
        pane.attach_workspace(Rc::downgrade(&self.inner));
        {
            let mut state = self.inner.state.borrow_mut();
            state.panes.push(pane.clone());
            state.orientation = Some(orientation);
            state.focused = pane.id();
        }
        self.inner
            .paned
            .set_orientation(orientation.gtk_orientation());
        self.inner.paned.set_end_child(Some(pane.widget()));
        self.inner
            .paned
            .set_position(orientation.default_position());
        pane.activate();
        pane.focus();
        Ok(pane)
    }

    pub fn split_horizontal(&self) -> Result<EditorPane, SplitError> {
        self.split(SplitOrientation::Horizontal)
    }

    pub fn split_vertical(&self) -> Result<EditorPane, SplitError> {
        self.split(SplitOrientation::Vertical)
    }

    /// Change the orientation of an existing split (or the default paned
    /// orientation while unsplit).
    pub fn set_orientation(&self, orientation: SplitOrientation) {
        self.inner
            .paned
            .set_orientation(orientation.gtk_orientation());
        let split = {
            let mut state = self.inner.state.borrow_mut();
            if state.panes.len() > 1 {
                state.orientation = Some(orientation);
                true
            } else {
                false
            }
        };
        if split {
            self.inner
                .paned
                .set_position(orientation.default_position());
        }
    }

    pub fn position(&self) -> i32 {
        self.inner.paned.position()
    }

    pub fn set_position(&self, position: i32) {
        self.inner.paned.set_position(position);
    }

    /// Close one pane, keeping the other pane (and its document, content,
    /// undo history and saved selection). Returns false for an unknown pane or
    /// when it is the last remaining view.
    pub fn close_pane(&self, pane: &EditorPane) -> bool {
        if self.len() <= 1 {
            return false;
        }
        let removed = {
            let mut state = self.inner.state.borrow_mut();
            let Some(index) = state
                .panes
                .iter()
                .position(|candidate| candidate.id() == pane.id())
            else {
                return false;
            };
            if state.panes.len() <= 1 {
                return false;
            }
            let removed = state.panes.remove(index);
            let remaining = state.panes[0].clone();
            state.focused = remaining.id();
            state.orientation = None;
            removed
        };
        removed.detach_workspace();
        // Detach both paned children before reattaching the survivor, so no
        // widget remains parented to a replaced paned child slot.
        self.inner.paned.set_start_child(None::<&gtk::Widget>);
        self.inner.paned.set_end_child(None::<&gtk::Widget>);
        // Remove the closed view from the document registry immediately so a
        // surviving view of the same document can be activated. Marks are
        // deleted when the last handle to the closed pane drops.
        removed.inner.document.inner.unregister(removed.inner.id);
        let remaining = self.primary().expect("workspace retains one pane");
        self.inner.paned.set_start_child(Some(remaining.widget()));
        remaining.activate();
        let _ = remaining.view().grab_focus();
        true
    }

    pub fn close_pane_id(&self, id: PaneId) -> bool {
        let Some(pane) = self.pane(id) else {
            return false;
        };
        self.close_pane(&pane)
    }

    /// Alias for [`SplitWorkspace::close_pane`].
    pub fn close(&self, pane: &EditorPane) -> bool {
        self.close_pane(pane)
    }

    /// Close the secondary pane of a split, if any.
    pub fn close_secondary(&self) -> bool {
        let Some(secondary) = self.secondary() else {
            return false;
        };
        self.close_pane(&secondary)
    }

    /// Close the currently focused pane, unless it is the last view.
    pub fn close_focused(&self) -> bool {
        let Some(focused) = self.focused() else {
            return false;
        };
        self.close_pane(&focused)
    }

    pub fn text(&self) -> String {
        self.focused().map_or_else(String::new, |pane| pane.text())
    }

    pub fn version(&self) -> Version {
        self.focused()
            .expect("workspace always has a pane")
            .version()
    }

    pub fn selection(&self) -> Option<Range<usize>> {
        self.focused().and_then(|pane| pane.selection())
    }

    pub fn select(&self, range: Range<usize>) -> Result<(), CommandError> {
        self.focused()
            .ok_or(CommandError::WrongDocument)?
            .select(range)
    }

    pub fn caret(&self) -> Option<usize> {
        self.focused().and_then(|pane| pane.caret())
    }

    pub fn replace(&self, expected: Version, edit: &Edit) -> Result<Version, CommandError> {
        self.focused()
            .ok_or(CommandError::WrongDocument)?
            .replace(expected, edit)
    }

    pub fn load(&self, text: &str) {
        if let Some(pane) = self.focused() {
            pane.load(text);
        }
    }

    pub fn undo(&self) -> bool {
        self.focused().is_some_and(|pane| pane.undo())
    }

    pub fn redo(&self) -> bool {
        self.focused().is_some_and(|pane| pane.redo())
    }

    pub fn language(&self) -> Option<Language> {
        self.focused().and_then(|pane| pane.language())
    }

    pub fn set_language(&self, language: Option<Language>) -> bool {
        self.focused()
            .is_some_and(|pane| pane.set_language(language))
    }

    pub fn focus(&self) {
        if let Some(pane) = self.focused() {
            pane.focus();
        }
    }
}

impl EditorEngine for SplitWorkspace {
    fn version(&self) -> Version {
        SplitWorkspace::version(self)
    }

    fn text(&self) -> String {
        SplitWorkspace::text(self)
    }

    fn load(&self, text: &str) {
        SplitWorkspace::load(self, text);
    }

    fn selection(&self) -> Option<Range<usize>> {
        SplitWorkspace::selection(self)
    }

    fn select(&self, range: Range<usize>) -> Result<(), CommandError> {
        SplitWorkspace::select(self, range)
    }

    fn caret(&self) -> Option<usize> {
        SplitWorkspace::caret(self)
    }

    fn replace(&self, expected: Version, edit: &Edit) -> Result<Version, CommandError> {
        SplitWorkspace::replace(self, expected, edit)
    }

    fn undo(&self) -> bool {
        SplitWorkspace::undo(self)
    }

    fn language(&self) -> Option<Language> {
        SplitWorkspace::language(self)
    }

    fn set_language(&self, language: Option<Language>) -> bool {
        SplitWorkspace::set_language(self, language)
    }

    fn focus(&self) {
        SplitWorkspace::focus(self);
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gtk_thread;
    use gtk::glib;
    use std::time::{Duration, Instant};

    fn pump() {
        let context = glib::MainContext::default();
        for _ in 0..8 {
            while context.iteration(false) {}
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn wait_until(mut condition: impl FnMut() -> bool) {
        let context = glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !condition() && Instant::now() < deadline {
            while context.iteration(false) {}
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn replace_text(pane: &EditorPane, range: Range<usize>, replacement: &str) -> Version {
        let version = pane.version();
        pane.replace(
            version,
            &Edit {
                range,
                replacement: replacement.to_owned(),
            },
        )
        .expect("replace succeeds")
    }

    #[test]
    fn t056_split_orientations_layout_and_membership() {
        gtk_thread::run(|| {
            let document = SharedDocument::from("alpha\nbeta\ngamma\n");
            let horizontal = SplitWorkspace::new(document.clone());
            assert_eq!(horizontal.len(), 1);
            assert!(!horizontal.is_split());
            assert_eq!(horizontal.orientation(), None);

            let right = horizontal
                .split_horizontal()
                .expect("horizontal split succeeds");
            assert!(horizontal.is_split());
            assert_eq!(horizontal.len(), 2);
            assert_eq!(horizontal.orientation(), Some(SplitOrientation::Horizontal));
            assert_eq!(
                horizontal.paned().orientation(),
                gtk::Orientation::Horizontal
            );
            assert!(horizontal.paned().start_child().is_some());
            assert!(horizontal.paned().end_child().is_some());
            assert_eq!(right.document_id(), document.id());
            assert_eq!(
                horizontal.split(SplitOrientation::Vertical).unwrap_err(),
                SplitError::AlreadySplit
            );
            assert_eq!(document.pane_count(), 2);

            let vertical = SplitWorkspace::new(document);
            let bottom = vertical.split_vertical().expect("vertical split succeeds");
            assert_eq!(vertical.orientation(), Some(SplitOrientation::Vertical));
            assert_eq!(vertical.paned().orientation(), gtk::Orientation::Vertical);
            assert_eq!(vertical.panes().len(), 2);
            assert_eq!(bottom.id(), vertical.secondary().unwrap().id());
        });
    }

    #[test]
    fn t056_shared_document_can_wrap_an_existing_source_engine() {
        gtk_thread::run(|| {
            let engine = crate::SourceEngine::new();
            engine.load("wrapped");
            engine.select(0..7).unwrap();
            let before = engine.version();
            let document = SharedDocument::from_source_engine(&engine);
            let workspace = SplitWorkspace::new(document.clone());
            let pane = workspace.primary().unwrap();
            let second = workspace.split_horizontal().unwrap();

            assert_eq!(document.id(), engine.version().document);
            assert_eq!(pane.version(), before);
            assert_eq!(
                pane.buffer().as_ptr(),
                engine.buffer().as_ptr(),
                "wrapped document must reuse the engine's buffer"
            );
            assert_eq!(pane.selection(), Some(0..7));
            let after = replace_text(&second, 0..7, "shared");
            assert_eq!(engine.version(), after);
            assert_eq!(engine.text(), "shared");
            assert_eq!(pane.text(), "shared");
            assert!(workspace.undo());
            assert_eq!(engine.text(), "wrapped");
        });
    }

    #[test]
    fn t056_shared_edit_appears_in_both_views_with_one_history() {
        gtk_thread::run(|| {
            let document = SharedDocument::from("hello world\nsecond line");
            let workspace = SplitWorkspace::new(document.clone());
            let first = workspace.primary().unwrap();
            let second = workspace.split_horizontal().unwrap();

            // Both views share one buffer and one document identity.
            assert_eq!(first.document_id(), second.document_id());
            assert_eq!(
                first.buffer().as_ptr(),
                second.buffer().as_ptr(),
                "shared views must use the same GtkSourceBuffer"
            );

            // Edit through the focused view (the newly created second view).
            assert_eq!(workspace.focused().unwrap().id(), second.id());
            first.select(0..5).unwrap();
            second.select(6..11).unwrap();
            let version = second.version();
            let edited = second
                .replace(
                    version,
                    &Edit {
                        range: 6..11,
                        replacement: "RustPad".into(),
                    },
                )
                .unwrap();
            let expected = "hello RustPad\nsecond line";
            assert!(edited.revision > version.revision);
            assert_eq!(first.text(), expected);
            assert_eq!(second.text(), expected);
            assert_eq!(document.text(), expected);
            // The other pane's selection is preserved independently.
            assert_eq!(first.selection(), Some(0..5));

            // Exactly one undo step reverses the shared edit in both views.
            assert!(workspace.undo());
            assert_eq!(first.text(), "hello world\nsecond line");
            assert_eq!(second.text(), "hello world\nsecond line");
            assert!(!workspace.undo());
            assert!(!document.can_undo());
            assert!(workspace.redo());
            assert_eq!(first.text(), expected);
            assert_eq!(second.text(), expected);
        });
    }

    #[test]
    fn t056_native_shared_edit_and_undo_update_both_views() {
        gtk_thread::run(|| {
            let document = SharedDocument::from("one two");
            let workspace = SplitWorkspace::new(document);
            let first = workspace.primary().unwrap();
            let second = workspace.split_horizontal().unwrap();

            first.select(0..3).unwrap();
            // Simulate native GTK typing into the active shared buffer.
            let buffer = second.buffer();
            buffer.begin_user_action();
            let mut iter = buffer.iter_at_offset(0);
            buffer.insert(&mut iter, ">> ");
            buffer.end_user_action();

            let expected = ">> one two";
            assert_eq!(first.text(), expected);
            assert_eq!(second.text(), expected);
            // The inactive pane's selection followed the text insertion via
            // its tags/marks instead of staying at stale offsets.
            assert_eq!(first.selection(), Some(3..6));

            // One native undo step is the single shared history.
            assert!(workspace.undo());
            assert_eq!(first.text(), "one two");
            assert_eq!(second.text(), "one two");
            assert_eq!(first.selection(), Some(0..3));
            assert!(!workspace.undo());
        });
    }

    #[test]
    fn t056_selection_and_caret_are_independent_per_pane() {
        gtk_thread::run(|| {
            let document = SharedDocument::from("0123456789\nabcdefghij\n");
            let workspace = SplitWorkspace::new(document);
            let first = workspace.primary().unwrap();
            let second = workspace.split_horizontal().unwrap();

            // Each pane can hold a different selection at the same time.
            first.select(1..4).unwrap();
            second.select(6..9).unwrap();
            assert_eq!(first.selection(), Some(1..4));
            assert_eq!(second.selection(), Some(6..9));
            assert_eq!(first.caret(), Some(1));
            assert_eq!(second.caret(), Some(6));

            // Focusing the first pane restores its selection into the shared
            // buffer without changing the second pane's saved location.
            assert!(workspace.set_focused(&first));
            assert_eq!(workspace.focused().unwrap().id(), first.id());
            assert_eq!(first.selection(), Some(1..4));
            assert_eq!(second.selection(), Some(6..9));
            assert!(
                first.buffer().selection_bounds().is_some(),
                "active pane's selection is the native buffer selection"
            );

            // Selecting in the other (now inactive) pane updates only that
            // pane, preserving the focused pane's location.
            second.select(12..15).unwrap();
            assert_eq!(first.selection(), Some(1..4));
            assert_eq!(second.selection(), Some(12..15));

            // Simulate native cursor movement in the active pane via the
            // buffer's own marks; the other pane must still preserve its spot.
            let buffer = first.buffer();
            buffer.place_cursor(&buffer.iter_at_offset(2));
            assert_eq!(first.selection(), None);
            assert_eq!(first.caret(), Some(2));
            assert_eq!(second.selection(), Some(12..15));

            // Focus the second pane: its saved selection is restored.
            assert!(workspace.set_focused(&second));
            assert_eq!(second.selection(), Some(12..15));
            assert_eq!(second.caret(), Some(12));
            assert_eq!(first.selection(), None);
            assert_eq!(first.caret(), Some(2));
        });
    }

    #[test]
    fn t056_scrolling_is_independent() {
        gtk_thread::run(|| {
            let text: String = (0..240)
                .map(|index| format!("line {index:03} padding padding padding\n"))
                .collect();
            let document = SharedDocument::from(text.as_str());
            let workspace = SplitWorkspace::new(document);
            let first = workspace.primary().unwrap();
            let second = workspace.split_horizontal().unwrap();

            let window = gtk::Window::builder()
                .title("RustPad split scroll test")
                .default_width(800)
                .default_height(400)
                .child(workspace.widget())
                .build();
            window.present();
            pump();

            let first_scroll = first.scrolled_window().clone();
            let second_scroll = second.scrolled_window().clone();
            assert_ne!(
                first_scroll.vadjustment().as_ptr(),
                second_scroll.vadjustment().as_ptr(),
                "panes must not share vertical adjustments"
            );
            let first_adjustment = first_scroll.vadjustment();
            let second_adjustment = second_scroll.vadjustment();
            wait_until(|| {
                first_adjustment.upper() > first_adjustment.page_size()
                    && second_adjustment.upper() > second_adjustment.page_size()
            });
            assert!(first_adjustment.upper() > first_adjustment.page_size());
            assert!(second_adjustment.upper() > second_adjustment.page_size());

            let upper = first_adjustment.upper() - first_adjustment.page_size();
            let first_target = (upper * 0.75).max(1.0);
            let second_target = (upper * 0.15).max(0.0);
            first_adjustment.set_value(first_target);
            pump();
            let first_location = first_adjustment.value();
            assert!(first_location > 0.0);
            assert_eq!(second_adjustment.value(), 0.0);

            second_adjustment.set_value(second_target);
            pump();
            assert!(
                (first_adjustment.value() - first_location).abs() < 0.5,
                "scrolling the second pane moved the first: {} vs {}",
                first_adjustment.value(),
                first_location
            );
            assert!((second_adjustment.value() - second_target).abs() < 0.5);

            // Also verify horizontal adjustments are distinct.
            assert_ne!(
                first_scroll.hadjustment().as_ptr(),
                second_scroll.hadjustment().as_ptr()
            );
            window.destroy();
        });
    }

    #[test]
    fn t056_different_documents_and_routed_edits() {
        gtk_thread::run(|| {
            let first_document = SharedDocument::from("AAAA");
            let second_document = SharedDocument::from("BBBB");
            let workspace = SplitWorkspace::new(first_document.clone());
            let first = workspace.primary().unwrap();
            let second = workspace
                .split_with(SplitOrientation::Vertical, &second_document)
                .unwrap();

            assert_ne!(first.document_id(), second.document_id());
            assert_ne!(
                first.buffer().as_ptr(),
                second.buffer().as_ptr(),
                "different documents must not share a buffer"
            );
            assert_eq!(workspace.focused().unwrap().id(), second.id());

            // Edits routed through the workspace go to the focused view.
            workspace
                .replace(
                    workspace.version(),
                    &Edit {
                        range: 0..4,
                        replacement: "BBBB-edited".into(),
                    },
                )
                .unwrap();
            assert_eq!(second.text(), "BBBB-edited");
            assert_eq!(first.text(), "AAAA");
            assert_eq!(first_document.text(), "AAAA");
            assert_eq!(second_document.text(), "BBBB-edited");

            assert!(workspace.set_focused(&first));
            get_workspace_replace(&workspace, 0..4, "AAAA-edited");
            assert_eq!(first.text(), "AAAA-edited");
            assert_eq!(second.text(), "BBBB-edited");

            // Independent undo histories follow each document.
            assert!(workspace.undo());
            assert_eq!(first.text(), "AAAA");
            assert_eq!(second.text(), "BBBB-edited");
            assert!(workspace.set_focused(&second));
            assert!(workspace.undo());
            assert_eq!(second.text(), "BBBB");

            // Multiple panes can also share the second document.
            let another = EditorPane::new(second_document.clone());
            assert_eq!(another.text(), "BBBB");
            assert_eq!(second_document.pane_count(), 2);
            assert_eq!(first_document.pane_count(), 1);
        });
    }

    fn get_workspace_replace(workspace: &SplitWorkspace, range: Range<usize>, text: &str) {
        workspace
            .replace(
                workspace.version(),
                &Edit {
                    range,
                    replacement: text.to_owned(),
                },
            )
            .unwrap();
    }

    #[test]
    fn t056_closing_one_view_retains_the_other() {
        gtk_thread::run(|| {
            let document = SharedDocument::from("keep this text\nsecond line\n");
            let workspace = SplitWorkspace::new(document.clone());
            let first = workspace.primary().unwrap();
            let second = workspace.split_horizontal().unwrap();

            // Give each pane a distinct selection and edit the shared text.
            first.select(0..4).unwrap();
            second.select(5..9).unwrap();
            replace_text(&second, 5..9, "RustPad");
            assert_eq!(first.text(), "keep RustPad text\nsecond line\n");
            assert_eq!(second.text(), first.text());

            // Close the secondary view; the primary stays attached and editable.
            assert!(workspace.close_pane(&second));
            assert_eq!(workspace.len(), 1);
            assert!(!workspace.is_split());
            assert_eq!(workspace.orientation(), None);
            assert!(workspace.paned().start_child().is_some());
            assert!(workspace.paned().end_child().is_none());
            assert_eq!(workspace.focused().unwrap().id(), first.id());
            assert_eq!(first.selection(), Some(0..4));
            assert!(first.widget().parent().is_some());
            assert_eq!(first.text(), "keep RustPad text\nsecond line\n");
            // The surviving view still edits the same document and history.
            replace_text(&first, 0..4, "KEEP");
            assert_eq!(document.text(), "KEEP RustPad text\nsecond line\n");
            assert!(workspace.undo());
            assert_eq!(document.text(), "keep RustPad text\nsecond line\n");

            // The last view cannot be closed.
            assert!(!workspace.close_pane(&first));
            assert!(!workspace.close_secondary());

            // Close the primary first in a fresh split: the secondary survives.
            let workspace2 = SplitWorkspace::new(document.clone());
            let primary = workspace2.primary().unwrap();
            let secondary = workspace2.split_vertical().unwrap();
            primary.select(2..6).unwrap();
            secondary.select(8..11).unwrap();
            assert!(workspace2.close_pane(&primary));
            assert_eq!(workspace2.len(), 1);
            assert_eq!(workspace2.focused().unwrap().id(), secondary.id());
            assert_eq!(workspace2.primary().unwrap().id(), secondary.id());
            assert!(workspace2.paned().start_child().is_some());
            assert!(workspace2.paned().end_child().is_none());
            assert_eq!(secondary.selection(), Some(8..11));
            assert_eq!(secondary.text(), "keep RustPad text\nsecond line\n");
            assert!(workspace2.paned().start_child().unwrap().parent().is_some());
            replace_text(&secondary, 13..17, "TEXT");
            assert_eq!(secondary.text(), "keep RustPad TEXT\nsecond line\n");
        });
    }

    #[test]
    fn t056_focus_routes_commands_and_refocuses_focused_view() {
        gtk_thread::run(|| {
            let document = SharedDocument::from("one two three");
            let workspace = SplitWorkspace::new(document);
            let first = workspace.primary().unwrap();
            let second = workspace.split_horizontal().unwrap();
            let engine: &dyn EditorEngine = &workspace;

            // Workspace is an EditorEngine routing to the focused pane.
            assert_eq!(workspace.focused().unwrap().id(), second.id());
            second.select(8..13).unwrap();
            let version = engine.version();
            engine
                .replace(
                    version,
                    &Edit {
                        range: 8..13,
                        replacement: "THREE".into(),
                    },
                )
                .unwrap();
            assert_eq!(engine.text(), "one two THREE");
            assert_eq!(first.text(), "one two THREE");
            assert_eq!(engine.selection(), Some(8..13));

            // Routing changes when another pane is focused.
            assert!(workspace.set_focused(&first));
            assert_eq!(workspace.focused().unwrap().id(), first.id());
            assert_eq!(workspace.text(), "one two THREE");
            assert_eq!(workspace.selection(), None);
            engine.focus();
            assert_eq!(workspace.focused().unwrap().id(), first.id());
        });
    }
}
