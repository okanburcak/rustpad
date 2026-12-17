//! GTK read-only virtualized large-file viewer (T089).
//!
//! The widget contains two plain `GtkTextView`s: a line-number column and the
//! visible text. Only the current visible lines (never the whole file) are
//! placed in their buffers. A virtual `GtkScrollbar` maps the first visible
//! line over the indexed line count, and PageUp/PageDown/Up/Down keys move the
//! virtual viewport. All GTK work runs on the main thread; background indexing
//! is advanced in bounded main-loop ticks so no single tick allocates beyond
//! the configured budgets.

use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::Duration;

use gtk::glib;
use gtk::prelude::*;
use rustpad_contracts::{byte_to_char, char_to_byte};

use super::{
    LargeFileDocument, LargeViewConfig, LargeViewError, LargeViewStatus, RenderedLine,
    ViewportSnapshot,
};

/// Read-only virtualized GTK viewer for one large file.
#[derive(Clone)]
pub struct LargeFileViewer {
    inner: Rc<ViewerInner>,
}

struct ViewerInner {
    document: RefCell<LargeFileDocument>,
    root: gtk::Box,
    number_view: gtk::TextView,
    text_view: gtk::TextView,
    adjustment: gtk::Adjustment,
    scrollbar: gtk::Scrollbar,
    status: gtk::Label,
    updating: Cell<bool>,
    timer_active: Cell<bool>,
    display: RefCell<DisplayMap>,
    last_render: RefCell<Option<ViewportSnapshot>>,
    last_error: RefCell<Option<String>>,
}

#[derive(Clone, Debug, Default)]
struct DisplayMap {
    lines: Vec<RenderedLine>,
    text: String,
}

impl DisplayMap {
    fn from_snapshot(snapshot: &ViewportSnapshot) -> Self {
        let lines: Vec<RenderedLine> = snapshot.visible_lines().to_vec();
        let mut text = String::new();
        for (index, line) in lines.iter().enumerate() {
            if index > 0 {
                text.push('\n');
            }
            text.push_str(&line.text);
        }
        Self { lines, text }
    }

    /// Map a display byte offset (including line separators) to an original
    /// file byte offset. The display joins line contents with `\n`, so the
    /// mapping deliberately uses the original `RenderedLine` span offsets and
    /// never uses the normalized display terminator for copied bytes.
    fn byte_to_file_offset(&self, display_offset: usize) -> u64 {
        let Some(last) = self.lines.last() else {
            return 0;
        };
        let mut base = 0usize;
        for (index, line) in self.lines.iter().enumerate() {
            let end = base + line.text.len();
            if display_offset < end {
                let delta = display_offset.saturating_sub(base).min(line.text.len());
                return line.start.saturating_add(delta as u64);
            }
            if display_offset == end {
                return line.start.saturating_add(line.text.len() as u64);
            }
            if index + 1 < self.lines.len() {
                base = end + 1;
            } else {
                return line.start.saturating_add(line.text.len() as u64);
            }
        }
        last.start.saturating_add(last.text.len() as u64)
    }

    fn file_offset_to_display_byte(&self, file_offset: u64) -> usize {
        let mut base = 0usize;
        let mut last_end = 0usize;
        for (index, line) in self.lines.iter().enumerate() {
            let text_len = line.text.len();
            let display_end = base + text_len;
            let line_text_end = line.start.saturating_add(text_len as u64);
            if file_offset <= line.start {
                return base;
            }
            if file_offset <= line_text_end {
                let delta = file_offset.saturating_sub(line.start);
                return base + (delta as usize).min(text_len);
            }
            last_end = display_end;
            if index + 1 < self.lines.len() {
                base = display_end + 1;
            } else {
                return last_end;
            }
        }
        last_end
    }

    fn char_range_to_file(&self, start_char: usize, end_char: usize) -> Option<(u64, u64)> {
        let start_byte = char_to_byte(&self.text, start_char)?;
        let end_byte = char_to_byte(&self.text, end_char)?;
        let (lo, hi) = if start_byte <= end_byte {
            (start_byte, end_byte)
        } else {
            (end_byte, start_byte)
        };
        let a = self.byte_to_file_offset(lo);
        let b = self.byte_to_file_offset(hi);
        if a <= b {
            Some((a, b))
        } else {
            Some((b, a))
        }
    }

