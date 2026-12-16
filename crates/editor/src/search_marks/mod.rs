//! Search match highlighting and search-created line bookmarks (T046).
//!
//! The module has two layers:
//!
//! * [`SearchMarks`] is a GTK-independent model over immutable text snapshots.
//!   It runs the shared `rustpad-search` literal or regex matcher for the active
//!   query, stores the resulting half-open UTF-8 byte ranges, and keeps a
//!   separate set of *search bookmarks* (zero-based line numbers).
//! * [`LiveSearchMarks`] attaches that model to a live `GtkTextBuffer` on the
//!   GTK main thread. It paints every match with a dedicated `GtkTextTag`
//!   (visual only: it never changes the text, dirty flag or undo history) and
//!   follows text edits so the overlays always describe the current snapshot.
//!
//! Manual/user bookmarks remain owned by [`crate::bookmarks::LiveBookmarks`].
//! This module never reads or mutates that set: search bookmarks live in their
//! own [`BookmarkSet`], so clearing the query or invoking Clear Search Marks
//! removes search overlays and search bookmarks while leaving user bookmarks
//! untouched.
//!
//! Bookmarking matching lines deduplicates by line: two (or more) matches on
//! the same line produce exactly one search bookmark for that line.
//!
//! The three UI actions exposed by the Find/search integration are described
//! by [`SearchMarkAction`]: Mark All, Bookmark Matching Lines and Clear Search
//! Marks. [`LiveSearchMarks::run_action`] executes them against the live
//! buffer and returns a small typed result that callers can turn into status
//! messages.

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

use gtk::glib;
use gtk::prelude::*;
use rustpad_search::{literal, regex, Cancellation, SearchError, SearchQuery};

use crate::bookmarks::BookmarkSet;

/// Name of the `GtkTextTag` used for search match overlays.
pub const MATCH_TAG_NAME: &str = "rustpad-search-match";

/// Find all matches for `query` in `text` inside `scope`.
///
/// Literal queries use `rustpad_search::literal::find_all`; regex queries use
/// `rustpad_search::regex::find_all` and keep the whole-match range. Returned
/// ranges are sorted, non-overlapping, half-open UTF-8 byte ranges relative to
/// the original `text`.
pub fn find_matches(
    text: &str,
    query: &SearchQuery,
    scope: Range<usize>,
    cancel: &Cancellation,
) -> Result<Vec<Range<usize>>, SearchError> {
    if query.regex {
        Ok(regex::find_all(text, query, scope, cancel)?
            .into_iter()
            .map(|captured| captured.range)
            .collect())
    } else {
        literal::find_all(text, query, scope, cancel)
    }
}

/// [`find_matches`] inside a validated `scope`; an empty scope has no matches.
fn scoped_matches(
    text: &str,
    query: &SearchQuery,
    scope: Range<usize>,
) -> Result<Vec<Range<usize>>, SearchError> {
    if scope.start > scope.end || text.get(scope.clone()).is_none() {
        return Err(SearchError::InvalidScope);
    }
    if scope.is_empty() {
        return Ok(Vec::new());
    }
    find_matches(text, query, scope, &Cancellation::default())
}

/// Zero-based line number containing `offset` in `text`.
///
/// Offsets beyond the end are clamped. Only `\n` terminates a line, matching
/// the editor's logical line numbering (a `\r\n` pair is one line break).
pub fn line_of_offset(text: &str, offset: usize) -> usize {
    let end = offset.min(text.len());
    text.as_bytes()[..end]
        .iter()
        .filter(|&&byte| byte == b'\n')
        .count()
}

/// Sorted, deduplicated zero-based line numbers touched by `matches`.
///
/// Two matches on one line (or duplicate/zero-width matches on that line)
/// collapse to a single line entry.
pub fn matching_lines(text: &str, matches: &[Range<usize>]) -> Vec<usize> {
    let mut starts: Vec<usize> = matches
        .iter()
        .map(|range| range.start.min(text.len()))
        .collect();
    starts.sort_unstable();

    let mut lines = Vec::new();
    let mut previous = 0;
    let mut line = 0;
    for start in starts {
        line += text.as_bytes()[previous..start]
            .iter()
            .filter(|&&byte| byte == b'\n')
            .count();
        if lines.last() != Some(&line) {
            lines.push(line);
        }
        previous = start;
    }
    lines
}

/// The search-mark actions offered for the active query.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SearchMarkAction {
    /// Highlight every match of the active query.
    MarkAll,
    /// Add one search bookmark for each line containing a match.
    BookmarkMatchingLines,
    /// Remove all search overlays and search bookmarks.
    ClearSearchMarks,
}

impl SearchMarkAction {
    pub const ALL: [SearchMarkAction; 3] = [
        SearchMarkAction::MarkAll,
        SearchMarkAction::BookmarkMatchingLines,
        SearchMarkAction::ClearSearchMarks,
    ];

