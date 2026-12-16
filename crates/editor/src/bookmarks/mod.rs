//! Per-document line bookmarks.
//!
//! Each buffer gets a [`BookmarkController`] that stores stable logical line
//! numbers.  The controller provides toggle, clear, next/previous navigation,
//! and an API for search-created marks.  Insertions and deletions above a
//! bookmark shift it automatically so navigation reaches the correct logical
//! line.  Bookmarks wrap around the document and each tab keeps its own set.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::rc::Rc;

use gtk::glib;
use gtk::prelude::*;

// ---------------------------------------------------------------------------
// BookmarkSet – the raw sorted set of marked (0-based) line numbers
// ---------------------------------------------------------------------------

/// Sorted set of 0-based logical line numbers that have bookmarks.
///
/// This is the stable storage.  The caller (or a wrapping adapter) is
/// responsible for calling `adjust_for_insertion` / `adjust_for_deletion` when
/// the document changes above a bookmark so that bookmarks stay on the
/// correct line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BookmarkSet {
    lines: BTreeSet<usize>,
}

impl BookmarkSet {
    pub fn new() -> Self {
        Self::default()
    }

    // -- mutation -----------------------------------------------------------

    /// Toggle a bookmark on `line`.  Returns `true` when the bookmark was
    /// added (was not present), `false` when it was removed.
    pub fn toggle(&mut self, line: usize) -> bool {
        if !self.lines.remove(&line) {
            self.lines.insert(line);
            true
        } else {
            false
        }
    }

    /// Remove all bookmarks.
    pub fn clear(&mut self) {
        self.lines.clear();
    }

    /// Add the given lines as bookmarks (idempotent).
    pub fn add_marks(&mut self, lines: &[usize]) {
        for &line in lines {
            self.lines.insert(line);
        }
    }

    /// Remove the given lines from bookmarks (idempotent).
    pub fn remove_marks(&mut self, lines: &[usize]) {
        for &line in lines {
            self.lines.remove(&line);
        }
    }

    // -- navigation ---------------------------------------------------------

    /// The next bookmarked line strictly after `current`.  Wraps: if no
    /// bookmark is after `current`, returns the first bookmark.
    /// Returns `None` when there are no bookmarks at all.
    pub fn next(&self, current: usize) -> Option<usize> {
        let mut iter = self.lines.range(current + 1..);
        match iter.next() {
            Some(&line) => Some(line),
            None => self.lines.first().copied(),
        }
    }

    /// The previous bookmarked line strictly before `current`.  Wraps: if no
    /// bookmark is before `current`, returns the last bookmark.
    /// Returns `None` when there are no bookmarks at all.
    pub fn previous(&self, current: usize) -> Option<usize> {
        let mut iter = self.lines.range(..current);
        match iter.next_back() {
            Some(&line) => Some(line),
            None => self.lines.last().copied(),
        }
    }

    // -- adjustment ---------------------------------------------------------

    /// Call this when `count` lines were inserted at (before) `line`.
    /// Bookmarks on or after `line` are shifted down by `count`.
    pub fn adjust_for_insertion(&mut self, line: usize, count: usize) {
        if count == 0 {
            return;
        }
        let old = std::mem::take(&mut self.lines);
        self.lines = old
            .into_iter()
            .map(|l| if l >= line { l + count } else { l })
            .collect();
    }

    /// Call this when `count` lines were deleted starting at `line`.
    /// Bookmarks on or after `line + count` are shifted up by `count`.
    /// Bookmarks inside the deleted range are removed.
    pub fn adjust_for_deletion(&mut self, line: usize, count: usize) {
        if count == 0 {
            return;
        }
        let old = std::mem::take(&mut self.lines);
        self.lines = old
            .into_iter()
            .filter_map(|l| {
                if l < line {
                    Some(l)
                } else if l >= line + count {
                    Some(l - count)
                } else {
                    // Inside the deleted range – dropped.
                    None
                }
            })
            .collect();
    }

    // -- query --------------------------------------------------------------

    /// Returns `true` when `line` has a bookmark.
    pub fn has(&self, line: usize) -> bool {
        self.lines.contains(&line)
    }