    fn file_range_to_chars(&self, range: &Range<u64>) -> Option<(usize, usize)> {
        let first = self.lines.first()?;
        let last = self.lines.last()?;
        if range.end <= first.start || range.start >= last.end {
            return None;
        }
        let start_byte = self.file_offset_to_display_byte(range.start);
        let end_byte = self.file_offset_to_display_byte(range.end);
        let start_char = byte_to_char(&self.text, start_byte)?;
        let end_char = byte_to_char(&self.text, end_byte)?;
        let (lo, hi) = if start_char <= end_char {
            (start_char, end_char)
        } else {
            (end_char, start_char)
        };
        Some((lo, hi))
    }
}

fn line_number_text(first_line: u64, count: usize, total_lines: Option<u64>) -> String {
    if count == 0 {
        return String::new();
    }
    let last_number = first_line.saturating_add(count as u64).max(1);
    let width = total_lines
        .unwrap_or(last_number)
        .max(last_number)
        .to_string()
        .len();
    let mut text = String::new();
    for index in 0..count {
        if index > 0 {
            text.push('\n');
        }
        let number = first_line.saturating_add(index as u64).saturating_add(1);
        let _ = std::fmt::Write::write_fmt(&mut text, format_args!("{number:>width$}"));
    }
    text
}