    pub fn label(self) -> &'static str {
        match self {
            SearchMarkAction::MarkAll => "Mark All",
            SearchMarkAction::BookmarkMatchingLines => "Bookmark Matching Lines",
            SearchMarkAction::ClearSearchMarks => "Clear Search Marks",
        }
    }

    /// Stable action identifier for menu/registry integration.
    pub fn action_name(self) -> &'static str {
        match self {
            SearchMarkAction::MarkAll => "search-mark-all",
            SearchMarkAction::BookmarkMatchingLines => "search-bookmark-lines",
            SearchMarkAction::ClearSearchMarks => "search-clear-marks",
        }
    }
}

/// Typed outcome of [`LiveSearchMarks::run_action`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SearchMarkOutcome {
    /// Number of matches highlighted by Mark All.
    Marked(usize),
    /// Sorted, deduplicated line numbers covered by the bookmark action.
    Bookmarked(Vec<usize>),
    /// Search overlays and search bookmarks were removed.
    Cleared,
}

/// GTK-independent state for search highlights and search line bookmarks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SearchMarks {
    query: Option<SearchQuery>,
    matches: Vec<Range<usize>>,
    bookmarks: BookmarkSet,
}

impl SearchMarks {
    pub fn new() -> Self {
        Self::default()
    }

    /// The active query, if any.
    pub fn query(&self) -> Option<&SearchQuery> {
        self.query.as_ref()
    }

    /// Sorted, non-overlapping match ranges for the current text snapshot.
    pub fn matches(&self) -> &[Range<usize>] {
        &self.matches
    }

    pub fn match_count(&self) -> usize {
        self.matches.len()
    }

    /// Search-created line bookmarks (never manual/user bookmarks).
    pub fn search_bookmarks(&self) -> &BookmarkSet {
        &self.bookmarks
    }

    /// Sorted zero-based line numbers carrying search bookmarks.
    pub fn search_bookmark_lines(&self) -> Vec<usize> {
        self.bookmarks.all()
    }

    /// Activate `query` over the whole `text` snapshot and compute all matches.
    ///
    /// An empty query clears the active search, its overlays and search
    /// bookmarks. On an invalid regex the previous state is kept untouched and
    /// the error is returned for the dialog to display.
    pub fn set_query(&mut self, text: &str, query: &SearchQuery) -> Result<usize, SearchError> {
        self.set_query_in(text, query, 0..text.len())
    }

    /// Activate `query` restricted to the half-open byte range `scope` of
    /// `text` (for example a Find-dialog selection scope).
    ///
    /// Matches outside `scope` are never stored, so neither highlighted nor
    /// bookmarked. An empty scope yields no matches; a scope that is out of
    /// bounds or not on character boundaries is rejected with
    /// [`SearchError::InvalidScope`] and the previous state is kept.
    pub fn set_query_in(
        &mut self,
        text: &str,
        query: &SearchQuery,
        scope: Range<usize>,
    ) -> Result<usize, SearchError> {
        if query.text.is_empty() {
            self.clear_query();
            return Ok(0);
        }
        let matches = scoped_matches(text, query, scope)?;
        let count = matches.len();
        self.query = Some(query.clone());
        self.matches = matches;
        Ok(count)
    }

    /// Explicit Mark All action for the model: activates/recomputes `query`
    /// and returns the number of highlighted matches.
    pub fn mark_all(&mut self, text: &str, query: &SearchQuery) -> Result<usize, SearchError> {
        self.set_query(text, query)
    }

    /// Recompute matches for the active query against a new snapshot.
    ///
    /// Used after buffer edits. With no active query this is a no-op returning
    /// zero. Matching failure clears the stored match ranges so stale ranges
    /// can never be painted onto different text.
    pub fn refresh(&mut self, text: &str) -> Result<usize, SearchError> {
        self.refresh_in(text, 0..text.len())
    }

    /// Recompute matches for the active query inside `scope` of a new
    /// snapshot. Same failure semantics as [`Self::refresh`].
    pub fn refresh_in(&mut self, text: &str, scope: Range<usize>) -> Result<usize, SearchError> {
        let Some(query) = self.query.clone() else {
            self.matches.clear();
            return Ok(0);
        };
        if query.text.is_empty() {
            self.clear_query();
            return Ok(0);
        }
        match scoped_matches(text, &query, scope) {
            Ok(matches) => {
                let count = matches.len();
                self.matches = matches;
                Ok(count)
            }
            Err(error) => {
                self.matches.clear();
                Err(error)
            }
        }
    }

    /// Add one search bookmark for each line containing a match.
    ///
    /// Returns the sorted, deduplicated matching line numbers. Existing user
    /// bookmarks are stored elsewhere and are never modified.
    pub fn bookmark_matching_lines(&mut self, text: &str) -> Vec<usize> {
        let lines = matching_lines(text, &self.matches);
        self.bookmarks.add_marks(&lines);
        lines
    }

    /// Clear search bookmarks only. Overlays and the active query stay.
    pub fn clear_search_bookmarks(&mut self) {
        self.bookmarks.clear();
    }

    /// Clear the active query, its overlays and all search bookmarks.
    ///
    /// Manual/user bookmarks are not part of this state and are retained.
    pub fn clear_search_marks(&mut self) {
        self.query = None;
        self.matches.clear();
        self.bookmarks.clear();
    }