    /// All bookmarked lines in ascending order.
    pub fn all(&self) -> Vec<usize> {
        self.lines.iter().copied().collect()
    }

    /// Number of bookmarks.
    pub fn len(&self) -> usize {
        self.lines.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }
}

// ---------------------------------------------------------------------------
// BookmarkController – ties a BookmarkSet to a document via SourceEngine
// ---------------------------------------------------------------------------

/// Per-buffer bookmark controller.
///
/// Holds the stable set of bookmarks and provides the toggle / navigate /
/// clear operations.  The caller must notify the controller of buffer changes
/// (insertions and deletions) via `notify_insert` / `notify_delete` so that
/// bookmark line numbers stay in sync with the document.
///
/// The `next` and `previous` methods accept a "current" line and wrap
/// predictably through the bookmark ring.
#[derive(Clone, Debug, Default)]
pub struct BookmarkController {
    marks: BookmarkSet,
}

impl BookmarkController {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a shared reference to the underlying bookmark set (read-only).
    pub fn bookmarks(&self) -> &BookmarkSet {
        &self.marks
    }

    // -- operations ---------------------------------------------------------

    /// Toggle a bookmark on the given 0-based line.  Returns `true` if added.
    pub fn toggle(&mut self, line: usize) -> bool {
        self.marks.toggle(line)
    }

    /// Remove all bookmarks.
    pub fn clear(&mut self) {
        self.marks.clear();
    }

    /// Next bookmark after `current` (0-based).  Wraps from the end to the
    /// first bookmark.  Returns `None` when no bookmarks exist.
    pub fn next(&self, current: usize) -> Option<usize> {
        self.marks.next(current)
    }

    /// Previous bookmark before `current` (0-based).  Wraps from the start to
    /// the last bookmark.  Returns `None` when no bookmarks exist.
    pub fn previous(&self, current: usize) -> Option<usize> {
        self.marks.previous(current)
    }

    // -- search-created marks API -------------------------------------------

    /// Add bookmarks for the given lines (idempotent).
    pub fn add_marks(&mut self, lines: &[usize]) {
        self.marks.add_marks(lines);
    }

    /// Remove bookmarks for the given lines (idempotent).
    pub fn remove_marks(&mut self, lines: &[usize]) {
        self.marks.remove_marks(lines);
    }

    // -- buffer change notification -----------------------------------------

    /// Notify that `count` lines were inserted at (before) line `line`.
    /// Bookmarks on or after `line` are shifted down by `count`.
    pub fn notify_insert(&mut self, line: usize, count: usize) {
        self.marks.adjust_for_insertion(line, count);
    }

    /// Notify that `count` lines were deleted starting at line `line`.
    /// Bookmarks inside the deleted range are removed.  Bookmarks after the
    /// deleted range are shifted up by `count`.
    pub fn notify_delete(&mut self, line: usize, count: usize) {
        self.marks.adjust_for_deletion(line, count);
    }
}

// ---------------------------------------------------------------------------
// LiveBookmarks – keeps a controller in step with a live GtkTextBuffer
// ---------------------------------------------------------------------------

/// Bookmarks attached to one live buffer. Every insertion and deletion —
/// native typing, paste, undo, redo or programmatic edits — reaches the
/// controller through the buffer's `insert-text` / `delete-range` signals
/// (connected before the default handler, so positions are pre-edit).
/// Bookmarks are view metadata: nothing is ever written into the text.
pub struct LiveBookmarks {
    buffer: gtk::TextBuffer,
    /// The live view showing this buffer, when one is attached. Navigation
    /// uses it to reveal the destination line instead of only moving the
    /// insert mark offscreen.
    view: Option<gtk::TextView>,
    controller: Rc<RefCell<BookmarkController>>,
    handlers: Vec<glib::SignalHandlerId>,
}

impl LiveBookmarks {
    /// Attach bookmarks without a view (useful for headless buffer tests).
    pub fn attach(buffer: &impl IsA<gtk::TextBuffer>) -> Self {
        Self::attach_inner(buffer, None)
    }