impl LargeFileViewer {
    /// Open `path` in a virtualized read-only GTK viewer with default budgets.
    /// Must be called on the GTK main thread.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, LargeViewError> {
        Self::open_with_config(path, LargeViewConfig::default())
    }

    /// Open `path` with explicit visible resource budgets. Must be called on
    /// the GTK main thread.
    pub fn open_with_config(
        path: impl AsRef<Path>,
        config: LargeViewConfig,
    ) -> Result<Self, LargeViewError> {
        let document = LargeFileDocument::open(path, config)?;
        let viewport_lines = document.config().viewport_lines as f64;

        let root = gtk::Box::new(gtk::Orientation::Vertical, 2);
        root.set_hexpand(true);
        root.set_vexpand(true);
        let content = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        content.set_hexpand(true);
        content.set_vexpand(true);

        let number_view = gtk::TextView::new();
        number_view.set_monospace(true);
        number_view.set_editable(false);
        number_view.set_cursor_visible(false);
        number_view.set_wrap_mode(gtk::WrapMode::None);
        number_view.set_accepts_tab(false);
        number_view.set_can_focus(false);
        number_view.set_valign(gtk::Align::Start);

        let text_view = gtk::TextView::new();
        text_view.set_monospace(true);
        text_view.set_editable(false);
        text_view.set_cursor_visible(true);
        text_view.set_wrap_mode(gtk::WrapMode::None);
        text_view.set_accepts_tab(false);
        text_view.set_hexpand(true);
        text_view.set_vexpand(true);

        let adjustment = gtk::Adjustment::new(
            0.0,
            0.0,
            1.0,
            1.0,
            viewport_lines.max(1.0),
            viewport_lines.max(1.0),
        );
        let scrollbar = gtk::Scrollbar::new(gtk::Orientation::Vertical, Some(&adjustment));
        scrollbar.set_valign(gtk::Align::Fill);

        let status = gtk::Label::new(None);
        status.set_xalign(0.0);
        status.set_wrap(true);
        status.set_hexpand(true);

        content.append(&number_view);
        content.append(&text_view);
        content.append(&scrollbar);
        root.append(&content);
        root.append(&status);

        let inner = Rc::new(ViewerInner {
            document: RefCell::new(document),
            root,
            number_view,
            text_view,
            adjustment,
            scrollbar,
            status,
            updating: Cell::new(false),
            timer_active: Cell::new(false),
            display: RefCell::default(),
            last_render: RefCell::default(),
            last_error: RefCell::default(),
        });

        let weak = Rc::downgrade(&inner);
        inner.adjustment.connect_value_changed(move |adjustment| {
            if let Some(inner) = weak.upgrade() {
                inner.on_adjustment_value_changed(adjustment);
            }
        });

        let buffer = inner.text_view.buffer();
        let weak = Rc::downgrade(&inner);
        buffer.connect_mark_set(move |buffer, _, _| {
            if let Some(inner) = weak.upgrade() {
                inner.sync_selection_from_buffer(buffer);
            }
        });

        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(&inner);
        keys.connect_key_pressed(move |_, keyval, _, state| {
            let Some(inner) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            inner.on_key_pressed(keyval, state)
        });
        inner.root.add_controller(keys);

        match inner.render_current() {
            Ok(_) => {}
            Err(error) if error.is_index_incomplete() => {
                inner.update_status();
                inner.start_index_timer();
            }
            Err(error) => return Err(error),
        }
        Ok(Self { inner })
    }

    /// Root container to embed in a tab or pane.
    pub fn container(&self) -> &gtk::Box {
        &self.inner.root
    }

    pub fn text_view(&self) -> &gtk::TextView {
        &self.inner.text_view
    }

    pub fn number_view(&self) -> &gtk::TextView {
        &self.inner.number_view
    }

    pub fn scrollbar(&self) -> &gtk::Scrollbar {
        &self.inner.scrollbar
    }

    pub fn status_label(&self) -> &gtk::Label {
        &self.inner.status
    }

    pub fn path(&self) -> PathBuf {
        self.inner.document.borrow().path().to_path_buf()
    }

    pub fn config(&self) -> LargeViewConfig {
        *self.inner.document.borrow().config()
    }

    /// Give keyboard focus to the read-only text area (Copy and scroll keys).
    pub fn focus(&self) {
        let _ = self.inner.text_view.grab_focus();
    }

    /// The large-file viewer is always read-only.
    pub fn is_read_only(&self) -> bool {
        true
    }

    pub fn read_only_status(&self) -> String {
        self.inner.document.borrow().read_only_status()
    }

    /// Large views are never stored as full recovery-journal drafts.
    pub fn journal_text(&self) -> Option<String> {
        self.inner.document.borrow().journal_text()
    }

    pub fn verify_unchanged(&self) -> Result<(), LargeViewError> {
        let result = self.inner.document.borrow().verify_unchanged();
        if let Err(error) = &result {
            self.inner.record_error(error);
        }
        result
    }

    /// Reopen the current path after an approved reload and re-render.
    pub fn reopen(&self) -> Result<(), LargeViewError> {
        let result = {
            let mut document = self.inner.document.borrow_mut();
            match document.reopen() {
                Ok(_) => document.render_viewport(),
                Err(error) => Err(error),
            }
        };
        self.inner.handle_render_result(result)
    }

    pub fn status(&self) -> LargeViewStatus {
        self.inner.document.borrow().status()
    }

    pub fn status_text(&self) -> String {
        self.inner.status.text().to_string()
    }

    pub fn budget_text(&self) -> String {
        self.inner.document.borrow().budget().summary()
    }

    pub fn index_progress(&self) -> rustpad_storage::line_index::IndexProgress {
        self.inner.document.borrow().index_progress()
    }

    pub fn index_memory_bytes(&self) -> usize {
        self.inner.document.borrow().index_memory_bytes()
    }

    pub fn peak_index_memory_bytes(&self) -> usize {
        self.inner.document.borrow().peak_index_memory_bytes()
    }

    pub fn viewport_snapshot(&self) -> Option<ViewportSnapshot> {
        self.inner.last_render.borrow().clone()
    }

    /// Text currently placed in the visible GTK buffer. This is only the
    /// visible viewport, never the complete file.
    pub fn displayed_text(&self) -> String {
        let buffer = self.inner.text_view.buffer();
        buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), true)
            .to_string()
    }

    pub fn displayed_line_numbers(&self) -> String {
        let buffer = self.inner.number_view.buffer();
        buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), true)
            .to_string()
    }

    /// Number of characters currently held by the visible GTK text buffer.
    pub fn displayed_buffer_char_count(&self) -> usize {
        usize::try_from(self.inner.text_view.buffer().char_count()).unwrap_or(0)
    }

    /// Re-render the current viewport, rejecting a stale source version.
    pub fn refresh(&self) -> Result<(), LargeViewError> {
        let result = self.inner.document.borrow_mut().render_viewport();
        self.inner.handle_render_result(result)
    }

    /// Advance indexing by at most `max_bytes` (or the configured step) and
    /// update status; when indexing reaches EOF the current viewport is
    /// re-rendered so the virtual scrollbar gains the real line count.
    pub fn index_step(
        &self,
        max_bytes: Option<u64>,
    ) -> Result<rustpad_storage::line_index::IndexProgress, LargeViewError> {
        let result = self.inner.document.borrow_mut().index_step(max_bytes);
        match result {
            Ok(progress) => {
                if progress.complete {
                    let rendered = self.inner.document.borrow_mut().render_viewport();
                    self.inner.handle_render_result(rendered)?;
                } else {
                    self.inner.update_status();
                }
                Ok(progress)
            }
            Err(error) => {
                self.inner.record_error(&error);
                Err(error)
            }
        }
    }

    /// Index the complete file (bounded reads) and re-render.
    pub fn index_all(&self) -> Result<rustpad_storage::line_index::IndexProgress, LargeViewError> {
        let result = {
            let mut document = self.inner.document.borrow_mut();
            let mut cancelled = || false;
            document.index_to_eof_cancellable(&mut cancelled)
        };
        match result {
            Ok(progress) => {
                let rendered = self.inner.document.borrow_mut().render_viewport();
                self.inner.handle_render_result(rendered)?;
                Ok(progress)
            }
            Err(error) => {
                self.inner.record_error(&error);
                Err(error)
            }
        }
    }

    /// Jump to a zero-based line anywhere in the file (indexing it with
    /// bounded reads when needed) and show that line at the viewport top.
    pub fn jump_to_line(&self, line: u64) -> Result<(), LargeViewError> {
        let result = self.inner.document.borrow_mut().jump_to_line(line);
        self.inner.handle_render_result(result)
    }

    /// Move the viewport to an already-indexed line using only the bounded
    /// render indexing budget (used by drag scrolling).
    pub fn scroll_to_line(&self, line: u64) -> Result<(), LargeViewError> {
        let result = self.inner.document.borrow_mut().scroll_to_line(line);
        self.inner.handle_render_result(result)
    }

    pub fn scroll_lines(&self, delta: i64) -> Result<(), LargeViewError> {
        let result = self.inner.document.borrow_mut().scroll_lines(delta);
        self.inner.handle_render_result(result)
    }

    pub fn scroll_pages(&self, pages: i64) -> Result<(), LargeViewError> {
        let result = self.inner.document.borrow_mut().scroll_pages(pages);
        self.inner.handle_render_result(result)
    }

    /// Select original-file UTF-8 byte offsets. The selection may extend
    /// outside the visible viewport or across a read-window boundary.
    pub fn select_bytes(&self, range: Range<u64>) -> Result<(), LargeViewError> {
        let result = self.inner.document.borrow_mut().select(range);
        match result {
            Ok(()) => {
                self.inner.apply_model_selection();
                self.inner.update_status();
                Ok(())
            }
            Err(error) => {
                self.inner.record_error(&error);
                Err(error)
            }
        }
    }

    pub fn clear_selection(&self) {
        self.inner.document.borrow_mut().clear_selection();
        self.inner.apply_model_selection();
        self.inner.update_status();
    }

    pub fn selection(&self) -> Option<Range<u64>> {
        self.inner.document.borrow().selection()
    }

    /// Exact text of the current selection in original-file offsets.
    pub fn selection_text(&self) -> Result<Option<String>, LargeViewError> {
        let result = self.inner.current_selection_text();
        if let Err(error) = &result {
            self.inner.record_error(error);
        }
        result
    }

    /// Copy the current selection to the GTK clipboard using original file
    /// bytes from bounded windows. Returns the copied text (if any).
    pub fn copy_selection(&self) -> Result<Option<String>, LargeViewError> {
        let result = self.inner.copy_selection_to_clipboard();
        if let Err(error) = &result {
            self.inner.record_error(error);
        }
        result
    }

    /// Load an arbitrary original-file byte range exactly (bounded by the
    /// viewer copy budget).
    pub fn text_range(&self, start: u64, end: u64) -> Result<String, LargeViewError> {
        let result = self.inner.document.borrow().text_range(start, end);
        if let Err(error) = &result {
            self.inner.record_error(error);
        }
        result
    }
}

