//! GTK read-only virtualized large-file viewer (T089).
//!
//! The widget contains two plain `GtkTextView`s: a line-number column and the
//! visible text. Only the current visible lines (never the whole file) are
//! placed in their buffers. A virtual `GtkScrollbar` maps the first visible
//! line over the indexed line count, and PageUp/PageDown/Up/Down keys move the
//! virtual viewport, as does the mouse wheel. The rendered lines sit in a
//! clipping `GtkScrolledWindow` (vertical policy `External`) so their height is
//! never imposed on the toplevel window: opening a large file keeps the
//! window's size. All GTK work runs on the main thread; background indexing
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

/// Background indexing lifecycle reported to an observer installed with
/// [`LargeFileViewer::set_indexing_observer`]. Always delivered on the GTK
/// main thread, with no viewer borrow held, so observers may query the
/// viewer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexingEvent {
    /// The bounded indexing timer started.
    Started(rustpad_storage::line_index::IndexProgress),
    /// One bounded indexing tick advanced.
    Progress(rustpad_storage::line_index::IndexProgress),
    /// The timer stopped: indexing completed, failed, the viewer was hidden
    /// or indexing was cancelled with [`LargeFileViewer::cancel_indexing`].
    Stopped(rustpad_storage::line_index::IndexProgress),
}

type IndexingObserver = Rc<dyn Fn(IndexingEvent)>;

/// Viewport lines moved per discrete wheel step.
const WHEEL_LINES_PER_STEP: f64 = 3.0;

struct ViewerInner {
    document: RefCell<LargeFileDocument>,
    root: gtk::Box,
    number_view: gtk::TextView,
    text_view: gtk::TextView,
    /// Clips the rendered viewport to the allocated height (see `open`).
    text_scroller: gtk::ScrolledWindow,
    /// Fractional wheel/touchpad lines not yet applied to the viewport.
    wheel_remainder: Cell<f64>,
    adjustment: gtk::Adjustment,
    scrollbar: gtk::Scrollbar,
    status: gtk::Label,
    updating: Cell<bool>,
    primary_content: Rc<RefCell<Option<gtk::gdk::ContentProvider>>>,
    index_timer: RefCell<Option<glib::SourceId>>,
    /// Set by an explicit Cancel: background indexing does not restart on
    /// map/refresh until the user navigates or calls `resume_indexing`.
    index_paused: Cell<bool>,
    index_observer: RefCell<Option<IndexingObserver>>,
    display: RefCell<DisplayMap>,
    last_render: RefCell<Option<ViewportSnapshot>>,
    last_error: RefCell<Option<String>>,
}

#[derive(Clone, Debug, Default)]
struct DisplayMap {
    lines: Vec<RenderedLine>,
    text: String,
}

/// GTK text buffers reject text containing U+0000 (its UTF-8 validation
/// fails with an explicit length and nothing is inserted), so a NUL byte in
/// the file is painted as U+2400 SYMBOL FOR NULL. Only the painted text is
/// substituted: rendered lines, selections, search hits and copies keep the
/// original bytes and offsets.
const NUL_DISPLAY: char = '\u{2400}';
const CLIPBOARD_UTF8_MIME: &str = "text/plain;charset=utf-8";

/// Display bytes painted for one source byte of `line`.
fn display_width_of(byte: u8) -> usize {
    if byte == 0 {
        NUL_DISPLAY.len_utf8()
    } else {
        1
    }
}

/// Byte length of `text` once NUL bytes are substituted for display.
fn display_len(text: &str) -> usize {
    text.bytes().map(display_width_of).sum()
}

/// Display byte offset of source byte `delta` inside one rendered line.
fn source_to_display_delta(text: &str, delta: usize) -> usize {
    let delta = delta.min(text.len());
    text.as_bytes()[..delta]
        .iter()
        .copied()
        .map(display_width_of)
        .sum()
}

/// Source byte offset of display byte `display_delta` inside one rendered
/// line. An offset inside a substituted NUL symbol rounds to the byte after
/// the NUL (GTK only reports character boundaries, so this does not occur in
/// practice).
fn display_to_source_delta(text: &str, display_delta: usize) -> usize {
    let mut display = 0usize;
    for (index, byte) in text.bytes().enumerate() {
        if display >= display_delta {
            return index;
        }
        display += display_width_of(byte);
    }
    text.len()
}