    /// Attach bookmarks to a buffer and its live text view so `goto_next` and
    /// `goto_previous` scroll the destination into the visible viewport.
    pub fn attach_with_view<V>(buffer: &impl IsA<gtk::TextBuffer>, view: &V) -> Self
    where
        V: IsA<gtk::TextView> + Clone,
    {
        let view: gtk::TextView = view.clone().upcast();
        Self::attach_inner(buffer, Some(view))
    }

    fn attach_inner(buffer: &impl IsA<gtk::TextBuffer>, view: Option<gtk::TextView>) -> Self {
        let buffer: gtk::TextBuffer = buffer.clone().upcast();
        let controller = Rc::new(RefCell::new(BookmarkController::new()));
        let on_insert = {
            let controller = controller.clone();
            buffer.connect_insert_text(move |_, location, text| {
                let added = text.matches('\n').count();
                if added == 0 {
                    return;
                }
                let line = line_of(location);
                // Text inserted at a line start pushes that line down too.
                let first_shifted = if location.starts_line() {
                    line
                } else {
                    line + 1
                };
                controller.borrow_mut().notify_insert(first_shifted, added);
            })
        };
        let on_delete = {
            let controller = controller.clone();
            buffer.connect_delete_range(move |_, start, end| {
                let (start, end) = if start.offset() <= end.offset() {
                    (start, end)
                } else {
                    (end, start)
                };
                let (first, last) = (line_of(start), line_of(end));
                if last == first {
                    return;
                }
                let removed = last - first;
                if start.starts_line() && end.starts_line() {
                    // Whole lines `first..last` disappear.
                    controller.borrow_mut().notify_delete(first, removed);
                } else {
                    // Lines after `first` up to `last` join line `first`.
                    controller.borrow_mut().notify_delete(first + 1, removed);
                }
            })
        };
        Self {
            buffer,
            view,
            controller,
            handlers: vec![on_insert, on_delete],
        }
    }

    /// Read access to the bookmarks.
    pub fn controller(&self) -> std::cell::Ref<'_, BookmarkController> {
        self.controller.borrow()
    }

    /// Toggle a bookmark on the given 0-based line. Returns `true` if added.
    pub fn toggle(&self, line: usize) -> bool {
        self.controller.borrow_mut().toggle(line)
    }

    /// Toggle a bookmark on the caret's line. Returns `true` if added.
    pub fn toggle_at_cursor(&self) -> bool {
        self.toggle(self.cursor_line())
    }

    pub fn clear(&self) {
        self.controller.borrow_mut().clear();
    }

    /// Move the caret to the next bookmark (wrapping). Returns its line.
    pub fn goto_next(&self) -> Option<usize> {
        let target = self.controller.borrow().next(self.cursor_line())?;
        self.place_cursor_on(target);
        Some(target)
    }

    /// Move the caret to the previous bookmark (wrapping). Returns its line.
    pub fn goto_previous(&self) -> Option<usize> {
        let target = self.controller.borrow().previous(self.cursor_line())?;
        self.place_cursor_on(target);
        Some(target)
    }

    fn cursor_line(&self) -> usize {
        line_of(&self.buffer.iter_at_mark(&self.buffer.get_insert()))
    }

    fn place_cursor_on(&self, line: usize) {
        let iter = i32::try_from(line)
            .ok()
            .and_then(|line| self.buffer.iter_at_line(line))
            .unwrap_or_else(|| self.buffer.end_iter());
        self.buffer.place_cursor(&iter);
        if let Some(view) = &self.view {
            // Scroll the destination line into view (centered when possible)
            // so bookmark navigation is visible in long documents.  GTK may
            // defer `scroll_to_mark` until the offscreen target line has been
            // laid out, so also update the vertical adjustment directly from
            // the freshly laid-out line position.  Navigation must leave the
            // viewport at the destination even before the next main-loop pass.
            view.scroll_to_mark(&self.buffer.get_insert(), 0.0, true, 0.0, 0.5);
            reveal_line_synchronously(view, &iter);
        }
    }
}