impl ViewerInner {
    fn render_current(self: &Rc<Self>) -> Result<ViewportSnapshot, LargeViewError> {
        let result = self.document.borrow_mut().render_viewport();
        match result {
            Ok(snapshot) => {
                self.apply_snapshot(&snapshot);
                if !snapshot.index.complete {
                    self.start_index_timer();
                }
                Ok(snapshot)
            }
            Err(error) => {
                if error.is_index_incomplete() {
                    self.update_status();
                    self.start_index_timer();
                } else {
                    self.record_error(&error);
                }
                Err(error)
            }
        }
    }

    fn handle_render_result(
        self: &Rc<Self>,
        result: Result<ViewportSnapshot, LargeViewError>,
    ) -> Result<(), LargeViewError> {
        match result {
            Ok(snapshot) => {
                self.apply_snapshot(&snapshot);
                if !snapshot.index.complete {
                    self.start_index_timer();
                }
                Ok(())
            }
            Err(error) if error.is_index_incomplete() => {
                self.update_status();
                self.start_index_timer();
                Err(error)
            }
            Err(error) => {
                self.record_error(&error);
                Err(error)
            }
        }
    }

    fn raw_viewport_result(&self) -> Result<ViewportSnapshot, LargeViewError> {
        self.document.borrow_mut().render_viewport()
    }