    /// Clear the active query (equivalent to clearing all search marks).
    pub fn clear_query(&mut self) {
        self.clear_search_marks();
    }

    /// Adjust search bookmark line numbers after lines were inserted.
    pub fn notify_insert(&mut self, line: usize, count: usize) {
        self.bookmarks.adjust_for_insertion(line, count);
    }

    /// Adjust search bookmark line numbers after lines were deleted.
    pub fn notify_delete(&mut self, line: usize, count: usize) {
        self.bookmarks.adjust_for_deletion(line, count);
    }
}

/// Search highlights and search bookmarks attached to one live GTK buffer.
///
/// Attach once per tab/buffer on the GTK main thread. The overlay tag and
/// bookmark set are view metadata: they never alter the buffer text, dirty
/// flag or undo stack.
pub struct LiveSearchMarks {
    buffer: gtk::TextBuffer,
    state: Rc<RefCell<SearchMarks>>,
    /// Optional anchored scope (start, end) shared with the caller. The marks
    /// move with edits, so recomputation after every change stays inside the
    /// scope. `None` means the whole document.
    scope: Rc<RefCell<Option<ScopeAnchor>>>,
    match_tag: gtk::TextTag,
    handlers: Vec<glib::SignalHandlerId>,
}

/// A pair of buffer marks delimiting a live search scope.
#[derive(Clone)]
struct ScopeAnchor {
    start: gtk::TextMark,
    end: gtk::TextMark,
}

impl ScopeAnchor {
    /// Current byte range of the anchored scope in `text` (the live text of
    /// `buffer`). Deleted or reversed marks yield an empty scope, so nothing
    /// outside the original scope can ever be matched.
    fn range(&self, buffer: &gtk::TextBuffer, text: &str) -> Range<usize> {
        if self.start.is_deleted() || self.end.is_deleted() {
            return 0..0;
        }
        let start = char_offset_to_byte(text, buffer.iter_at_mark(&self.start).offset());
        let end = char_offset_to_byte(text, buffer.iter_at_mark(&self.end).offset());
        if start < end {
            start..end
        } else {
            start..start
        }
    }
}

fn char_offset_to_byte(text: &str, offset: i32) -> usize {
    let offset = usize::try_from(offset).unwrap_or(0);
    text.char_indices()
        .nth(offset)
        .map_or(text.len(), |(byte, _)| byte)
}

fn scope_range(
    scope: &RefCell<Option<ScopeAnchor>>,
    buffer: &gtk::TextBuffer,
    text: &str,
) -> Range<usize> {
    match scope.borrow().as_ref() {
        Some(anchor) => anchor.range(buffer, text),
        None => 0..text.len(),
    }
}

impl LiveSearchMarks {
    /// Attach search marks to `buffer` without a view.
    pub fn attach(buffer: &impl IsA<gtk::TextBuffer>) -> Self {
        Self::attach_inner(buffer)
    }

    /// Attach search marks to a buffer and its view (mirrors
    /// `LiveBookmarks::attach_with_view`; the view is accepted so callers can
    /// pair both controllers on the same editor).
    pub fn attach_with_view<V>(buffer: &impl IsA<gtk::TextBuffer>, _view: &V) -> Self
    where
        V: IsA<gtk::TextView>,
    {
        Self::attach_inner(buffer)
    }