fn reveal_line_synchronously(view: &gtk::TextView, iter: &gtk::TextIter) {
    let Some(adjustment) = view.vadjustment() else {
        return;
    };
    let (line_y, line_height) = view.line_yrange(iter);
    let page = adjustment.page_size();
    let lower = adjustment.lower();
    let max_value = (adjustment.upper() - page).max(lower);
    if page <= 0.0 || max_value <= lower {
        return;
    }
    // Center the target line vertically when possible, matching the
    // `scroll_to_mark` alignment used above, and clamp to the scroll range.
    let center = line_y as f64 + (line_height as f64) / 2.0;
    let value = (center - page / 2.0).clamp(lower, max_value);
    adjustment.set_value(value);
}

impl Drop for LiveBookmarks {
    fn drop(&mut self) {
        for handler in self.handlers.drain(..) {
            self.buffer.disconnect(handler);
        }
    }
}

fn line_of(iter: &gtk::TextIter) -> usize {
    usize::try_from(iter.line()).unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EditorEngine;

    // -- LiveBookmarks on a real buffer -------------------------------------

    fn buffer_text(buffer: &gtk::TextBuffer) -> String {
        buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), true)
            .to_string()
    }

    #[test]
    fn t031_live_bookmarks_follow_typing_undo_and_redo() {
        crate::gtk_thread::run(|| {
            let engine = crate::SourceEngine::new();
            let source = engine.buffer().clone();
            source.set_text("l0\nl1\nl2\nl3\n");
            let buffer: gtk::TextBuffer = source.clone().upcast();
            let marks = LiveBookmarks::attach(&source);
            assert!(marks.toggle(2));

            // Native-style typing: two lines inserted above the bookmark.
            buffer.begin_user_action();
            buffer.insert(&mut buffer.start_iter(), "x\ny\n");
            buffer.end_user_action();
            assert_eq!(marks.controller().bookmarks().all(), vec![4]);

            // Undo removes them again; redo re-inserts them.
            source.undo();
            assert_eq!(buffer_text(&buffer), "l0\nl1\nl2\nl3\n");
            assert_eq!(marks.controller().bookmarks().all(), vec![2]);
            source.redo();
            assert_eq!(marks.controller().bookmarks().all(), vec![4]);

            // A newline typed mid-line splits it; deleting it joins it back.
            buffer.begin_user_action();
            buffer.insert(&mut buffer.iter_at_offset(1), "\n");
            buffer.end_user_action();
            assert_eq!(marks.controller().bookmarks().all(), vec![5]);
            source.undo();
            assert_eq!(marks.controller().bookmarks().all(), vec![4]);

            // Navigation moves the caret to the bookmarked line, wrapping.
            buffer.place_cursor(&buffer.start_iter());
            assert_eq!(marks.goto_next(), Some(4));
            let caret = buffer.iter_at_mark(&buffer.get_insert());
            assert_eq!(caret.line(), 4);
            assert_eq!(marks.goto_next(), Some(4));
            assert_eq!(marks.goto_previous(), Some(4));

            // Bookmarks never touch the text or the undo history.
            let text = buffer_text(&buffer);
            let undo_available = source.can_undo();
            assert!(!marks.toggle_at_cursor(), "caret line was bookmarked");
            assert!(marks.controller().bookmarks().is_empty());
            assert_eq!(buffer_text(&buffer), text);
            assert_eq!(source.can_undo(), undo_available);

            // Detaching disconnects the signal handlers; later edits are safe.
            drop(marks);
            buffer.begin_user_action();
            buffer.insert(&mut buffer.start_iter(), "z\n");
            buffer.end_user_action();
            assert!(buffer_text(&buffer).starts_with("z\n"));
        });
    }

    #[test]
    fn t036_bookmark_navigation_scrolls_view_to_destination() {
        crate::gtk_thread::run(|| {
            let text = (0..240)
                .map(|i| format!("line {i}"))
                .collect::<Vec<_>>()
                .join("\n");
            let engine = crate::SourceEngine::new();
            engine.load(&text);
            let marks = LiveBookmarks::attach_with_view(engine.buffer(), engine.view());
            assert!(marks.toggle(200));

            let window = gtk::Window::new();
            let scrolled = gtk::ScrolledWindow::new();
            scrolled.set_child(Some(engine.view()));
            window.set_child(Some(&scrolled));
            window.set_default_size(320, 160);
            window.present();
            let context = gtk::glib::MainContext::default();
            for _ in 0..10 {
                for _ in 0..1000 {
                    if !context.iteration(false) {
                        break;
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }

            engine.buffer().place_cursor(&engine.buffer().start_iter());
            let adjustment = engine
                .view()
                .vadjustment()
                .expect("text view inside a scrolled window has a vadjustment");
            assert!(
                adjustment.value().abs() < f64::EPSILON,
                "starts at the top (value {})",
                adjustment.value()
            );
            assert_eq!(marks.goto_next(), Some(200));
            assert_eq!(
                engine
                    .buffer()
                    .iter_at_mark(&engine.buffer().get_insert())
                    .line(),
                200
            );
            assert!(
                adjustment.value() > 0.0,
                "bookmark navigation scrolled the viewport to reveal line 200 (value {})",
                adjustment.value()
            );
            window.destroy();
        });
    }

    // -- BookmarkSet unit tests ---------------------------------------------

    #[test]
    fn t031_empty_set_produces_no_navigation() {
        let set = BookmarkSet::new();
        assert!(set.is_empty());
        assert_eq!(set.len(), 0);
        assert_eq!(set.next(0), None);
        assert_eq!(set.previous(0), None);
        assert_eq!(set.all(), vec![]);
    }

    #[test]
    fn t031_toggle_adds_and_removes() {
        let mut set = BookmarkSet::new();
        // Add
        assert!(set.toggle(3));
        assert!(set.has(3));
        assert!(!set.is_empty());
        assert_eq!(set.len(), 1);
        assert_eq!(set.all(), vec![3]);
        // Remove
        assert!(!set.toggle(3));
        assert!(!set.has(3));
        assert!(set.is_empty());
    }

    #[test]
    fn t031_toggle_maintains_sorted_order() {
        let mut set = BookmarkSet::new();
        set.toggle(7);
        set.toggle(2);
        set.toggle(5);
        assert_eq!(set.all(), vec![2, 5, 7]);
    }

    #[test]
    fn t031_clear_removes_all() {
        let mut set = BookmarkSet::new();
        set.toggle(0);
        set.toggle(10);
        set.toggle(100);
        set.clear();
        assert!(set.is_empty());
        assert_eq!(set.len(), 0);
    }

    #[test]
    fn t031_next_wraps_around() {
        let mut set = BookmarkSet::new();
        set.toggle(2);
        set.toggle(5);
        set.toggle(8);

        // Normal forward
        assert_eq!(set.next(2), Some(5));
        assert_eq!(set.next(5), Some(8));
        // Wrap from last
        assert_eq!(set.next(8), Some(2));
        // Past the end
        assert_eq!(set.next(100), Some(2));
    }

    #[test]
    fn t031_previous_wraps_around() {
        let mut set = BookmarkSet::new();
        set.toggle(2);
        set.toggle(5);
        set.toggle(8);

        // Normal backward
        assert_eq!(set.previous(8), Some(5));
        assert_eq!(set.previous(5), Some(2));
        // Wrap from first
        assert_eq!(set.previous(2), Some(8));
        // Before the start
        assert_eq!(set.previous(0), Some(8));
    }

    #[test]
    fn t031_single_bookmark_next_and_previous_returns_itself() {
        let mut set = BookmarkSet::new();
        set.toggle(4);
        assert_eq!(set.next(4), Some(4)); // wraps to itself
        assert_eq!(set.previous(4), Some(4)); // wraps to itself
    }

    #[test]
    fn t031_adjust_for_insertion_shifts_down() {
        let mut set = BookmarkSet::new();
        set.toggle(3);
        set.toggle(7);
        set.toggle(10);

        // Insert 2 lines at line 5 (before line 5)
        set.adjust_for_insertion(5, 2);
        // 3 is before 5 → stays at 3
        // 7 is on/after 5 → becomes 9
        // 10 is on/after 5 → becomes 12
        assert_eq!(set.all(), vec![3, 9, 12]);
    }

    #[test]
    fn t031_adjust_for_insertion_at_zero() {
        let mut set = BookmarkSet::new();
        set.toggle(0);
        set.toggle(5);
        set.adjust_for_insertion(0, 3);
        assert_eq!(set.all(), vec![3, 8]);
    }

    #[test]
    fn t031_adjust_for_deletion_removes_inside_and_shifts_up() {
        let mut set = BookmarkSet::new();
        set.toggle(2);
        set.toggle(5); // inside deletion
        set.toggle(7); // inside deletion
        set.toggle(10);

        // Delete 3 lines starting at line 5 (lines 5, 6, 7)
        set.adjust_for_deletion(5, 3);
        // 2 is before → stays
        // 5, 7 are inside → removed
        // 10 becomes 7
        assert_eq!(set.all(), vec![2, 7]);
    }

    #[test]
    fn t031_adjust_for_deletion_at_start() {
        let mut set = BookmarkSet::new();
        set.toggle(0);
        set.toggle(1); // inside deletion
        set.toggle(3);
        set.toggle(4);

        // Delete 2 lines starting at 0 (lines 0, 1)
        set.adjust_for_deletion(0, 2);
        // 0 is inside → removed
        // 1 is inside → removed
        // 3 becomes 1
        // 4 becomes 2
        assert_eq!(set.all(), vec![1, 2]);
    }

    #[test]
    fn t031_add_and_remove_marks_api() {
        let mut set = BookmarkSet::new();
        set.add_marks(&[1, 3, 5, 7]);
        assert_eq!(set.all(), vec![1, 3, 5, 7]);
        set.remove_marks(&[3, 7]);
        assert_eq!(set.all(), vec![1, 5]);
        // Idempotent removal
        set.remove_marks(&[3, 7]);
        assert_eq!(set.all(), vec![1, 5]);
        // Idempotent addition
        set.add_marks(&[1, 5]);
        assert_eq!(set.all(), vec![1, 5]);
    }

    // -- BookmarkController integration tests -------------------------------

    #[test]
    fn t031_controller_toggle_and_navigate() {
        let mut ctrl = BookmarkController::new();
        // First toggle adds the bookmark.
        assert!(ctrl.toggle(2));
        assert!(ctrl.bookmarks().has(2));
        assert_eq!(ctrl.bookmarks().all(), vec![2]);

        // Second toggle removes it.
        assert!(!ctrl.toggle(2));
        assert!(!ctrl.bookmarks().has(2));

        // Re-add and add more.
        assert!(ctrl.toggle(2));
        assert!(ctrl.toggle(5));
        assert!(ctrl.toggle(8));
        assert_eq!(ctrl.next(2), Some(5));
        assert_eq!(ctrl.next(5), Some(8));
        assert_eq!(ctrl.next(8), Some(2));

        assert_eq!(ctrl.previous(8), Some(5));
        assert_eq!(ctrl.previous(5), Some(2));
        assert_eq!(ctrl.previous(2), Some(8));

        ctrl.clear();
        assert!(ctrl.bookmarks().is_empty());
    }

    #[test]
    fn t031_controller_notify_insert_shifts_bookmarks() {
        let mut ctrl = BookmarkController::new();
        ctrl.toggle(3);
        ctrl.toggle(7);

        // Insert 2 lines at line 5 (before existing line 7)
        ctrl.notify_insert(5, 2);
        assert_eq!(ctrl.bookmarks().all(), vec![3, 9]);

        // Navigate: from line 3, next should be 9
        assert_eq!(ctrl.next(3), Some(9));
        assert_eq!(ctrl.previous(3), Some(9));
    }

    #[test]
    fn t031_controller_notify_delete_removes_and_shifts() {
        let mut ctrl = BookmarkController::new();
        ctrl.toggle(2);
        ctrl.toggle(5); // will be inside deletion
        ctrl.toggle(8);

        // Delete 2 lines starting at line 5 (lines 5, 6)
        ctrl.notify_delete(5, 2);
        // 2 stays, 5 removed, 8 becomes 6
        assert_eq!(ctrl.bookmarks().all(), vec![2, 6]);

        // Navigation from 2
        assert_eq!(ctrl.next(2), Some(6));
        assert_eq!(ctrl.previous(2), Some(6));
    }

    #[test]
    fn t031_controller_search_api_marks() {
        let mut ctrl = BookmarkController::new();
        ctrl.add_marks(&[0, 4, 9]);
        assert_eq!(ctrl.bookmarks().all(), vec![0, 4, 9]);

        ctrl.remove_marks(&[4]);
        assert_eq!(ctrl.bookmarks().all(), vec![0, 9]);

        // Navigation works with API-created marks
        assert_eq!(ctrl.next(0), Some(9));
        assert_eq!(ctrl.previous(0), Some(9));
    }

    // -- Acceptance: realistic insertion/deletion around bookmarks ----------

    #[test]
    fn t031_insert_lines_above_bookmark() {
        // Scenario: user has bookmarks on lines 3 and 7.
        // They insert 2 lines at line 1 (above both bookmarks).
        let mut ctrl = BookmarkController::new();
        ctrl.toggle(3);
        ctrl.toggle(7);

        ctrl.notify_insert(1, 2);

        // Bookmarks shift down by 2.
        assert_eq!(ctrl.bookmarks().all(), vec![5, 9]);

        // Navigation reaches the correct logical lines.
        assert_eq!(ctrl.next(0), Some(5));
        assert_eq!(ctrl.next(5), Some(9));
        assert_eq!(ctrl.next(9), Some(5)); // wraps

        // Previous also works correctly.
        assert_eq!(ctrl.previous(5), Some(9)); // wraps
        assert_eq!(ctrl.previous(9), Some(5));
    }

    #[test]
    fn t031_delete_lines_above_bookmark() {
        // Scenario: user has bookmarks on lines 5 and 9.
        // They delete 3 lines starting at line 2 (lines 2, 3, 4 – above both).
        let mut ctrl = BookmarkController::new();
        ctrl.toggle(5);
        ctrl.toggle(9);

        ctrl.notify_delete(2, 3);

        // Bookmarks shift up by 3.
        assert_eq!(ctrl.bookmarks().all(), vec![2, 6]);

        // Navigation correct.
        assert_eq!(ctrl.next(0), Some(2));
        assert_eq!(ctrl.next(2), Some(6));
        assert_eq!(ctrl.next(6), Some(2)); // wraps
    }

    #[test]
    fn t031_delete_lines_that_include_a_bookmark() {
        // Scenario: user has bookmarks on lines 2, 5, 8.
        // They delete 3 lines starting at line 4 (lines 4, 5, 6).
        // Bookmark on line 5 is inside the deletion and is removed.
        // Bookmark on line 8 shifts to 5.
        let mut ctrl = BookmarkController::new();
        ctrl.toggle(2);
        ctrl.toggle(5);
        ctrl.toggle(8);

        ctrl.notify_delete(4, 3);

        assert_eq!(ctrl.bookmarks().all(), vec![2, 5]);

        // Navigation wraps correctly with the remaining bookmarks.
        assert_eq!(ctrl.next(2), Some(5));
        assert_eq!(ctrl.next(5), Some(2)); // wraps
        assert_eq!(ctrl.previous(2), Some(5)); // wraps
    }

    #[test]
    fn t031_wrap_navigation_works_predictably() {
        // Bookmarks at lines 1, 4, 7.
        let mut ctrl = BookmarkController::new();
        ctrl.toggle(1);
        ctrl.toggle(4);
        ctrl.toggle(7);

        // Next from various positions
        assert_eq!(ctrl.next(0), Some(1));
        assert_eq!(ctrl.next(1), Some(4));
        assert_eq!(ctrl.next(3), Some(4));
        assert_eq!(ctrl.next(4), Some(7));
        assert_eq!(ctrl.next(6), Some(7));
        assert_eq!(ctrl.next(7), Some(1)); // wrap
        assert_eq!(ctrl.next(8), Some(1)); // wrap from beyond last

        // Previous from various positions
        assert_eq!(ctrl.previous(1), Some(7)); // wrap
        assert_eq!(ctrl.previous(4), Some(1));
        assert_eq!(ctrl.previous(7), Some(4));
        assert_eq!(ctrl.previous(0), Some(7)); // wrap from before first
        assert_eq!(ctrl.previous(100), Some(7));
    }

    #[test]
    fn t031_isolated_tabs_keep_independent_bookmarks() {
        // Simulate two independent tabs/buffers.
        let mut tab_a = BookmarkController::new();
        let mut tab_b = BookmarkController::new();

        tab_a.toggle(1);
        tab_a.toggle(5);

        tab_b.toggle(2);
        tab_b.toggle(3);
        tab_b.toggle(7);

        // Tab A unaffected by B
        assert_eq!(tab_a.bookmarks().all(), vec![1, 5]);
        assert_eq!(tab_a.next(1), Some(5));
        assert_eq!(tab_a.previous(1), Some(5));

        // Tab B unaffected by A
        assert_eq!(tab_b.bookmarks().all(), vec![2, 3, 7]);
        assert_eq!(tab_b.next(2), Some(3));

        // Clear one tab
        tab_a.clear();
        assert!(tab_a.bookmarks().is_empty());
        assert_eq!(tab_b.bookmarks().len(), 3);
    }

    #[test]
    fn t031_insert_delete_around_bookmark_preserves_invariants() {
        // Complex scenario exercising multiple edits.
        let mut ctrl = BookmarkController::new();
        ctrl.toggle(3);
        ctrl.toggle(8);

        // Insert 1 line at line 0
        ctrl.notify_insert(0, 1);
        // Bookmarks: 3→4, 8→9
        assert_eq!(ctrl.bookmarks().all(), vec![4, 9]);

        // Delete 2 lines at line 2 (lines 2, 3) – bookmark at 4 becomes 2
        ctrl.notify_delete(2, 2);
        assert_eq!(ctrl.bookmarks().all(), vec![2, 7]);

        // Insert 3 lines at line 5
        ctrl.notify_insert(5, 3);
        // Bookmark at 7 becomes 10
        assert_eq!(ctrl.bookmarks().all(), vec![2, 10]);

        // Navigation: from 2, next is 10; from 10, next wraps to 2
        assert_eq!(ctrl.next(2), Some(10));
        assert_eq!(ctrl.next(10), Some(2));
        assert_eq!(ctrl.previous(10), Some(2));
        assert_eq!(ctrl.previous(2), Some(10));
    }

    #[test]
    fn t031_empty_controller_notify_noop() {
        let mut ctrl = BookmarkController::new();
        // These should not panic or change anything.
        ctrl.notify_insert(5, 2);
        assert!(ctrl.bookmarks().is_empty());

        ctrl.notify_delete(0, 10);
        assert!(ctrl.bookmarks().is_empty());
    }

    #[test]
    fn t031_add_marks_from_search_works_with_navigation() {
        // Simulate a search creating bookmarks on lines 2, 5, 8.
        let mut ctrl = BookmarkController::new();
        ctrl.add_marks(&[2, 5, 8]);

        assert_eq!(ctrl.bookmarks().all(), vec![2, 5, 8]);
        assert!(ctrl.bookmarks().has(2));
        assert!(ctrl.bookmarks().has(5));
        assert!(ctrl.bookmarks().has(8));

        // Navigation works as expected
        assert_eq!(ctrl.next(2), Some(5));
        assert_eq!(ctrl.previous(8), Some(5));
        assert_eq!(ctrl.next(8), Some(2));

        // search removes some marks
        ctrl.remove_marks(&[5]);
        assert_eq!(ctrl.bookmarks().all(), vec![2, 8]);
        assert_eq!(ctrl.next(2), Some(8));
        assert_eq!(ctrl.next(8), Some(2));
    }

    #[test]
    fn t031_toggle_nonexistent_line_adds_it() {
        let mut set = BookmarkSet::new();
        // Toggling a non-existent line adds it
        assert!(set.toggle(42));
        // Toggling again removes it
        assert!(!set.toggle(42));
        assert!(!set.has(42));
        // Add it back
        assert!(set.toggle(100));
        assert!(set.has(100));
    }

    #[test]
    fn t031_bookmark_set_clone_is_independent() {
        let mut original = BookmarkSet::new();
        original.toggle(1);
        original.toggle(3);

        let mut cloned = original.clone();
        cloned.toggle(5);

        assert_eq!(original.all(), vec![1, 3]);
        assert_eq!(cloned.all(), vec![1, 3, 5]);
    }
}
