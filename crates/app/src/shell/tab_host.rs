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
use std::time::Duration;

use gtk::glib;
use gtk::prelude::*;
use rustpad_contracts::{byte_to_char, char_to_byte};
use rustpad_editor::follow::FollowMode;
use rustpad_editor::split::{
    EditorPane, SharedDocument, SplitOrientation as EditorSplit, SplitWorkspace,
};
use rustpad_session::journal::{BaseFingerprint, DraftId};
use rustpad_session::state::{LanguageChoice, TabKey, ViewState};
use rustpad_storage::files::{is_read_only, read_exact, FileState};
use rustpad_storage::watch::FileWatcher;
use rustpad_storage::{Encoding as LegacyEncoding, FileFormat, LineEnding};

use crate::encoding::{DocumentEncoding, Encoding, EncodingStatus};
use crate::ports::{DocumentId, EditorEngine, FileStore, Language, SourceEngine, StorageError};

struct SplitView {
    workspace: SplitWorkspace,
    orientation: EditorSplit,
}

struct FollowState {
    mode: FollowMode,
    prior_read_only: bool,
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
    read_only: Cell<bool>,
    /// `None` = auto-detect, `Some(None)` = forced plain text,
    /// `Some(Some(lang))` = forced language.
    language_override: RefCell<Option<Option<Language>>>,
    watcher: RefCell<Option<FileWatcher>>,
    raw_baseline: RefCell<Option<Vec<u8>>>,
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
        text_dirty || self.encoding.borrow().format_dirty()
    }

    /// Untitled, never edited and empty: may be replaced by an opened file.
    pub fn is_pristine(&self) -> bool {
        let buffer = self.engine.buffer();
        self.file.borrow().path().is_none()
            && buffer.char_count() == 0
            && !buffer.can_undo()
            && !buffer.can_redo()
            && !self.encoding.borrow().format_dirty()
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only.get()
    }

    /// Set the read-only guard for every view of this document.
    pub fn set_read_only(&self, read_only: bool) {
        self.read_only.set(read_only);
        let editable = !read_only;
        self.engine.view().set_editable(editable);
        if read_only {
            if let Some(controller) = self.selection_controller() {
                controller.clear_special();
            }
        }
        if let Some(split) = self.split.borrow().as_ref() {
            for pane in split.workspace.panes() {
                pane.view().set_editable(editable);
            }
        }
    }

    pub fn document_encoding(&self) -> DocumentEncoding {
        *self.encoding.borrow()
    }

    pub fn set_document_encoding(&self, encoding: DocumentEncoding) {
        *self.encoding.borrow_mut() = encoding;
    }

    pub fn encoding_status(&self) -> EncodingStatus {
        self.encoding.borrow().status(&self.engine.text())
    }

    pub fn language_override(&self) -> Option<Option<Language>> {
        self.language_override.borrow().clone()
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

    pub fn raw_baseline(&self) -> Option<Vec<u8>> {
        self.raw_baseline.borrow().clone()
    }

    pub fn set_raw_baseline(&self, bytes: Option<Vec<u8>>) {
        *self.raw_baseline.borrow_mut() = bytes;
    }

    pub fn watcher(&self) -> Option<FileWatcher> {
        self.watcher.borrow().clone()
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
                *self.raw_baseline.borrow_mut() = read_exact(path).ok();
                *self.base.borrow_mut() = BaseFingerprint::of(path).ok();
                let read_only = is_read_only(path);
                if read_only != self.read_only.get() {
                    // Preserve follow's own read-only guard when active.
                    if self.follow.borrow().is_none() {
                        self.set_read_only(read_only);
                    }
                }
            }
            None => {
                *self.watcher.borrow_mut() = None;
                *self.raw_baseline.borrow_mut() = None;
                *self.base.borrow_mut() = None;
                if self.follow.borrow().is_none() && self.read_only.get() {
                    self.set_read_only(false);
                }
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
        self.reset_document_state();
        let path = state.path().map(Path::to_path_buf);
        let encoding = codec_encoding_from_legacy(state.format().encoding);
        *self.file.borrow_mut() = state;
        self.engine.load(text);
        self.engine.view().set_editable(!self.read_only.get());
        *self.encoding.borrow_mut() = DocumentEncoding::new(encoding);
        self.set_draft_id(None);
        *self.language_override.borrow_mut() = None;
        self.sync_document_metadata_from_path(path.as_deref());
        self.refresh();
    }

    /// Set the file state and replace the buffer content. If the content
    /// differs from `file_state`'s saved text, the buffer is marked modified.
    /// This does NOT write anything to disk.
    pub fn set_file_state_and_text(&self, file_state: FileState, text: &str) {
        let path = file_state.path().map(Path::to_path_buf);
        let encoding = codec_encoding_from_legacy(file_state.format().encoding);
        let is_dirty = file_state.is_dirty(text);
        *self.file.borrow_mut() = file_state;
        self.engine.load(text);
        if is_dirty {
            self.engine.buffer().set_modified(true);
        }
        *self.encoding.borrow_mut() = DocumentEncoding::new(encoding);
        self.sync_document_metadata_from_path(path.as_deref());
        self.refresh();
    }

    pub fn set_file_state_only(&self, file_state: FileState) {
        *self.file.borrow_mut() = file_state;
        self.refresh();
    }

    /// Replace the content with a loaded file, outside the undo history.
    pub fn replace_loaded_text(&self, text: &str) {
        self.engine.load(text);
        self.refresh();
    }

    pub fn apply_view_state(&self, view: &ViewState, secondary: bool) {
        let text = self.engine.text();
        let cursor = view.cursor.min(text.len());
        let anchor = view.anchor.map(|a| a.min(text.len()));
        if secondary {
            if let Some(split) = self.split.borrow().as_ref() {
                if let Some(pane) = split.workspace.secondary() {
                    let (start, end) = match anchor {
                        Some(anchor) if anchor != cursor => {
                            (anchor.min(cursor), anchor.max(cursor))
                        }
                        _ => (cursor, cursor),
                    };
                    let _ = pane.select(start..end);
                    if cursor < start || cursor > end {
                        let _ = pane.select(cursor..cursor);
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
                let (start, end) = match anchor {
                    Some(anchor) if anchor != cursor => (anchor.min(cursor), anchor.max(cursor)),
                    _ => (cursor, cursor),
                };
                let _ = pane.select(start..end);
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
        if let Some(anchor) = anchor {
            if anchor != cursor {
                let buffer = self.engine.buffer();
                let text = self.engine.text();
                let cursor_chars = byte_to_char(&text, cursor).unwrap_or(0);
                let anchor_chars = byte_to_char(&text, anchor).unwrap_or(cursor_chars);
                let iter_cursor = buffer
                    .iter_at_offset(i32::try_from(cursor_chars).unwrap_or(buffer.char_count()));
                let iter_anchor = buffer
                    .iter_at_offset(i32::try_from(anchor_chars).unwrap_or(buffer.char_count()));
                buffer.select_range(&iter_anchor, &iter_cursor);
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

    /// Split this document into two independent views sharing its buffer,
    /// watcher, encoding state, journal draft and undo history.
    pub fn split(&self, orientation: EditorSplit) -> Result<(), String> {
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
        let editable = !self.read_only.get();
        for pane in workspace.panes() {
            pane.view().set_editable(editable);
        }
        *self.split.borrow_mut() = Some(SplitView {
            workspace,
            orientation,
        });
        Ok(())
    }

    pub fn unsplit(&self) -> bool {
        let taken = self.split.borrow_mut().take();
        let Some(split) = taken else {
            return false;
        };
        self.page.remove(split.workspace.widget());
        self.page.append(&self.primary_scrolled);
        drop(split);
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

    pub fn start_follow(&self) -> Result<(), String> {
        let Some(path) = self.path() else {
            return Err("Save the document before following a log".to_owned());
        };
        if let Some(existing) = self.follow.borrow_mut().take() {
            existing.mode.stop();
        }
        let mode = FollowMode::start(&path, self.engine.view(), &self.primary_scrolled)
            .map_err(|error| error.to_string())?;
        let prior = self.read_only.get();
        *self.follow.borrow_mut() = Some(FollowState {
            mode,
            prior_read_only: prior,
        });
        self.set_read_only(true);
        Ok(())
    }

    pub fn stop_follow(&self) -> bool {
        let Some(state) = self.follow.borrow_mut().take() else {
            return false;
        };
        let stopped = state.mode.stop();
        self.set_read_only(state.prior_read_only);
        stopped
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
        self.encoding
            .borrow()
            .encode_for_save(&text)
            .map_err(|error| error.to_string())
    }

    pub fn legacy_format_for_encoding(&self, encoding: Encoding, text: &str) -> Option<FileFormat> {
        legacy_encoding_from_codec(encoding).map(|legacy| FileFormat {
            encoding: legacy,
            line_ending: LineEnding::detect(text),
        })
    }

    /// Commit metadata after an external save already succeeded. Updates the
    /// file state, encoding, watcher baseline and dirty flag without writing.
    pub fn commit_saved(
        &self,
        path: &Path,
        text: &str,
        encoding: Encoding,
        legacy_format: FileFormat,
        bytes: &[u8],
    ) {
        self.file
            .borrow_mut()
            .adopt_saved(Some(path), text, legacy_format);
        {
            let mut state = self.encoding.borrow_mut();
            *state = DocumentEncoding::new(encoding);
            state.mark_saved();
        }
        self.engine.buffer().set_modified(false);
        let existing_same = self
            .watcher
            .borrow()
            .as_ref()
            .is_some_and(|watcher| watcher.path().as_path() == path);
        if !existing_same {
            *self.watcher.borrow_mut() = Some(FileWatcher::new(path));
        }
        if let Some(watcher) = self.watcher.borrow().as_ref() {
            if !watcher.note_self_save_bytes(bytes) {
                watcher.refresh();
            }
        }
        *self.raw_baseline.borrow_mut() = Some(bytes.to_vec());
        *self.base.borrow_mut() = BaseFingerprint::of(path).ok();
        self.refresh();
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
        self.engine.buffer().set_modified(false);
        if let Some(path) = path.as_deref() {
            if let Some(watcher) = self.watcher.borrow().as_ref() {
                watcher.set_path(path);
                watcher.refresh();
            } else {
                *self.watcher.borrow_mut() = Some(FileWatcher::new(path));
            }
            *self.raw_baseline.borrow_mut() = Some(bytes.to_vec());
            *self.base.borrow_mut() = BaseFingerprint::of(path).ok();
        }
        self.refresh();
    }

    /// Adopt a disk version that was already loaded into the engine by the
    /// conflict manager (automatic clean reload, followed rename, or explicit
    /// Reload from Disk). No file is written.
    pub fn adopt_disk_version(&self, path: &Path, text: &str, format: FileFormat) {
        let legacy = codec_encoding_from_legacy(format.encoding);
        self.file.borrow_mut().adopt_saved(Some(path), text, format);
        *self.encoding.borrow_mut() = DocumentEncoding::new(legacy);
        self.engine.buffer().set_modified(false);
        let same_path = self
            .watcher
            .borrow()
            .as_ref()
            .is_some_and(|watcher| watcher.path().as_path() == path);
        if !same_path {
            *self.watcher.borrow_mut() = Some(FileWatcher::new(path));
        } else if let Some(watcher) = self.watcher.borrow().as_ref() {
            watcher.set_path(path);
            watcher.refresh();
        }
        *self.raw_baseline.borrow_mut() = read_exact(path).ok();
        *self.base.borrow_mut() = BaseFingerprint::of(path).ok();
        self.refresh();
    }

    pub fn refresh_watcher(&self) {
        if let Some(watcher) = self.watcher.borrow().as_ref() {
            watcher.refresh();
        }
        if let Some(path) = self.path() {
            *self.raw_baseline.borrow_mut() = read_exact(&path).ok();
            *self.base.borrow_mut() = BaseFingerprint::of(&path).ok();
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

type Listener = Rc<dyn Fn()>;
type CloseListener = Rc<dyn Fn(&Tab)>;

pub struct TabHost {
    notebook: gtk::Notebook,
    tabs: RefCell<Vec<Rc<Tab>>>,
    untitled: Cell<u32>,
    next_key: Cell<u64>,
    listener: RefCell<Option<Listener>>,
    close_listener: RefCell<Option<CloseListener>>,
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
        let host = Rc::new(Self {
            notebook,
            tabs: RefCell::default(),
            untitled: Cell::new(0),
            next_key: Cell::new(0),
            listener: RefCell::default(),
            close_listener: RefCell::default(),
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

    fn notify(&self) {
        let listener = self.listener.borrow().clone();
        if let Some(listener) = listener {
            listener();
        }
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

    /// Add a blank, editable, untitled document and make it current.
    pub fn add_untitled(self: &Rc<Self>) -> Rc<Tab> {
        let n = self.untitled.get() + 1;
        self.untitled.set(n);
        self.add_untitled_with_name(format!("Untitled {n}"))
    }

    /// Append an untitled tab with an explicit name (used by session restore).
    pub fn add_untitled_with_name(self: &Rc<Self>, untitled_name: String) -> Rc<Tab> {
        if let Some(number) = untitled_name
            .strip_prefix("Untitled ")
            .and_then(|name| name.parse::<u32>().ok())
        {
            self.untitled.set(self.untitled.get().max(number));
        }
        let engine = SourceEngine::new();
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
            read_only: Cell::new(false),
            language_override: RefCell::new(None),
            watcher: RefCell::default(),
            raw_baseline: RefCell::default(),
            draft_id: Cell::new(None),
            base: RefCell::default(),
            split: RefCell::default(),
            follow: RefCell::default(),
            primary_released: Cell::new(false),
            selection: RefCell::default(),
            search_marks: RefCell::default(),
        });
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
        self.tabs.borrow_mut().push(tab.clone());
        let index = self.notebook.append_page(&tab.page, Some(&tab.label));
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
        if let Some(index) = self.notebook.page_num(&tab.page) {
            self.notebook.remove_page(Some(index));
        }
        self.tabs.borrow_mut().retain(|t| t.id() != id);
        if self.is_empty() {
            self.add_untitled();
        }
        self.notify();
        true
    }
}