    fn attach_inner(buffer: &impl IsA<gtk::TextBuffer>) -> Self {
        let buffer: gtk::TextBuffer = buffer.clone().upcast();
        let state = Rc::new(RefCell::new(SearchMarks::new()));
        let match_tag = gtk::TextTag::new(Some(MATCH_TAG_NAME));
        let rgba =
            gtk::gdk::RGBA::parse("rgba(255, 213, 79, 0.55)").expect("valid search match colour");
        match_tag.set_background_rgba(Some(&rgba));
        let _ = buffer.tag_table().add(&match_tag);

        let on_insert = {
            let state = state.clone();
            buffer.connect_insert_text(move |_, location, text| {
                let added = text.matches('\n').count();
                if added == 0 {
                    return;
                }
                let line = usize::try_from(location.line()).unwrap_or(0);
                let first_shifted = if location.starts_line() {
                    line
                } else {
                    line + 1
                };
                state.borrow_mut().notify_insert(first_shifted, added);
            })
        };
        let on_delete = {
            let state = state.clone();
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
                    state.borrow_mut().notify_delete(first, removed);
                } else {
                    state.borrow_mut().notify_delete(first + 1, removed);
                }
            })
        };
        let scope: Rc<RefCell<Option<ScopeAnchor>>> = Rc::default();
        let on_changed = {
            let tag = match_tag.clone();
            let state = state.clone();
            let scope = scope.clone();
            buffer.connect_changed(move |buffer| {
                refresh_highlight(buffer, &tag, &state, &scope);
            })
        };

        Self {
            buffer,
            state,
            scope,
            match_tag,
            handlers: vec![on_insert, on_delete, on_changed],
        }
    }

    /// The shared state (read-only access for diagnostics/tests).
    pub fn state(&self) -> std::cell::Ref<'_, SearchMarks> {
        self.state.borrow()
    }

    /// The text tag carrying match overlays.
    pub fn match_tag(&self) -> &gtk::TextTag {
        &self.match_tag
    }

    /// Active query, if any.
    pub fn query(&self) -> Option<SearchQuery> {
        self.state.borrow().query().cloned()
    }

    /// Current match ranges, sorted and non-overlapping.
    pub fn matches(&self) -> Vec<Range<usize>> {
        self.state.borrow().matches().to_vec()
    }

    pub fn match_count(&self) -> usize {
        self.state.borrow().match_count()
    }

    /// Search-created bookmarks only, as line numbers.
    pub fn search_bookmark_lines(&self) -> Vec<usize> {
        self.state.borrow().search_bookmark_lines()
    }

    /// Search-created bookmarks only, as a bookmark set.
    pub fn search_bookmarks(&self) -> BookmarkSet {
        self.state.borrow().search_bookmarks().clone()
    }

    pub fn has_search_bookmark(&self, line: usize) -> bool {
        self.state.borrow().search_bookmarks().has(line)
    }

    /// Activate `query`, highlight every match and return the match count.
    ///
    /// An empty query removes overlays and search bookmarks while retaining
    /// manual bookmarks. Invalid regex queries return the search error and
    /// leave the previous visual state untouched.
    pub fn set_query(&self, query: &SearchQuery) -> Result<usize, SearchError> {
        self.set_query_in(query, None)
    }

    /// Activate `query` inside an anchored scope delimited by two marks of
    /// this buffer (`None` = whole document).
    ///
    /// The marks are shared, not copied: they follow edits, and every later
    /// refresh (after edits, Mark All or Bookmark Matching Lines) recomputes
    /// matches inside the current scope only. Text outside the scope is
    /// never highlighted or search-bookmarked. Marks belonging to another
    /// buffer, or already deleted, are rejected with
    /// [`SearchError::InvalidScope`]; errors keep the previous state.
    pub fn set_query_in(
        &self,
        query: &SearchQuery,
        scope: Option<(&gtk::TextMark, &gtk::TextMark)>,
    ) -> Result<usize, SearchError> {
        let anchor = match scope {
            None => None,
            Some((start, end)) => {
                let own = |mark: &gtk::TextMark| {
                    !mark.is_deleted() && mark.buffer().as_ref() == Some(&self.buffer)
                };
                if !own(start) || !own(end) {
                    return Err(SearchError::InvalidScope);
                }
                Some(ScopeAnchor {
                    start: start.clone(),
                    end: end.clone(),
                })
            }
        };
        let text = buffer_text(&self.buffer);
        let range = match &anchor {
            Some(anchor) => anchor.range(&self.buffer, &text),
            None => 0..text.len(),
        };
        let result = self.state.borrow_mut().set_query_in(&text, query, range);
        match result {
            Ok(count) => {
                *self.scope.borrow_mut() = if query.text.is_empty() { None } else { anchor };
                clear_tag(&self.buffer, &self.match_tag);
                if count > 0 {
                    let matches = self.state.borrow().matches().to_vec();
                    apply_tag_ranges(&self.buffer, &self.match_tag, &text, &matches);
                }
                Ok(count)
            }
            Err(error) => Err(error),
        }
    }

    /// Current byte range searched by the active query: the anchored scope,
    /// or `None` when the whole document is in scope.
    pub fn scope_range(&self) -> Option<Range<usize>> {
        let text = buffer_text(&self.buffer);
        self.scope
            .borrow()
            .as_ref()
            .map(|anchor| anchor.range(&self.buffer, &text))
    }

    /// Convenience alias combining `set_query` and Mark All for callers that
    /// start directly from the Find dialog query.
    pub fn mark_all_for(&self, query: &SearchQuery) -> Result<usize, SearchError> {
        self.set_query(query)
    }

    /// Mark All: reapply overlays for every match of the active query.
    pub fn mark_all(&self) -> usize {
        let text = buffer_text(&self.buffer);
        let range = scope_range(&self.scope, &self.buffer, &text);
        let count = self
            .state
            .borrow_mut()
            .refresh_in(&text, range)
            .unwrap_or_default();
        clear_tag(&self.buffer, &self.match_tag);
        if count > 0 {
            let matches = self.state.borrow().matches().to_vec();
            apply_tag_ranges(&self.buffer, &self.match_tag, &text, &matches);
        }
        count
    }

    /// Bookmark Matching Lines: add one search bookmark per matching line.
    ///
    /// Manual/user bookmarks are a separate controller and stay untouched.
    pub fn bookmark_matching_lines(&self) -> Vec<usize> {
        let text = buffer_text(&self.buffer);
        self.state.borrow_mut().bookmark_matching_lines(&text)
    }

    /// Clear search bookmarks only; overlay tag and active query stay.
    pub fn clear_search_bookmarks(&self) {
        self.state.borrow_mut().clear_search_bookmarks();
    }

    /// Clear the query, remove every search overlay and drop search bookmarks.
    /// Manual/user bookmarks are retained.
    pub fn clear_query(&self) {
        self.state.borrow_mut().clear_query();
        *self.scope.borrow_mut() = None;
        clear_tag(&self.buffer, &self.match_tag);
    }

    /// Clear Search Marks: remove search overlays and search bookmarks.
    /// Manual/user bookmarks are retained.
    pub fn clear_search_marks(&self) {
        self.clear_query();
    }

    /// Execute one of the offered search-mark actions.
    pub fn run_action(&self, action: SearchMarkAction) -> SearchMarkOutcome {
        match action {
            SearchMarkAction::MarkAll => SearchMarkOutcome::Marked(self.mark_all()),
            SearchMarkAction::BookmarkMatchingLines => {
                SearchMarkOutcome::Bookmarked(self.bookmark_matching_lines())
            }
            SearchMarkAction::ClearSearchMarks => {
                self.clear_search_marks();
                SearchMarkOutcome::Cleared
            }
        }
    }

    /// Move the caret to the next search bookmark, wrapping around.
    pub fn goto_next_search_bookmark(&self, current_line: usize) -> Option<usize> {
        self.state.borrow().search_bookmarks().next(current_line)
    }

    /// Move the caret to the previous search bookmark, wrapping around.
    pub fn goto_previous_search_bookmark(&self, current_line: usize) -> Option<usize> {
        self.state
            .borrow()
            .search_bookmarks()
            .previous(current_line)
    }
}