/// Text painted for one rendered line (NUL bytes made visible).
fn push_display_line(out: &mut String, text: &str) {
    if !text.contains('\0') {
        out.push_str(text);
        return;
    }
    out.extend(
        text.chars()
            .map(|ch| if ch == '\0' { NUL_DISPLAY } else { ch }),
    );
}

impl DisplayMap {
    fn from_snapshot(snapshot: &ViewportSnapshot) -> Self {
        let lines: Vec<RenderedLine> = snapshot.visible_lines().to_vec();
        let mut text = String::new();
        for (index, line) in lines.iter().enumerate() {
            if index > 0 {
                text.push('\n');
            }
            push_display_line(&mut text, &line.text);
        }
        Self { lines, text }
    }

    /// Map a display byte offset (including line separators) to an original
    /// file byte offset. The display joins line contents with `\n` and paints
    /// NUL bytes as a 3-byte symbol, so the mapping deliberately uses the
    /// original `RenderedLine` span offsets and never uses the normalized
    /// display text for copied bytes.
    fn byte_to_file_offset(&self, display_offset: usize) -> u64 {
        let Some(last) = self.lines.last() else {
            return 0;
        };
        let mut base = 0usize;
        for (index, line) in self.lines.iter().enumerate() {
            let end = base + display_len(&line.text);
            if display_offset <= end {
                let delta =
                    display_to_source_delta(&line.text, display_offset.saturating_sub(base));
                return line.start.saturating_add(delta as u64);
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
            let display_end = base + display_len(&line.text);
            let line_text_end = line.start.saturating_add(text_len as u64);
            if file_offset <= line.start {
                return base;
            }
            if file_offset <= line_text_end {
                let delta = file_offset.saturating_sub(line.start);
                let delta = usize::try_from(delta).unwrap_or(usize::MAX);
                return base + source_to_display_delta(&line.text, delta);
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
        // The rendered viewport (numbers + text) lives in a scrolled window
        // whose vertical policy is External: the virtual scrollbar drives the
        // viewport, and the rendered lines' height is never propagated as the
        // container's minimum. Without this, the configured viewport lines
        // force the toplevel window to grow when a large file opens.
        let lines = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        lines.set_hexpand(true);
        lines.set_vexpand(true);
        let text_scroller = gtk::ScrolledWindow::new();
        text_scroller.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::External);
        text_scroller.set_propagate_natural_height(false);
        text_scroller.set_hexpand(true);
        text_scroller.set_vexpand(true);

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

        lines.append(&number_view);
        lines.append(&text_view);
        text_scroller.set_child(Some(&lines));
        content.append(&text_scroller);
        content.append(&scrollbar);
        root.append(&content);
        root.append(&status);

        let inner = Rc::new(ViewerInner {
            document: RefCell::new(document),
            root,
            number_view,
            text_view,
            text_scroller,
            wheel_remainder: Cell::new(0.0),
            adjustment,
            scrollbar,
            status,
            updating: Cell::new(false),
            primary_content: Rc::default(),
            index_timer: RefCell::default(),
            index_paused: Cell::new(false),
            index_observer: RefCell::default(),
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

        let weak = Rc::downgrade(&inner);
        inner.root.connect_map(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.start_index_timer();
            }
        });
        let weak = Rc::downgrade(&inner);
        inner.root.connect_unmap(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.stop_index_timer();
            }
        });

        let buffer = inner.text_view.buffer();
        let weak = Rc::downgrade(&inner);
        buffer.connect_mark_set(move |buffer, _, mark| {
            if let Some(inner) = weak.upgrade() {
                if mark == &buffer.get_insert() || mark == &buffer.selection_bound() {
                    inner.sync_selection_from_buffer(buffer);
                }
            }
        });
        // The text view automatically attaches its buffer to PRIMARY on
        // realize. Publish a snapshot of the visible selection instead, so
        // another widget taking PRIMARY cannot move the viewer's text marks.
        let focus_handler = Rc::new(RefCell::new(None));
        let focus_handler_for_realize = focus_handler.clone();
        let detached = Rc::new(Cell::new(false));
        let detached_on_realize = detached.clone();
        let weak = Rc::downgrade(&inner);
        inner.text_view.connect_local("realize", true, move |_| {
            if let Some(inner) = weak.upgrade() {
                let view = &inner.text_view;
                view.buffer()
                    .remove_selection_clipboard(&view.primary_clipboard());
                detached_on_realize.set(true);
                if let Some(window) = inner.text_view.root().and_downcast::<gtk::Window>() {
                    let weak = Rc::downgrade(&inner);
                    let handler = window.connect_notify_local(Some("focus-widget"), move |_, _| {
                        if let Some(inner) = weak.upgrade() {
                            inner.update_primary_selection();
                        }
                    });
                    *focus_handler_for_realize.borrow_mut() = Some((window.downgrade(), handler));
                }
                inner.update_primary_selection();
            }
            None
        });
        let primary_content = inner.primary_content.clone();
        inner.text_view.connect_unrealize(move |view| {
            if let Some((window, handler)) = focus_handler.borrow_mut().take() {
                if let Some(window) = window.upgrade() {
                    window.disconnect(handler);
                }
            }
            let clipboard = view.primary_clipboard();
            let provider = primary_content.borrow_mut().take();
            if let Some(provider) = provider {
                if clipboard.content().as_ref() == Some(&provider) {
                    let _ = clipboard.set_content(None::<&gtk::gdk::ContentProvider>);
                }
            }
            // Balance the attachment GTK removes when unrealizing the view.
            if detached.replace(false) {
                view.buffer().add_selection_clipboard(&clipboard);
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

        // Vertical wheel/touchpad input moves the virtual viewport through the
        // bounded line scroll (never a full-file scan in one event). It runs
        // in the capture phase so the clipping scrolled window never scrolls
        // the rendered buffer away from the viewport's first line; horizontal
        // scrolling still reaches the scrolled window.
        let wheel = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
        wheel.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(&inner);
        wheel.connect_scroll(move |_, _dx, dy| {
            let Some(inner) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            inner.on_wheel(dy);
            glib::Propagation::Stop
        });
        inner.text_scroller.add_controller(wheel);
        let weak = Rc::downgrade(&inner);
        inner
            .text_scroller
            .vadjustment()
            .connect_page_size_notify(move |_| {
                let weak = weak.clone();
                glib::idle_add_local_once(move || {
                    if let Some(inner) = weak.upgrade() {
                        inner.update_scrollbar_page_size();
                    }
                });
            });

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

    /// Source revision the open descriptor and index belong to. Callers that
    /// retain derived results (for example large-file search hits) compare
    /// against this before reusing them.
    pub fn source_version(&self) -> rustpad_storage::windows::SourceVersion {
        self.inner.document.borrow().source_version().clone()
    }

    /// File length of the opened source version in original bytes.
    pub fn file_len(&self) -> u64 {
        self.inner.document.borrow().file_len()
    }

    /// Requested top line of the viewport (zero-based). While a bounded
    /// scroll waits for indexing this is the pending target, not the line
    /// currently painted; see [`Self::rendered_first_line`].
    pub fn first_line(&self) -> u64 {
        self.inner.document.borrow().first_line()
    }

    /// Top line of the viewport currently painted in the GTK buffer.
    pub fn rendered_first_line(&self) -> Option<u64> {
        self.inner
            .last_render
            .borrow()
            .as_ref()
            .map(|snapshot| snapshot.first_line)
    }

    /// True while a bounded scroll/jump target is waiting for incremental
    /// indexing to reach it.
    pub fn has_pending_scroll(&self) -> bool {
        self.inner.has_pending_scroll()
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
    /// A reopened file that needs bounded indexing is normal progress, not a
    /// reload failure; actual errors (missing/changed/invalid source) are
    /// still returned and recorded.
    pub fn reopen(&self) -> Result<(), LargeViewError> {
        self.inner.index_paused.set(false);
        let result = {
            let mut document = self.inner.document.borrow_mut();
            match document.reopen() {
                Ok(_) => document.render_viewport(),
                Err(error) => Err(error),
            }
        };
        match result {
            Err(error) if error.is_index_incomplete() => {
                // The reopened file needs bounded indexing before its first
                // viewport is ready; clear the previous file's viewport so it
                // is never shown as if it belonged to the reloaded file.
                self.inner.clear_rendered_viewport();
                self.inner.last_error.borrow_mut().take();
                self.inner.update_status();
                self.inner.start_index_timer();
                Ok(())
            }
            other => self.inner.handle_render_result(other),
        }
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

    /// True while the bounded background indexing timer is running.
    pub fn is_indexing(&self) -> bool {
        self.inner.index_timer.borrow().is_some()
    }

    /// True after [`Self::cancel_indexing`] until navigation or
    /// [`Self::resume_indexing`] restarts indexing.
    pub fn is_indexing_paused(&self) -> bool {
        self.inner.index_paused.get()
    }

    /// Stop background indexing (the shared Cancel button). Indexed
    /// progress is kept; the timer does not restart when the viewer is
    /// re-shown. Explicit navigation (scrolling, Go to Line, search jumps)
    /// or [`Self::resume_indexing`] continues from the kept progress.
    /// Returns true when an indexing timer was actually stopped.
    pub fn cancel_indexing(&self) -> bool {
        let incomplete = !self.inner.document.borrow().index_progress().complete;
        if incomplete {
            self.inner.index_paused.set(true);
        }
        let stopped = self.inner.stop_index_timer();
        self.inner.update_status();
        stopped
    }

    /// Continue background indexing after [`Self::cancel_indexing`].
    pub fn resume_indexing(&self) {
        self.inner.index_paused.set(false);
        self.inner.start_index_timer();
        self.inner.update_status();
    }

    /// Observe the background indexing lifecycle (used by the application
    /// to publish indexing through its shared progress/Cancel UI).
    pub fn set_indexing_observer(&self, observer: Option<Rc<dyn Fn(IndexingEvent)>>) {
        *self.inner.index_observer.borrow_mut() = observer;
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
        self.inner.index_paused.set(false);
        let result = self.inner.document.borrow_mut().jump_to_line(line);
        self.inner.handle_render_result(result)
    }

    /// Move the viewport to an already-indexed line using only the bounded
    /// render indexing budget (used by drag scrolling). An explicit
    /// navigation resumes cancelled indexing so the target can be reached.
    pub fn scroll_to_line(&self, line: u64) -> Result<(), LargeViewError> {
        self.inner.index_paused.set(false);
        let result = self.inner.document.borrow_mut().scroll_to_line(line);
        self.inner.handle_render_result(result)
    }

    pub fn scroll_lines(&self, delta: i64) -> Result<(), LargeViewError> {
        self.inner.index_paused.set(false);
        let result = self.inner.document.borrow_mut().scroll_lines(delta);
        self.inner.handle_render_result(result)
    }

    pub fn scroll_pages(&self, pages: i64) -> Result<(), LargeViewError> {
        self.inner.scroll_pages(pages)
    }

    /// Select the whole original-file byte range (read-only; copy stays
    /// bounded by the copy budget).
    pub fn select_all(&self) -> Result<(), LargeViewError> {
        self.inner.select_all()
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
                self.last_error.borrow_mut().take();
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

    /// A bounded scroll moved the requested top line past the painted
    /// viewport (or nothing is painted yet) and is waiting for indexing.
    fn has_pending_scroll(&self) -> bool {
        let requested = self.document.borrow().first_line();
        match self.last_render.borrow().as_ref() {
            Some(snapshot) => snapshot.first_line != requested,
            None => self.last_error.borrow().is_none(),
        }
    }

    fn on_adjustment_value_changed(self: &Rc<Self>, adjustment: &gtk::Adjustment) {
        if self.updating.get() {
            return;
        }
        let line = adjustment.value().max(0.0).round() as u64;
        if line == self.document.borrow().first_line() {
            return;
        }
        self.index_paused.set(false);
        let result = self.document.borrow_mut().scroll_to_line(line);
        let _ = self.handle_render_result(result);
    }

    fn on_key_pressed(
        self: &Rc<Self>,
        keyval: gtk::gdk::Key,
        state: gtk::gdk::ModifierType,
    ) -> glib::Propagation {
        // Never steal keys from a text field (for example a search entry an
        // embedding places inside this container): copy, arrows and paging
        // there belong to the field.
        if self.focus_is_editable() {
            return glib::Propagation::Proceed;
        }
        if state.contains(gtk::gdk::ModifierType::CONTROL_MASK) {
            let key = keyval.to_lower().to_unicode();
            if key == Some('c') {
                // Route through the window's established viewer Copy action
                // when embedded in the app so copy-budget limits are reported
                // in the shell status; standalone viewers still copy directly.
                if self.root.activate_action("win.copy", None).is_err() {
                    let result = self.copy_selection_to_clipboard();
                    if let Err(error) = &result {
                        self.record_error(error);
                    }
                }
                return glib::Propagation::Stop;
            }
            if key == Some('a') {
                // Select the whole original file instead of only the visible
                // GtkTextBuffer prefix. A focused search entry is handled by
                // the earlier editable-focus guard and keeps native editing.
                if self.root.activate_action("win.select-all", None).is_err() {
                    let _ = self.select_all();
                }
                return glib::Propagation::Stop;
            }
        }
        if keyval == gtk::gdk::Key::Page_Up {
            let _ = self.scroll_pages(-1);
            glib::Propagation::Stop
        } else if keyval == gtk::gdk::Key::Page_Down {
            let _ = self.scroll_pages(1);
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

    fn focus_is_editable(&self) -> bool {
        self.root
            .root()
            .and_then(|root| gtk::prelude::RootExt::focus(&root))
            .is_some_and(|widget| widget.dynamic_cast_ref::<gtk::Editable>().is_some())
    }

    /// Apply a vertical wheel delta (in GTK scroll units) to the viewport.
    fn on_wheel(self: &Rc<Self>, dy: f64) {
        if !dy.is_finite() || dy == 0.0 {
            return;
        }
        let total = self.wheel_remainder.get() + dy * WHEEL_LINES_PER_STEP;
        let lines = total.trunc();
        self.wheel_remainder.set(total - lines);
        if lines != 0.0 {
            let _ = self.scroll_by(lines as i64);
        }
    }

    fn page_lines(&self) -> i64 {
        let limit = self.document.borrow().config().viewport_lines as i64;
        let height = self.text_scroller.vadjustment().page_size().floor() as i32;
        // An unallocated viewer still honours the configured model viewport.
        if height <= 0 || !self.text_view.is_mapped() {
            return limit;
        }
        let buffer = self.text_view.buffer();
        let painted_limit = limit.min(i64::from(buffer.line_count())) as i32;
        // GTK briefly reports all the unlaid text as the first row and zero
        // heights for the following rows. Retain the last allocated page while
        // the next image of the viewport is being prepared.
        if buffer
            .iter_at_line(1)
            .is_some_and(|second| self.text_view.line_yrange(&second).1 == 0)
        {
            return (self.adjustment.page_increment() as i64).clamp(1, limit);
        }
        (0..painted_limit)
            .take_while(|&line| {
                buffer.iter_at_line(line).is_some_and(|iter| {
                    let (top, row_height) = self.text_view.line_yrange(&iter);
                    top.saturating_add(row_height) <= height
                })
            })
            .count()
            .max(1) as i64
    }

    fn scroll_pages(self: &Rc<Self>, pages: i64) -> Result<(), LargeViewError> {
        self.scroll_by(self.page_lines().saturating_mul(pages))
    }

    fn update_scrollbar_page_size(&self) {
        let Some(visible_lines) = self
            .last_render
            .borrow()
            .as_ref()
            .map(|snapshot| snapshot.visible_line_count)
        else {
            return;
        };
        let page = (self.page_lines() as usize).min(visible_lines).max(1) as f64;
        let was_updating = self.updating.replace(true);
        self.adjustment.set_page_increment(page);
        self.adjustment.set_page_size(page);
        self.updating.set(was_updating);
    }

    fn scroll_by(self: &Rc<Self>, delta: i64) -> Result<(), LargeViewError> {
        self.index_paused.set(false);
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
        *self.display.borrow_mut() = display;
        *self.last_render.borrow_mut() = Some(snapshot.clone());
        self.update_scrollbar_page_size();
        adjustment.set_value(snapshot.first_line as f64);
        self.last_error.borrow_mut().take();
        self.select_buffer_for_file_selection(selection);
        // The painted viewport always starts at its first line: the clipping
        // scrolled window must not keep an offset from a previous render.
        self.text_scroller.vadjustment().set_value(0.0);
        self.updating.set(false);
        self.update_status();
    }

    fn clear_rendered_viewport(&self) {
        self.updating.set(true);
        self.text_view.buffer().set_text("");
        self.number_view.buffer().set_text("");
        *self.display.borrow_mut() = DisplayMap::default();
        *self.last_render.borrow_mut() = None;
        self.updating.set(false);
        self.update_primary_selection();
    }

    fn select_buffer_for_file_selection(&self, selection: Option<Range<u64>>) {
        let buffer = self.text_view.buffer();
        let Some((start_char, end_char)) =
            selection.and_then(|range| self.display.borrow().file_range_to_chars(&range))
        else {
            buffer.place_cursor(&buffer.start_iter());
            self.update_primary_selection();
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
        self.update_primary_selection();
    }

    fn apply_model_selection(&self) {
        let selection = self.document.borrow().selection();
        self.updating.set(true);
        self.select_buffer_for_file_selection(selection);
        self.updating.set(false);
    }

    fn update_primary_selection(&self) {
        let view = &self.text_view;
        if !view.is_realized() {
            return;
        }
        let buffer = view.buffer();
        let clipboard = view.primary_clipboard();
        if view.is_focus() {
            if let Some((start, end)) = buffer.selection_bounds() {
                let text = buffer.text(&start, &end, true);
                let provider = gtk::gdk::ContentProvider::for_value(&text.to_value());
                if clipboard.set_content(Some(&provider)).is_ok() {
                    *self.primary_content.borrow_mut() = Some(provider);
                }
                return;
            }
        }
        let provider = self.primary_content.borrow_mut().take();
        if let Some(provider) = provider {
            if clipboard.content().as_ref() == Some(&provider) {
                let _ = clipboard.set_content(None::<&gtk::gdk::ContentProvider>);
            }
        }
    }

    fn sync_selection_from_buffer(&self, buffer: &gtk::TextBuffer) {
        if self.updating.get() {
            return;
        }
        let Some((start, end)) = buffer.selection_bounds() else {
            if !self.text_view.is_focus() {
                // An unfocused viewer can have its GTK selection collapsed by
                // clipboard/primary ownership changes or a render of another
                // widget. That is not the user clearing the model selection
                // (used by Find Next/Previous and Copy), so keep and restore it.
                let selection = self.document.borrow().selection();
                if selection.is_some() {
                    self.updating.set(true);
                    self.select_buffer_for_file_selection(selection);
                    self.updating.set(false);
                }
                return;
            }
            self.document.borrow_mut().clear_selection();
            self.update_primary_selection();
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
            Ok(()) => {
                self.update_primary_selection();
                self.update_status();
            }
            Err(error) => self.record_error(&error),
        }
    }

    fn current_selection_text(&self) -> Result<Option<String>, LargeViewError> {
        // The text buffer paints only the visible portion of a selection.
        // Mark changes update the model on ordinary GTK selections.
        self.document.borrow().selection_text()
    }

    fn select_all(&self) -> Result<(), LargeViewError> {
        let len = self.document.borrow().file_len();
        let result = self.document.borrow_mut().select(0..len);
        match result {
            Ok(()) => {
                self.apply_model_selection();
                self.update_status();
                Ok(())
            }
            Err(error) => {
                self.record_error(&error);
                Err(error)
            }
        }
    }

    fn copy_selection_to_clipboard(&self) -> Result<Option<String>, LargeViewError> {
        let text = self.current_selection_text()?;
        if let Some(text) = &text {
            let clipboard = self.text_view.clipboard();
            if text.contains('\0') {
                // A length-aware provider keeps the NUL bytes that GDK's
                // C string text setter would truncate.
                let bytes = glib::Bytes::from(text.as_bytes());
                let provider = gtk::gdk::ContentProvider::for_bytes(CLIPBOARD_UTF8_MIME, &bytes);
                clipboard
                    .set_content(Some(&provider))
                    .map_err(|_| LargeViewError::ClipboardUnavailable)?;
            } else {
                clipboard.set_text(text);
            }
            // A successful copy clears an earlier viewer error.
            self.last_error.borrow_mut().take();
            self.update_status();
        }
        Ok(text)
    }

    fn update_status(&self) {
        let mut text = self.document.borrow().status_text();
        if self.index_paused.get() && !self.document.borrow().index_progress().complete {
            text.push_str(" · indexing cancelled (scroll or Go to Line continues it)");
        }
        if let Some(error) = self.last_error.borrow().as_ref() {
            text.push_str(" · ");
            text.push_str(error);
        }
        self.status.set_text(&text);
    }

    fn record_error(&self, error: &LargeViewError) {
        if error.is_stale() {
            self.document.borrow_mut().clear_selection();
            self.clear_rendered_viewport();
        }
        *self.last_error.borrow_mut() = Some(error.to_string());
        self.update_status();
    }

    fn notify_indexing(&self, event: IndexingEvent) {
        // Clone the observer out first so it can freely call back into the
        // viewer (and even replace the observer).
        let observer = self.index_observer.borrow().clone();
        if let Some(observer) = observer {
            observer(event);
        }
    }

    fn start_index_timer(self: &Rc<Self>) {
        if self.index_paused.get() {
            return;
        }
        if self.document.borrow().index_progress().complete {
            return;
        }
        if self.index_timer.borrow().is_some() {
            return;
        }
        let weak: Weak<ViewerInner> = Rc::downgrade(self);
        let timer = glib::timeout_add_local_full(
            Duration::from_millis(5),
            glib::Priority::LOW,
            move || {
                let Some(inner) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                let flow = inner.index_tick();
                let progress = inner.document.borrow().index_progress();
                if matches!(flow, glib::ControlFlow::Break) {
                    inner.index_timer.borrow_mut().take();
                    inner.notify_indexing(IndexingEvent::Stopped(progress));
                } else {
                    inner.notify_indexing(IndexingEvent::Progress(progress));
                }
                flow
            },
        );
        *self.index_timer.borrow_mut() = Some(timer);
        let progress = self.document.borrow().index_progress();
        self.notify_indexing(IndexingEvent::Started(progress));
    }

    /// One bounded indexing step. `Break` means the timer must stop.
    fn index_tick(&self) -> glib::ControlFlow {
        if self.index_paused.get() || self.document.borrow().index_progress().complete {
            return glib::ControlFlow::Break;
        }
        let step = self.document.borrow().config().index_step_bytes;
        let result = self.document.borrow_mut().index_step(Some(step));
        match result {
            Ok(progress) => {
                if progress.complete {
                    let rendered = self.raw_viewport_result();
                    match rendered {
                        Ok(snapshot) => self.apply_snapshot(&snapshot),
                        Err(error) => {
                            // A pending Go to Line target past EOF restores the
                            // previous location in the model. Repaint that
                            // location, then surface the actual error without
                            // letting apply_snapshot clear it.
                            if !error.is_stale() && !error.is_cancelled() {
                                if let Ok(snapshot) = self.raw_viewport_result() {
                                    self.apply_snapshot(&snapshot);
                                }
                            }
                            self.record_error(&error);
                        }
                    }
                    glib::ControlFlow::Break
                } else if self.has_pending_scroll() {
                    // A bounded scroll/jump into the unindexed area keeps
                    // its requested top line. Retry that render once per
                    // tick (bounded by the render indexing budget) so the
                    // target appears as soon as indexing reaches it,
                    // instead of only after the whole file is indexed.
                    match self.raw_viewport_result() {
                        Ok(snapshot) => {
                            self.apply_snapshot(&snapshot);
                            if snapshot.index.complete {
                                return glib::ControlFlow::Break;
                            }
                            glib::ControlFlow::Continue
                        }
                        Err(error) if error.is_index_incomplete() => {
                            self.update_status();
                            glib::ControlFlow::Continue
                        }
                        Err(error) => {
                            // A pending jump may have hit EOF inside this
                            // bounded render; the model restored the prior
                            // location, so paint it before reporting the error.
                            if !error.is_stale() && !error.is_cancelled() {
                                if let Ok(snapshot) = self.raw_viewport_result() {
                                    self.apply_snapshot(&snapshot);
                                }
                            }
                            self.record_error(&error);
                            glib::ControlFlow::Break
                        }
                    }
                } else {
                    self.update_status();
                    glib::ControlFlow::Continue
                }
            }
            Err(error) => {
                self.record_error(&error);
                glib::ControlFlow::Break
            }
        }
    }

    /// Stop the indexing timer. Returns true when one was running.
    fn stop_index_timer(&self) -> bool {
        let timer = self.index_timer.borrow_mut().take();
        match timer {
            Some(timer) => {
                timer.remove();
                let progress = self.document.borrow().index_progress();
                self.notify_indexing(IndexingEvent::Stopped(progress));
                true
            }
            None => false,
        }
    }
}

impl Drop for ViewerInner {
    fn drop(&mut self) {
        if let Some(timer) = self.index_timer.get_mut().take() {
            timer.remove();
        }
    }
}

#[cfg(test)]
mod tests;