    fn on_adjustment_value_changed(self: &Rc<Self>, adjustment: &gtk::Adjustment) {
        if self.updating.get() {
            return;
        }
        let line = adjustment.value().max(0.0).round() as u64;
        if line == self.document.borrow().first_line() {
            return;
        }
        let result = self.document.borrow_mut().scroll_to_line(line);
        let _ = self.handle_render_result(result);
    }

    fn on_key_pressed(
        self: &Rc<Self>,
        keyval: gtk::gdk::Key,
        state: gtk::gdk::ModifierType,
    ) -> glib::Propagation {
        if state.contains(gtk::gdk::ModifierType::CONTROL_MASK)
            && keyval.to_lower().to_unicode() == Some('c')
        {
            let _ = self.copy_selection_to_clipboard();
            return glib::Propagation::Stop;
        }
        let page = self.document.borrow().config().viewport_lines as i64;
        if keyval == gtk::gdk::Key::Page_Up {
            let _ = self.scroll_by(-page);
            glib::Propagation::Stop
        } else if keyval == gtk::gdk::Key::Page_Down {
            let _ = self.scroll_by(page);
            glib::Propagation::Stop
        } else if keyval == gtk::gdk::Key::Up {
            let _ = self.scroll_by(-1);
            glib::Propagation::Stop
        } else if keyval == gtk::gdk::Key::Down {
            let _ = self.scroll_by(1);
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    }

    fn scroll_by(self: &Rc<Self>, delta: i64) -> Result<(), LargeViewError> {
        let result = self.document.borrow_mut().scroll_lines(delta);
        self.handle_render_result(result)
    }

    fn apply_snapshot(&self, snapshot: &ViewportSnapshot) {
        let display = DisplayMap::from_snapshot(snapshot);
        let numbers = line_number_text(
            snapshot.first_line,
            display.lines.len(),
            snapshot.total_lines,
        );
        let selection = self.document.borrow().selection();

        self.updating.set(true);
        self.text_view.buffer().set_text(&display.text);
        self.number_view.buffer().set_text(&numbers);
        let viewport = snapshot.visible_line_count.max(1) as f64;
        let upper = snapshot
            .total_lines
            .map(|total| total as f64)
            .unwrap_or_else(|| {
                (snapshot
                    .first_line
                    .saturating_add(snapshot.visible_line_count as u64)
                    .saturating_add(1)) as f64
            })
            .max(1.0);
        let adjustment = &self.adjustment;
        adjustment.set_lower(0.0);
        adjustment.set_upper(upper);
        adjustment.set_step_increment(1.0);
        adjustment.set_page_increment(viewport);
        adjustment.set_page_size(viewport);
        adjustment.set_value(snapshot.first_line as f64);
        *self.display.borrow_mut() = display;
        *self.last_render.borrow_mut() = Some(snapshot.clone());
        self.last_error.borrow_mut().take();
        self.select_buffer_for_file_selection(selection);
        self.updating.set(false);
        self.update_status();
    }

    fn select_buffer_for_file_selection(&self, selection: Option<Range<u64>>) {
        let buffer = self.text_view.buffer();
        let Some(range) = selection else {
            buffer.place_cursor(&buffer.start_iter());
            return;
        };
        let map = {
            let display = self.display.borrow();
            display.file_range_to_chars(&range)
        };
        let Some((start_char, end_char)) = map else {
            buffer.place_cursor(&buffer.start_iter());
            return;
        };
        let start_offset = i32::try_from(start_char).unwrap_or(i32::MAX);
        let end_offset = i32::try_from(end_char).unwrap_or(i32::MAX);
        let start = buffer.iter_at_offset(start_offset);
        let end = buffer.iter_at_offset(end_offset);
        if start_char == end_char {
            buffer.place_cursor(&start);
        } else {
            buffer.select_range(&start, &end);
        }
    }

    fn apply_model_selection(&self) {
        let selection = self.document.borrow().selection();
        self.updating.set(true);
        self.select_buffer_for_file_selection(selection);
        self.updating.set(false);
    }

    fn sync_selection_from_buffer(&self, buffer: &gtk::TextBuffer) {
        if self.updating.get() {
            return;
        }
        let Some((start, end)) = buffer.selection_bounds() else {
            self.document.borrow_mut().clear_selection();
            self.update_status();
            return;
        };
        let start_char = usize::try_from(start.offset()).unwrap_or(0);
        let end_char = usize::try_from(end.offset()).unwrap_or(0);
        let range = {
            let display = self.display.borrow();
            display.char_range_to_file(start_char, end_char)
        };
        let Some((start, end)) = range else {
            return;
        };
        let result = if start == end {
            self.document.borrow_mut().clear_selection();
            Ok(())
        } else {
            self.document.borrow_mut().select(start..end)
        };
        match result {
            Ok(()) => self.update_status(),
            Err(error) => self.record_error(&error),
        }
    }

    fn current_selection_text(&self) -> Result<Option<String>, LargeViewError> {
        // The text buffer paints only the visible portion of a selection.
        // Mark changes update the model on ordinary GTK selections.
        self.document.borrow().selection_text()
    }

    fn copy_selection_to_clipboard(&self) -> Result<Option<String>, LargeViewError> {
        let text = self.current_selection_text()?;
        if let Some(text) = &text {
            self.text_view.clipboard().set_text(text);
            self.update_status();
        }
        Ok(text)
    }

    fn update_status(&self) {
        let mut text = self.document.borrow().status_text();
        if let Some(error) = self.last_error.borrow().as_ref() {
            text.push_str(" · ");
            text.push_str(error);
        }
        self.status.set_text(&text);
    }

    fn record_error(&self, error: &LargeViewError) {
        if error.is_stale() {
            self.document.borrow_mut().clear_selection();
            self.updating.set(true);
            self.text_view.buffer().set_text("");
            self.number_view.buffer().set_text("");
            *self.display.borrow_mut() = DisplayMap::default();
            *self.last_render.borrow_mut() = None;
            self.updating.set(false);
        }
        *self.last_error.borrow_mut() = Some(error.to_string());
        self.update_status();
    }

    fn start_index_timer(self: &Rc<Self>) {
        if self.document.borrow().index_progress().complete {
            return;
        }
        if self.timer_active.replace(true) {
            return;
        }
        let weak: Weak<ViewerInner> = Rc::downgrade(self);
        let _ = glib::timeout_add_local(Duration::from_millis(5), move || {
            let Some(inner) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if inner.document.borrow().index_progress().complete {
                inner.timer_active.set(false);
                return glib::ControlFlow::Break;
            }
            let step = inner.document.borrow().config().index_step_bytes;
            let result = inner.document.borrow_mut().index_step(Some(step));
            match result {
                Ok(progress) => {
                    if progress.complete {
                        inner.timer_active.set(false);
                        let rendered = inner.raw_viewport_result();
                        match rendered {
                            Ok(snapshot) => inner.apply_snapshot(&snapshot),
                            Err(error) => inner.record_error(&error),
                        }
                        glib::ControlFlow::Break
                    } else {
                        inner.update_status();
                        glib::ControlFlow::Continue
                    }
                }
                Err(error) => {
                    inner.timer_active.set(false);
                    inner.record_error(&error);
                    glib::ControlFlow::Break
                }
            }
        });
    }
}

#[cfg(test)]
mod tests;