impl Drop for LiveSearchMarks {
    fn drop(&mut self) {
        clear_tag(&self.buffer, &self.match_tag);
        for handler in self.handlers.drain(..) {
            self.buffer.disconnect(handler);
        }
        self.buffer.tag_table().remove(&self.match_tag);
    }
}

fn line_of(iter: &gtk::TextIter) -> usize {
    usize::try_from(iter.line()).unwrap_or(0)
}

fn buffer_text(buffer: &gtk::TextBuffer) -> String {
    buffer
        .text(&buffer.start_iter(), &buffer.end_iter(), true)
        .to_string()
}

fn clear_tag(buffer: &gtk::TextBuffer, tag: &gtk::TextTag) {
    buffer.remove_tag(tag, &buffer.start_iter(), &buffer.end_iter());
}

fn apply_tag_ranges(
    buffer: &gtk::TextBuffer,
    tag: &gtk::TextTag,
    text: &str,
    ranges: &[Range<usize>],
) {
    let mut previous_byte = 0;
    let mut previous_char = 0;
    for range in ranges {
        if range.is_empty() {
            continue;
        }
        let (Some(gap), Some(matched)) = (
            text.get(previous_byte..range.start),
            text.get(range.clone()),
        ) else {
            continue;
        };
        let start = previous_char + gap.chars().count();
        let end = start + matched.chars().count();
        previous_byte = range.end;
        previous_char = end;
        let (Ok(start), Ok(end)) = (i32::try_from(start), i32::try_from(end)) else {
            continue;
        };
        let start = buffer.iter_at_offset(start);
        let end = buffer.iter_at_offset(end);
        buffer.apply_tag(tag, &start, &end);
    }
}

fn refresh_highlight(
    buffer: &gtk::TextBuffer,
    tag: &gtk::TextTag,
    state: &Rc<RefCell<SearchMarks>>,
    scope: &RefCell<Option<ScopeAnchor>>,
) {
    clear_tag(buffer, tag);
    if state.borrow().query().is_none() {
        return;
    }
    let text = buffer_text(buffer);
    let range = scope_range(scope, buffer, &text);
    if state.borrow_mut().refresh_in(&text, range).is_err() {
        return;
    }
    let matches = state.borrow().matches().to_vec();
    apply_tag_ranges(buffer, tag, &text, &matches);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bookmarks::LiveBookmarks;
    use crate::{gtk_thread, EditorEngine};

    fn query(text: &str) -> SearchQuery {
        SearchQuery {
            text: text.into(),
            case_sensitive: true,
            whole_word: false,
            regex: false,
            multiline: false,
        }
    }

    /// Collect byte ranges of `text` covered by `tag` (ASCII-only helper for
    /// compact assertions; Unicode tests convert through char offsets).
    fn tagged_ranges(
        buffer: &gtk::TextBuffer,
        tag: &gtk::TextTag,
        text: &str,
    ) -> Vec<Range<usize>> {
        let mut ranges = Vec::new();
        let mut current: Option<Range<usize>> = None;
        for (index, (byte, _)) in text.char_indices().enumerate() {
            let marked = buffer.iter_at_offset(index as i32).has_tag(tag);
            match (&mut current, marked) {
                (Some(range), true) => range.end = char_to_byte_local(text, index + 1),
                (Some(range), false) => {
                    ranges.push(range.clone());
                    current = None;
                }
                (None, true) => {
                    current = Some(byte..char_to_byte_local(text, index + 1));
                }
                (None, false) => {}
            }
        }
        if let Some(range) = current {
            ranges.push(range);
        }
        ranges
    }

    fn char_to_byte_local(text: &str, char_index: usize) -> usize {
        text.char_indices()
            .map(|(byte, _)| byte)
            .chain(std::iter::once(text.len()))
            .nth(char_index)
            .unwrap_or(text.len())
    }

    #[test]
    fn t046_two_matches_on_one_line_create_a_single_search_bookmark() {
        let text = "foo foo\nbar\nfoo\n";
        let q = query("foo");
        let matches = find_matches(text, &q, 0..text.len(), &Cancellation::default()).unwrap();
        assert_eq!(matches, vec![0..3, 4..7, 12..15]);
        assert_eq!(matching_lines(text, &matches), vec![0, 2]);
        let unsorted = [matches[2].clone(), matches[0].clone(), matches[2].clone()];
        assert_eq!(matching_lines(text, &unsorted), vec![0, 2]);

        let mut marks = SearchMarks::new();
        assert_eq!(marks.set_query(text, &q).unwrap(), 3);
        let bookmarked = marks.bookmark_matching_lines(text);
        assert_eq!(bookmarked, vec![0, 2]);
        assert_eq!(marks.search_bookmark_lines(), vec![0, 2]);
        assert_eq!(marks.search_bookmarks().len(), 2);
        assert!(marks.search_bookmarks().has(0));
        assert!(!marks.search_bookmarks().has(1));
    }

    #[test]
    fn t046_actions_cover_mark_all_bookmark_lines_and_clear() {
        let labels: Vec<&str> = SearchMarkAction::ALL.iter().map(|a| a.label()).collect();
        assert_eq!(
            labels,
            vec!["Mark All", "Bookmark Matching Lines", "Clear Search Marks"]
        );
        let names: Vec<&str> = SearchMarkAction::ALL
            .iter()
            .map(|a| a.action_name())
            .collect();
        assert_eq!(
            names,
            vec![
                "search-mark-all",
                "search-bookmark-lines",
                "search-clear-marks"
            ]
        );
    }

    #[test]
    fn t046_clearing_query_removes_overlays_and_retains_manual_bookmarks() {
        gtk_thread::run(|| {
            let engine = crate::SourceEngine::new();
            engine.load("one foo foo\ntwo\nfoo\n");
            let source = engine.buffer().clone();
            let buffer: gtk::TextBuffer = source.clone().upcast();

            // Manual user bookmark on line 1, independent from search marks.
            let manual = LiveBookmarks::attach(&source);
            assert!(manual.toggle(1));

            let search = LiveSearchMarks::attach_with_view(&source, engine.view());
            let text = "one foo foo\ntwo\nfoo\n";
            let count = search.set_query(&query("foo")).unwrap();
            assert_eq!(count, 3);
            assert_eq!(
                tagged_ranges(&buffer, search.match_tag(), text),
                vec![4..7, 8..11, 16..19]
            );

            let lines = search.bookmark_matching_lines();
            assert_eq!(lines, vec![0, 2], "two matches on line 0 collapse to one");
            assert_eq!(search.search_bookmark_lines(), vec![0, 2]);
            assert_eq!(manual.controller().bookmarks().all(), vec![1]);

            // Clearing the query removes all search overlays and search
            // bookmarks but keeps the user's manual bookmark.
            search.clear_query();
            assert!(search.query().is_none());
            assert_eq!(search.match_count(), 0);
            assert!(search.matches().is_empty());
            assert!(search.search_bookmark_lines().is_empty());
            assert!(tagged_ranges(&buffer, search.match_tag(), text).is_empty());
            assert_eq!(manual.controller().bookmarks().all(), vec![1]);

            // Search marks never changed the document, dirty flag or undo.
            assert_eq!(buffer_text(&buffer), text);
            assert!(!buffer.is_modified());
            assert!(!source.can_undo());
        });
    }

    #[test]
    fn t046_mark_all_highlights_all_matches_with_unicode_offsets() {
        gtk_thread::run(|| {
            let engine = crate::SourceEngine::new();
            let text = "İstanbul café café\nçay";
            engine.load(text);
            let source = engine.buffer().clone();
            let buffer: gtk::TextBuffer = source.clone().upcast();
            let search = LiveSearchMarks::attach(&source);

            let mut q = query("café");
            q.case_sensitive = false;
            assert_eq!(search.set_query(&q).unwrap(), 2);
            let matches = search.matches();
            assert_eq!(matches.len(), 2);
            assert_eq!(tagged_ranges(&buffer, search.match_tag(), text), matches);
            assert_eq!(search.match_count(), 2);

            // Mark All reapplies the overlays for every match.
            assert_eq!(search.mark_all(), 2);
            assert_eq!(tagged_ranges(&buffer, search.match_tag(), text), matches);
            assert_eq!(
                search.run_action(SearchMarkAction::MarkAll),
                SearchMarkOutcome::Marked(2)
            );
        });
    }

    #[test]
    fn t046_search_marks_actions_keep_manual_bookmarks_separate() {
        gtk_thread::run(|| {
            let engine = crate::SourceEngine::new();
            let text = "alpha tap\ntap alpha\nalpha\n";
            engine.load(text);
            let source = engine.buffer().clone();
            let buffer: gtk::TextBuffer = source.clone().upcast();
            let manual = LiveBookmarks::attach(&source);
            assert!(manual.toggle(2));

            let search = LiveSearchMarks::attach(&source);
            search.set_query(&query("alpha")).unwrap();
            assert_eq!(
                search.run_action(SearchMarkAction::BookmarkMatchingLines),
                SearchMarkOutcome::Bookmarked(vec![0, 1, 2])
            );
            // Both sets independently contain line 2.
            assert_eq!(search.search_bookmark_lines(), vec![0, 1, 2]);
            assert_eq!(manual.controller().bookmarks().all(), vec![2]);

            // Clear Search Marks removes search highlights and search bookmarks.
            assert_eq!(
                search.run_action(SearchMarkAction::ClearSearchMarks),
                SearchMarkOutcome::Cleared
            );
            assert!(tagged_ranges(&buffer, search.match_tag(), text).is_empty());
            assert!(search.search_bookmark_lines().is_empty());
            assert_eq!(manual.controller().bookmarks().all(), vec![2]);
        });
    }

    #[test]
    fn t046_regex_and_whole_word_queries_bookmark_deduplicated_lines() {
        gtk_thread::run(|| {
            let engine = crate::SourceEngine::new();
            let text = "cat catalog cat\nconcat cat_x cat\n";
            engine.load(text);
            let source = engine.buffer().clone();
            let search = LiveSearchMarks::attach(&source);

            let mut q = query("cat");
            q.regex = true;
            q.whole_word = true;
            assert_eq!(search.set_query(&q).unwrap(), 3);
            assert_eq!(search.matches(), vec![0..3, 12..15, 29..32]);
            assert_eq!(search.bookmark_matching_lines(), vec![0, 1]);
            assert_eq!(search.search_bookmark_lines(), vec![0, 1]);

            // Regex mode with two matches on one line still makes one bookmark.
            let mut q = query(r"\bcat\b");
            q.regex = true;
            assert_eq!(search.set_query(&q).unwrap(), 3);
            assert_eq!(search.search_bookmark_lines(), vec![0, 1]);
        });
    }

    #[test]
    fn t046_invalid_regex_reports_error_and_keeps_active_marks() {
        gtk_thread::run(|| {
            let engine = crate::SourceEngine::new();
            engine.load("foo foo\n");
            let source = engine.buffer().clone();
            let buffer: gtk::TextBuffer = source.clone().upcast();
            let search = LiveSearchMarks::attach(&source);

            assert_eq!(search.set_query(&query("foo")).unwrap(), 2);
            let mut bad = query("foo(");
            bad.regex = true;
            assert!(matches!(
                search.set_query(&bad),
                Err(SearchError::InvalidQuery(_))
            ));
            // Previous query, matches and overlays remain coherent.
            assert_eq!(search.query(), Some(query("foo")));
            assert_eq!(search.matches(), vec![0..3, 4..7]);
            assert_eq!(
                tagged_ranges(&buffer, search.match_tag(), "foo foo\n"),
                vec![0..3, 4..7]
            );
        });
    }

    #[test]
    fn t046_empty_query_clears_overlays_and_search_bookmarks() {
        gtk_thread::run(|| {
            let engine = crate::SourceEngine::new();
            engine.load("foo foo\n");
            let source = engine.buffer().clone();
            let buffer: gtk::TextBuffer = source.clone().upcast();
            let search = LiveSearchMarks::attach(&source);

            search.set_query(&query("foo")).unwrap();
            search.bookmark_matching_lines();
            assert_eq!(search.search_bookmark_lines(), vec![0]);

            assert_eq!(search.set_query(&query("")).unwrap(), 0);
            assert!(search.query().is_none());
            assert!(search.matches().is_empty());
            assert!(search.search_bookmark_lines().is_empty());
            assert!(tagged_ranges(&buffer, search.match_tag(), "foo foo\n").is_empty());
        });
    }

    #[test]
    fn t046_editing_refreshes_overlays_and_adjusts_search_bookmarks() {
        gtk_thread::run(|| {
            let engine = crate::SourceEngine::new();
            engine.load("foo\nbar\nfoo\n");
            let source = engine.buffer().clone();
            let buffer: gtk::TextBuffer = source.clone().upcast();
            let manual = LiveBookmarks::attach(&source);
            assert!(manual.toggle(0));

            let search = LiveSearchMarks::attach(&source);
            search.set_query(&query("foo")).unwrap();
            assert_eq!(search.bookmark_matching_lines(), vec![0, 2]);

            // Insert a new line at the top: both bookmark sets shift down, and
            // the active query overlay is rebuilt against the edited buffer.
            buffer.begin_user_action();
            buffer.insert(&mut buffer.start_iter(), "new\n");
            buffer.end_user_action();
            assert_eq!(search.search_bookmark_lines(), vec![1, 3]);
            assert_eq!(manual.controller().bookmarks().all(), vec![1]);
            assert_eq!(search.matches(), vec![4..7, 12..15]);
            let edited = buffer_text(&buffer);
            assert_eq!(
                tagged_ranges(&buffer, search.match_tag(), &edited),
                vec![4..7, 12..15]
            );

            // Undo restores text and adjusts the search bookmarks back.
            source.undo();
            assert_eq!(search.search_bookmark_lines(), vec![0, 2]);
            assert_eq!(manual.controller().bookmarks().all(), vec![0]);
            assert_eq!(
                tagged_ranges(&buffer, search.match_tag(), "foo\nbar\nfoo\n"),
                vec![0..3, 8..11]
            );
        });
    }

    #[test]
    fn t051_anchored_scope_limits_overlays_and_bookmarks_across_edits() {
        gtk_thread::run(|| {
            let engine = crate::SourceEngine::new();
            let text = "tok one\ntok two\ntok three\n";
            engine.load(text);
            let source = engine.buffer().clone();
            let buffer: gtk::TextBuffer = source.clone().upcast();
            let manual = LiveBookmarks::attach(&source);
            assert!(manual.toggle(0));

            // Scope = the middle line, anchored like the Find dialog does.
            let start = buffer.create_mark(None, &buffer.iter_at_offset(8), true);
            let end = buffer.create_mark(None, &buffer.iter_at_offset(15), false);
            let search = LiveSearchMarks::attach(&source);
            assert_eq!(
                search
                    .set_query_in(&query("tok"), Some((&start, &end)))
                    .unwrap(),
                1
            );
            assert_eq!(search.matches(), vec![8..11]);
            assert_eq!(search.scope_range(), Some(8..15));
            assert_eq!(
                tagged_ranges(&buffer, search.match_tag(), text),
                vec![8..11]
            );
            assert_eq!(search.bookmark_matching_lines(), vec![1]);
            assert_eq!(search.search_bookmark_lines(), vec![1]);
            assert_eq!(manual.controller().bookmarks().all(), vec![0]);

            // An edit before the scope shifts it; outside matches stay unmarked.
            buffer.insert(&mut buffer.start_iter(), "tok ");
            let edited = buffer_text(&buffer);
            assert_eq!(search.scope_range(), Some(12..19));
            assert_eq!(search.matches(), vec![12..15]);
            assert_eq!(
                tagged_ranges(&buffer, search.match_tag(), &edited),
                vec![12..15]
            );
            assert_eq!(search.mark_all(), 1);
            assert_eq!(
                tagged_ranges(&buffer, search.match_tag(), &edited),
                vec![12..15]
            );

            // Document scope again highlights everything.
            assert_eq!(search.set_query(&query("tok")).unwrap(), 4);
            assert_eq!(search.scope_range(), None);

            // Marks of another buffer are rejected and keep the state.
            let other = gtk::TextBuffer::new(None);
            other.set_text("tok");
            let foreign = other.create_mark(None, &other.start_iter(), true);
            let foreign_end = other.create_mark(None, &other.end_iter(), false);
            assert_eq!(
                search.set_query_in(&query("tok"), Some((&foreign, &foreign_end))),
                Err(SearchError::InvalidScope)
            );
            assert_eq!(search.match_count(), 4);
        });
    }

    #[test]
    fn t051_model_scoped_query_rejects_invalid_scope() {
        let mut marks = SearchMarks::new();
        let text = "ab ab\nab\n";
        assert_eq!(marks.set_query_in(text, &query("ab"), 3..5).unwrap(), 1);
        assert_eq!(marks.matches(), std::slice::from_ref(&(3..5)));
        assert_eq!(marks.refresh_in(text, 6..6).unwrap(), 0);
        assert_eq!(
            marks.set_query_in(text, &query("ab"), 2..99),
            Err(SearchError::InvalidScope)
        );
        assert_eq!(marks.query(), Some(&query("ab")));
    }

    #[test]
    fn t046_headless_model_refresh_and_actions() {
        let mut marks = SearchMarks::new();
        let q = query("x");
        assert_eq!(marks.mark_all("ax bx\n", &q).unwrap(), 2);
        assert_eq!(marks.match_count(), 2);
        assert_eq!(marks.bookmark_matching_lines("ax bx\n"), vec![0]);
        assert_eq!(marks.search_bookmark_lines(), vec![0]);

        // Editing adds a match on a new line; refresh yields updated ranges.
        assert_eq!(marks.refresh("ax bx\nx\n").unwrap(), 3);
        assert_eq!(marks.matches(), &[1..2, 4..5, 6..7]);
        assert_eq!(marks.bookmark_matching_lines("ax bx\nx\n"), vec![0, 1]);
        assert_eq!(marks.search_bookmark_lines(), vec![0, 1]);

        // Granular bookmark clearing leaves the active query and matches.
        marks.clear_search_bookmarks();
        assert!(marks.search_bookmark_lines().is_empty());
        assert_eq!(marks.match_count(), 3);

        marks.clear_search_marks();
        assert!(marks.query().is_none());
        assert!(marks.matches().is_empty());
        assert!(marks.search_bookmark_lines().is_empty());
    }

    #[test]
    fn t046_line_numbering_handles_empty_final_line_and_clamping() {
        let text = "a\nb\n";
        assert_eq!(line_of_offset(text, 0), 0);
        assert_eq!(line_of_offset(text, 1), 0);
        assert_eq!(line_of_offset(text, 2), 1);
        assert_eq!(line_of_offset(text, text.len()), 2);
        assert_eq!(line_of_offset(text, 999), 2);
    }
}
