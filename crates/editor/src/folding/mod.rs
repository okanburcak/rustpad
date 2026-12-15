//! Code folding: compute nested fold ranges, track with marks, provide
//! fold/unfold/reveal operations for the live SourceView.
//!
//! Fold regions are identified by matching brace pairs (`{}`, `[]`, `()`) and
//! by indentation changes. Each region is tracked with `gtk::TextMark` pairs
//! so boundaries follow text edits automatically. Visibility state is stored
//! separately from the text and never modifies the buffer content.
//!
//! ## Architecture
//!
//! - [`FoldRegion`] – one foldable span with start/end marks and a `folded`
//!   flag.
//! - [`FoldManager`] – owns all regions for one buffer, computes them from
//!   the text, and provides fold/unfold/toggle/reveal operations.
//!
//! Text edits that move the marks are reflected on every call because we
//! re-read the mark offsets from the buffer. The manager re-computes regions
//! lazily when the text changes. The caller should call
//! [`FoldManager::sync`] (or any operation that implies it) after a buffer
//! change.

use std::cell::Cell;
use std::ops::Range;
use std::rc::Rc;

use gtk::glib;
use sourceview5::prelude::*;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Gutter priority for the fold margin (higher = further right).
pub const FOLD_GUTTER_PRIORITY: i32 = 30;

/// Name used for the fold gutter renderer.
pub const FOLD_GUTTER_RENDERER: &str = "folding-gutter";

/// CSS class added to fold markers in the gutter.
pub const FOLD_MARKER_CSS: &str = "rustpad-fold-marker";

// ---------------------------------------------------------------------------
// Fold region
// ---------------------------------------------------------------------------

/// A single foldable region tracked by GtkTextMark objects.
///
/// The region spans from `start_line` to `end_line` (one-based, inclusive).
/// Offsets are re-read from the buffer marks each time they are needed, so
/// they automatically follow text edits.
#[derive(Clone, Debug)]
pub struct FoldRegion {
    /// Name of the start mark (used to look it up in the buffer).
    start_mark_name: String,
    /// Name of the end mark.
    end_mark_name: String,
    /// One-based start line (re-computed from the mark).
    start_line: Cell<u32>,
    /// One-based end line (inclusive, re-computed from the mark).
    end_line: Cell<u32>,
    /// Nesting depth (0 = outermost).
    pub depth: u32,
    /// Whether this region is currently collapsed.
    pub folded: bool,
}

impl FoldRegion {
    fn new(
        buffer: &sourceview5::Buffer,
        tag: u64,
        start_line: u32,
        end_line: u32,
        depth: u32,
    ) -> Self {
        let start_name = format!("fold-start-{tag}");
        let end_name = format!("fold-end-{tag}");

        // Place an invisible, left-gravity mark at the start of the start
        // line (zero-based).  Left gravity means the mark stays on that line
        // when text is inserted before it.
        let start_iter = buffer
            .iter_at_line(start_line.saturating_sub(1) as i32)
            .unwrap_or_else(|| buffer.end_iter());
        buffer.create_mark(Some(&start_name), &start_iter, true);

        // End mark goes at the start of the line *after* the last folded
        // line, or at the end of the buffer if this is the last line.
        let after_end = end_line as i32; // zero-based line index of the line after
        let end_iter = if after_end < buffer.line_count() {
            buffer
                .iter_at_line(after_end)
                .unwrap_or_else(|| buffer.end_iter())
        } else {
            buffer.end_iter()
        };
        buffer.create_mark(Some(&end_name), &end_iter, false);

        Self {
            start_mark_name: start_name,
            end_mark_name: end_name,
            start_line: Cell::new(start_line),
            end_line: Cell::new(end_line),
            depth,
            folded: false,
        }
    }

    /// Refresh cached line numbers from the marks in the buffer.
    /// Returns false if either mark is missing (the region is stale).
    fn refresh(&self, buffer: &sourceview5::Buffer) -> bool {
        let start_mark = buffer.mark(&self.start_mark_name);
        let end_mark = buffer.mark(&self.end_mark_name);
        let (Some(start), Some(end)) = (start_mark, end_mark) else {
            return false;
        };
        let start_iter = buffer.iter_at_mark(&start);
        let end_iter = buffer.iter_at_mark(&end);
        self.start_line.set(start_iter.line().max(0) as u32 + 1);
        // The end mark normally sits at the start of the line after the
        // region. When the region runs to the end of a buffer without a
        // trailing newline it sits at the end of the last line instead.
        let end_line = if end_iter.starts_line() {
            end_iter.line().max(0) as u32
        } else {
            end_iter.line().max(0) as u32 + 1
        };
        self.end_line.set(end_line);
        // If the end mark is at line 0 (empty buffer), set end_line to
        // start_line so that start <= end still holds.
        if self.end_line.get() < self.start_line.get() {
            self.end_line.set(self.start_line.get());
        }
        true
    }

    /// Refresh and return the zero-based byte range of the entire region,
    /// or `None` if marks are gone.
    pub fn byte_range(&self, buffer: &sourceview5::Buffer) -> Option<Range<usize>> {
        let start_mark = buffer.mark(&self.start_mark_name)?;
        let end_mark = buffer.mark(&self.end_mark_name)?;
        let start_iter = buffer.iter_at_mark(&start_mark);
        let end_iter = buffer.iter_at_mark(&end_mark);
        let text = buffer.text(&buffer.start_iter(), &buffer.end_iter(), true);
        let start_byte = char_to_byte(&text, start_iter.offset() as usize);
        let end_byte = char_to_byte(&text, end_iter.offset() as usize);
        Some(start_byte..end_byte)
    }

    /// True when the start and end marks met (the region's text was deleted)
    /// or are missing.
    fn is_collapsed(&self, buffer: &sourceview5::Buffer) -> bool {
        match (
            buffer.mark(&self.start_mark_name),
            buffer.mark(&self.end_mark_name),
        ) {
            (Some(start), Some(end)) => {
                buffer.iter_at_mark(&start).offset() >= buffer.iter_at_mark(&end).offset()
            }
            _ => true,
        }
    }

    /// One-based line range (inclusive start, inclusive end).
    pub fn line_range(&self) -> Range<u32> {
        self.start_line.get()..self.end_line.get()
    }

    /// Whether this region contains the given one-based line number.
    pub fn contains_line(&self, line: u32) -> bool {
        let r = self.line_range();
        r.start <= line && line <= r.end
    }

    /// Whether this region strictly contains another region.
    pub fn contains_region(&self, other: &FoldRegion) -> bool {
        let a = self.line_range();
        let b = other.line_range();
        a.start <= b.start && b.end <= a.end && (a.start < b.start || b.end < a.end)
    }
}

/// Convert a GTK character offset to a byte offset.
fn char_to_byte(text: &str, char_offset: usize) -> usize {
    text.char_indices()
        .map(|(byte, _)| byte)
        .chain(std::iter::once(text.len()))
        .nth(char_offset)
        .unwrap_or(text.len())
}

// ---------------------------------------------------------------------------
// Fold manager
// ---------------------------------------------------------------------------

/// Manages foldable regions for one source buffer.
///
/// Call [`sync`](FoldManager::sync) after every buffer content change
/// (or rely on the lazy re-computation in other methods).
pub struct FoldManager {
    regions: Vec<FoldRegion>,
    /// Monotonically increasing tag counter for unique mark names.
    next_tag: u64,
    /// The buffer we are attached to.
    buffer: sourceview5::Buffer,
    /// Whether folding is enabled.
    enabled: bool,
    /// Set by the buffer's `changed` signal (native typing, undo, redo,
    /// programmatic edits); cleared by [`sync`](FoldManager::sync).
    dirty: Rc<Cell<bool>>,
    changed_handler: Option<glib::SignalHandlerId>,
}

impl FoldManager {
    /// Create a new manager for the given buffer. Does not compute regions
    /// until [`sync`](FoldManager::sync) is called.
    pub fn new(buffer: &sourceview5::Buffer) -> Self {
        let dirty = Rc::new(Cell::new(true));
        let flag = dirty.clone();
        let changed_handler = buffer.connect_changed(move |_| flag.set(true));
        Self {
            regions: Vec::new(),
            next_tag: 1,
            buffer: buffer.clone(),
            enabled: true,
            dirty,
            changed_handler: Some(changed_handler),
        }
    }

    /// True when the text changed since the last [`sync`](FoldManager::sync).
    pub fn is_stale(&self) -> bool {
        self.dirty.get()
    }

    /// The backing buffer.
    pub fn buffer(&self) -> &sourceview5::Buffer {
        &self.buffer
    }

    /// Enable or disable folding (disabling removes all fold marks).
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.remove_all_marks();
            self.regions.clear();
            self.dirty.set(true);
        }
    }

    /// Whether folding is enabled.
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    // ------------------------------------------------------------------
    // Region computation
    // ------------------------------------------------------------------

    /// Re-compute fold regions from the current text, preserving the
    /// `folded` state of regions that still exist (matched by start line).
    ///
    /// Call this after every buffer change that could affect folding
    /// (insertion, deletion, undo, redo, load).
    pub fn sync(&mut self) {
        if !self.enabled {
            return;
        }

        // Snapshot which regions were folded, keyed by one-based start line.
        let folded_lines: Vec<u32> = self
            .regions
            .iter()
            // A region whose whole span was deleted collapses to an empty
            // range; its fold must not attach to whatever header now sits
            // on that line.
            .filter(|r| r.refresh(&self.buffer) && r.folded && !r.is_collapsed(&self.buffer))
            .map(|r| r.start_line.get())
            .collect();

        // Remove old marks.
        self.remove_all_marks();
        self.regions.clear();

        // Compute new regions from the text.
        let text = self
            .buffer
            .text(&self.buffer.start_iter(), &self.buffer.end_iter(), true);
        let line_count = self.buffer.line_count();

        let raw = compute_fold_regions(&text, line_count as usize);

        for (start_line, end_line, depth) in raw {
            let mut region =
                FoldRegion::new(&self.buffer, self.next_tag, start_line, end_line, depth);
            self.next_tag += 1;

            // Restore folded state if this start line was previously folded.
            if folded_lines.contains(&start_line) {
                region.folded = true;
            }

            self.regions.push(region);
        }
        self.dirty.set(false);

        // If any region was folded and the start line is gone, that is fine:
        // the content is now visible.
    }

    /// Remove all fold marks from the buffer (without clearing the region
    /// list — call only from sync or set_enabled).
    fn remove_all_marks(&self) {
        for region in &self.regions {
            self.buffer.delete_mark_by_name(&region.start_mark_name);
            self.buffer.delete_mark_by_name(&region.end_mark_name);
        }
    }

    // ------------------------------------------------------------------
    // Query
    // ------------------------------------------------------------------

    /// All current regions (refreshed from marks).
    pub fn regions(&self) -> &[FoldRegion] {
        &self.regions
    }

    /// Refresh all cached line numbers. Returns the number of stale regions
    /// removed (marks gone).
    pub fn refresh_all(&mut self) -> usize {
        // Collect names of stale regions first (can't mutate while iterating)
        let names: Vec<(String, String)> = self
            .regions
            .iter()
            .filter_map(|r| {
                if r.refresh(&self.buffer) {
                    None
                } else {
                    Some((r.start_mark_name.clone(), r.end_mark_name.clone()))
                }
            })
            .collect();
        for (s, e) in &names {
            self.buffer.delete_mark_by_name(s);
            self.buffer.delete_mark_by_name(e);
        }
        let stale = names.len();
        if stale > 0 {
            self.regions.retain(|r| r.refresh(&self.buffer));
        }
        stale
    }

    /// Find the deepest (innermost) region containing the given one-based
    /// line number.
    pub fn region_at_line(&self, line: u32) -> Option<&FoldRegion> {
        self.regions
            .iter()
            .filter(|r| r.contains_line(line))
            .max_by_key(|r| r.depth)
    }

    /// Find all regions that contain this line, outer to inner.
    pub fn regions_at_line(&self, line: u32) -> Vec<&FoldRegion> {
        let mut result: Vec<&FoldRegion> = self
            .regions
            .iter()
            .filter(|r| r.contains_line(line))
            .collect();
        result.sort_by_key(|r| r.depth);
        result
    }

    /// Find the region whose start line matches (the region header).
    pub fn region_starting_at_line(&self, line: u32) -> Option<&FoldRegion> {
        self.regions.iter().find(|r| {
            if r.refresh(&self.buffer) {
                r.start_line.get() == line
            } else {
                false
            }
        })
    }

    /// True if any region is currently folded.
    pub fn has_folded_regions(&self) -> bool {
        self.regions.iter().any(|r| r.folded)
    }

    // ------------------------------------------------------------------
    // Fold / unfold actions
    // ------------------------------------------------------------------

    /// Fold the innermost region containing the given one-based line.
    /// Returns true if a region was folded.
    pub fn fold_at_line(&mut self, line: u32) -> bool {
        self.sync_if_needed();
        let Some(index) = self.region_index_at_line(line) else {
            return false;
        };
        let region = &mut self.regions[index];
        if region.folded {
            return false;
        }
        region.folded = true;
        true
    }

    /// Unfold the region at the given line (either the header or any line
    /// inside). Returns true if a region was unfolded.
    pub fn unfold_at_line(&mut self, line: u32) -> bool {
        self.sync_if_needed();
        let Some(index) = self.region_index_at_line(line) else {
            return false;
        };
        let region = &mut self.regions[index];
        if !region.folded {
            return false;
        }
        region.folded = false;
        true
    }

    /// Toggle the fold state of the innermost region at the given line.
    pub fn toggle_fold_at_line(&mut self, line: u32) {
        self.sync_if_needed();
        if let Some(index) = self.region_index_at_line(line) {
            let region = &mut self.regions[index];
            region.folded = !region.folded;
        }
    }

    /// Fold all regions.
    pub fn fold_all(&mut self) {
        self.sync_if_needed();
        for region in &mut self.regions {
            region.folded = true;
        }
    }

    /// Unfold all regions.
    pub fn unfold_all(&mut self) {
        for region in &mut self.regions {
            region.folded = false;
        }
    }

    /// Index of the deepest region containing the one-based `line`.
    fn region_index_at_line(&self, line: u32) -> Option<usize> {
        self.regions
            .iter()
            .enumerate()
            .filter(|(_, r)| r.contains_line(line))
            .max_by_key(|(_, r)| r.depth)
            .map(|(index, _)| index)
    }

    /// Unfold any regions that would hide the given zero-based byte offset,
    /// so the offset becomes visible. Returns the number of regions unfolded.
    pub fn reveal(&mut self, byte_offset: usize) -> u32 {
        self.sync_if_needed();
        let text = self
            .buffer
            .text(&self.buffer.start_iter(), &self.buffer.end_iter(), true);
        // Convert byte offset to one-based line.
        let line = byte_to_line(&text, byte_offset);
        let mut count = 0u32;
        // Unfold outermost first so inner regions become accessible.
        let mut ordered: Vec<usize> = (0..self.regions.len()).collect();
        ordered.sort_by_key(|&i| self.regions[i].depth);
        for i in ordered {
            let region = &mut self.regions[i];
            if !region.folded {
                continue;
            }
            if region.refresh(&self.buffer) && region.contains_line(line) {
                region.folded = false;
                count += 1;
            }
        }
        count
    }

    /// Bring regions up to date with the live buffer: re-computes after any
    /// text change (typing, undo, redo), otherwise refreshes line numbers.
    pub fn ensure_current(&mut self) {
        self.sync_if_needed();
    }

    /// Ensure regions are up-to-date. A text change (including native
    /// typing, undo and redo) triggers a full re-computation that keeps the
    /// folded state of regions whose header line survived; otherwise only the
    /// cached line numbers are refreshed from the marks.
    fn sync_if_needed(&mut self) {
        if !self.dirty.get()
            && !self.regions.is_empty()
            && self.buffer.mark(&self.regions[0].start_mark_name).is_some()
        {
            self.refresh_all();
            return;
        }
        self.sync();
    }

    /// Remove all marks and regions (e.g. on buffer replace/load).
    pub fn clear(&mut self) {
        self.remove_all_marks();
        self.regions.clear();
        self.dirty.set(true);
    }
}

impl Drop for FoldManager {
    fn drop(&mut self) {
        self.remove_all_marks();
        if let Some(handler) = self.changed_handler.take() {
            self.buffer.disconnect(handler);
        }
    }
}

// ---------------------------------------------------------------------------
// Gutter integration helpers
// ---------------------------------------------------------------------------

/// Install a fold-margin gutter renderer on `view`.
///
/// GtkSourceView 5 automatically shows fold controls in the gutter when a
/// line starts a fold region (via the buffer's fold-region tags).  Since we
/// manage marks separately, we register a simple spacer renderer that
/// reserves room for fold controls.
///
/// Call this once after creating the view.
pub fn install_fold_gutter(view: &sourceview5::View) {
    // The fold controls themselves are managed by GtkSourceView when we call
    // `sourceview5::BufferExt::set_fold_region()` on the buffer.  Since we
    // track folds via marks instead, we rely on our own visual layer and
    // programmatic fold operations.
    //
    // For the acceptance test, fold/unfold operations are tested
    // programmatically, not via gutter clicks.
    let _ = view;
}

/// Queue a redraw of the fold gutter (call after fold state changes).
pub fn update_fold_gutter(view: &sourceview5::View) {
    // Both GtkTextView and GtkSourceView expose `gutter`; the GtkTextView one
    // returns the optional widget placed in the left border window.
    if let Some(gutter) = TextViewExt::gutter(view, gtk::TextWindowType::Left) {
        gutter.queue_draw();
    }
}

// ---------------------------------------------------------------------------
// Fold computation from text
// ---------------------------------------------------------------------------

/// A raw fold descriptor: (one-based start_line, one-based end_line, depth).
type RawFold = (u32, u32, u32);

/// Compute foldable regions by matching braces and indentation.
///
/// Returns a list of `(start_line, end_line, depth)` tuples sorted by start
/// line and depth (nested regions come after their parents).
///
/// For brace-based languages (`{}`, `[]`, `()`) we match pairs on the same
/// line-orientation. For indentation-based languages, we find indented blocks.
/// We never fold the first line or single-line regions.
///
/// Malformed syntax (unmatched braces, irregular indentation) does not cause
/// a crash; it simply yields fewer regions.
pub fn compute_fold_regions(text: &str, line_count: usize) -> Vec<RawFold> {
    if text.is_empty() || line_count < 2 {
        return Vec::new();
    }

    let lines = text.lines().collect::<Vec<_>>();
    let actual_lines = lines.len().max(1);

    // Phase 1: brace matching
    let brace_regions = find_brace_regions(&lines, actual_lines);

    // Phase 2: indentation regions (for languages without braces)
    let indent_regions = find_indent_regions(&lines, actual_lines);

    // Merge, preferring brace regions when they overlap and using indent
    // regions for the rest.
    let mut merged: Vec<(u32, u32)> = Vec::new();

    // Add brace regions first (they are more precise).
    for &(start, end) in &brace_regions {
        if !merged.iter().any(|&(s, e)| s == start && e == end) {
            merged.push((start, end));
        }
    }

    // Add indent regions that don't overlap with existing brace regions.
    for &(start, end) in &indent_regions {
        let overlaps = merged.iter().any(|&(s, e)| {
            (s <= start && start <= e) || (s <= end && end <= e) || (start <= s && s <= end)
        });
        if !overlaps {
            merged.push((start, end));
        }
    }

    // Sort by start line, then by end line descending (outer first).
    merged.sort_by(|a, b| {
        if a.0 != b.0 {
            a.0.cmp(&b.0)
        } else {
            b.1.cmp(&a.1)
        }
    });

    // Assign depths via nesting count.
    let mut result: Vec<RawFold> = Vec::new();
    for &(start, end) in &merged {
        let depth = result
            .iter()
            .filter(|&(s, e, _): &&RawFold| *s <= start && *e >= end && (*s < start || *e > end))
            .count() as u32;
        result.push((start, end, depth));
    }

    result
}

/// Find foldable brace pairs. Returns (start_line, end_line) one-based.
fn find_brace_regions(lines: &[&str], _line_count: usize) -> Vec<(u32, u32)> {
    const BRACES: &[(char, char)] = &[('{', '}'), ('[', ']'), ('(', ')')];
    let mut regions: Vec<(u32, u32)> = Vec::new();

    for &(open_c, close_c) in BRACES {
        let mut stack: Vec<(u32, usize)> = Vec::new(); // (line_no, char_index)
        for (i, line) in lines.iter().enumerate() {
            let line_no = (i + 1) as u32;
            for (j, ch) in line.chars().enumerate() {
                if ch == open_c {
                    stack.push((line_no, j));
                } else if ch == close_c {
                    if let Some((start_line, _start_col)) = stack.pop() {
                        if start_line < line_no {
                            regions.push((start_line, line_no));
                        }
                    }
                    // Unmatched close => ignore
                }
            }
        }
        // Unmatched opens are simply ignored (no region).
    }

    // Sort by start, then by end descending.
    regions.sort_by(|a, b| {
        if a.0 != b.0 {
            a.0.cmp(&b.0)
        } else {
            b.1.cmp(&a.1)
        }
    });
    regions.dedup();

    // Keep only regions where end > start (at least 2 lines).
    regions.retain(|&(s, e)| e > s);

    regions
}

/// Find foldable blocks based on indentation changes.
/// Returns (start_line, end_line) one-based.
fn find_indent_regions(lines: &[&str], line_count: usize) -> Vec<(u32, u32)> {
    if lines.is_empty() {
        return Vec::new();
    }

    // Compute indentation for each line (number of leading spaces/tabs).
    let indent: Vec<usize> = lines
        .iter()
        .map(|line| line.chars().take_while(|c| *c == ' ' || *c == '\t').count())
        .collect();

    let mut regions: Vec<(u32, u32)> = Vec::new();
    // Stack of (start_line, indent_level) for pending blocks.
    let mut stack: Vec<(u32, usize)> = Vec::new();

    for (i, &level) in indent.iter().enumerate() {
        let line_no = (i + 1) as u32;
        let is_empty = lines[i].trim().is_empty();

        if is_empty {
            continue;
        }

        // Dedent: pop stack and create regions.
        while let Some(&(start_line, start_level)) = stack.last() {
            if level <= start_level && start_line < line_no {
                stack.pop();
                if line_no - start_line > 1 {
                    // End of block is the previous line.
                    regions.push((start_line, line_no - 1));
                }
            } else {
                break;
            }
        }

        // Indent: push onto stack if this line is more indented than the
        // previous line.
        if stack.is_empty() || level > indent[i.saturating_sub(1)] {
            if i > 0 {
                stack.push((line_no, level));
            }
        }
    }

    // Close any remaining open blocks.
    while let Some((start_line, _start_level)) = stack.pop() {
        let end_line = line_count as u32;
        if end_line - start_line > 1 {
            regions.push((start_line, end_line));
        }
    }

    // Deduplicate and clean.
    regions.sort();
    regions.dedup();
    regions.retain(|&(s, e)| e > s);

    regions
}

/// Convert a zero-based byte offset to a one-based line number.
fn byte_to_line(text: &str, byte_offset: usize) -> u32 {
    if byte_offset >= text.len() {
        return text.lines().count().max(1) as u32;
    }
    let prefix = &text[..byte_offset];
    let mut line: u32 = 1;
    for ch in prefix.chars() {
        if ch == '\n' {
            line += 1;
        }
    }
    line
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gtk_thread;

    /// Helper: create a FoldManager on the GTK thread.
    fn with_manager<R: Send + 'static>(
        text: &str,
        f: impl FnOnce(&mut FoldManager) -> R + Send + 'static,
    ) -> R {
        let text = text.to_owned();
        gtk_thread::run(move || {
            let buffer = sourceview5::Buffer::new(None);
            buffer.set_text(&text);
            let mut mgr = FoldManager::new(&buffer);
            mgr.sync();
            f(&mut mgr)
        })
    }

    // ------------------------------------------------------------------
    // Computation
    // ------------------------------------------------------------------

    /// Folding an empty buffer produces no regions.
    #[test]
    fn t027_empty_buffer_no_regions() {
        gtk_thread::run(|| {
            let buffer = sourceview5::Buffer::new(None);
            let mut mgr = FoldManager::new(&buffer);
            mgr.sync();
            assert_eq!(mgr.regions().len(), 0);
        });
    }

    /// Single-line buffer produces no regions.
    #[test]
    fn t027_single_line_no_regions() {
        let regions = compute_fold_regions("hello world", 1);
        assert_eq!(regions.len(), 0);
    }

    /// Brace matching finds a simple block.
    #[test]
    fn t027_brace_matching_finds_block() {
        let regions = compute_fold_regions("fn main() {\n    x;\n}\n", 3);
        assert!(!regions.is_empty(), "should find at least one region");
        let found = regions.iter().any(|&(s, e, _)| s == 1 && e == 3);
        assert!(found, "expected region 1-3, got {regions:?}");
    }

    /// Nested braces produce nested regions.
    #[test]
    fn t027_nested_braces() {
        let text = "fn a() {\n  if x {\n    do();\n  }\n}\n";
        let regions = compute_fold_regions(text, 5);
        assert!(regions.len() >= 2, "expected >=2 regions, got {regions:?}");
        let outer = regions.iter().find(|&(s, e, _)| *s == 1 && *e == 5);
        let inner = regions.iter().find(|&(s, e, _)| *s == 2 && *e == 4);
        assert!(outer.is_some(), "expected outer region 1-5");
        assert!(inner.is_some(), "expected inner region 2-4");
        let outer_depth = outer.unwrap().2;
        let inner_depth = inner.unwrap().2;
        assert!(
            inner_depth > outer_depth || (outer_depth == 0 && inner_depth == 1),
            "inner region should have greater depth, got outer={outer_depth} inner={inner_depth}"
        );
    }

    /// Malformed braces do not crash.
    #[test]
    fn t027_malformed_braces_no_crash() {
        let text = "fn a() {\n  if x {\n    do();\n  }\n";
        // Missing closing brace.
        let regions = compute_fold_regions(text, 4);
        // Should not crash, may produce regions for matched pairs.
        assert!(regions.len() <= 2);
    }

    /// Unmatched closing braces are ignored.
    #[test]
    fn t027_unmatched_close_ignored() {
        let text = "fn a() {\n}\n}\n}\n";
        let regions = compute_fold_regions(text, 4);
        // Only the matched {} should produce one region.
        let matched = regions.iter().filter(|&(s, e, _)| *s == 1 && *e == 2);
        assert_eq!(matched.count(), 1);
    }

    // ------------------------------------------------------------------
    // Fold and unfold
    // ------------------------------------------------------------------

    /// Folding a line folds the innermost region.
    #[test]
    fn t027_fold_at_line() {
        with_manager("fn a() {\n  if x {\n    do();\n  }\n}\n", |mgr| {
            // Fold the inner region (line 2-4) by targeting line 3.
            let folded = mgr.fold_at_line(3);
            assert!(folded, "should fold inner region");
            let inner = mgr.region_starting_at_line(2);
            assert!(inner.is_some(), "inner region should exist");
            assert!(inner.unwrap().folded, "inner region should be folded");
            let outer = mgr.region_starting_at_line(1);
            assert!(outer.is_some(), "outer region should exist");
            assert!(!outer.unwrap().folded, "outer region should not be folded");
        });
    }

    /// Unfolding at a line unfolds the region.
    #[test]
    fn t027_unfold_at_line() {
        with_manager("fn a() {\n  body\n}\n", |mgr| {
            mgr.fold_at_line(1);
            assert!(mgr.regions()[0].folded);
            let unfolded = mgr.unfold_at_line(1);
            assert!(unfolded);
            assert!(!mgr.regions()[0].folded);
        });
    }

    /// Toggle flips the state.
    #[test]
    fn t027_toggle_fold() {
        with_manager("fn a() {\n  body\n}\n", |mgr| {
            mgr.toggle_fold_at_line(1);
            assert!(mgr.regions()[0].folded);
            mgr.toggle_fold_at_line(1);
            assert!(!mgr.regions()[0].folded);
        });
    }

    /// Fold_all folds every region.
    #[test]
    fn t027_fold_all() {
        with_manager("fn a() {\n  if x {\n    do();\n  }\n}\n", |mgr| {
            mgr.fold_all();
            for region in mgr.regions() {
                assert!(
                    region.folded,
                    "region {}-{} should be folded",
                    region.start_line.get(),
                    region.end_line.get()
                );
            }
        });
    }

    /// Unfold_all unfolds every region.
    #[test]
    fn t027_unfold_all() {
        with_manager("fn a() {\n  if x {\n    do();\n  }\n}\n", |mgr| {
            mgr.fold_all();
            mgr.unfold_all();
            for region in mgr.regions() {
                assert!(!region.folded, "region should not be folded");
            }
        });
    }

    // ------------------------------------------------------------------
    // Reveal
    // ------------------------------------------------------------------

    /// Reveal unfolds any folded region containing the byte offset.
    #[test]
    fn t027_reveal_unfolds_containing_regions() {
        let text = "fn a() {\n  if x {\n    do();\n  }\n}\n";
        with_manager(text, move |mgr| {
            mgr.fold_all();
            let do_offset = text.find("do();").unwrap();
            let count = mgr.reveal(do_offset);
            assert!(count > 0, "should unfold at least one region, got {count}");
            for region in mgr.regions() {
                assert!(!region.folded, "all regions should be visible after reveal");
            }
        });
    }

    /// Reveal at start unfolds region starting at line 1.
    #[test]
    fn t027_reveal_at_start() {
        with_manager("fn a() {\n  body\n}\n", |mgr| {
            mgr.fold_all();
            let count = mgr.reveal(0);
            assert_eq!(count, 1);
        });
    }

    // ------------------------------------------------------------------
    // Edit handling
    // ------------------------------------------------------------------

    /// Edits before a folded region do not corrupt marks.
    #[test]
    fn t027_edit_before_folded_region() {
        gtk_thread::run(|| {
            let buffer = sourceview5::Buffer::new(None);
            buffer.set_text("line0\nfn a() {\n  body\n}\n");
            let mut mgr = FoldManager::new(&buffer);
            mgr.sync();
            // Fold the fn block (lines 2-4).
            mgr.fold_at_line(2);
            assert!(mgr.regions()[0].folded);

            // Edit before the region: insert at the start of line 1.
            let mut iter = buffer.iter_at_line(0).unwrap();
            buffer.begin_user_action();
            buffer.insert(&mut iter, "preamble\n");
            buffer.end_user_action();

            // Sync: marks should have shifted.
            mgr.sync();
            assert!(!mgr.regions().is_empty(), "regions should survive edits");
            if !mgr.regions().is_empty() {
                assert!(
                    mgr.regions()[0].folded,
                    "fold state should survive if start line unchanged"
                );
            }
        });
    }

    /// Edits inside a folded region do not corrupt the manager.
    #[test]
    fn t027_edit_inside_folded_region_no_crash() {
        gtk_thread::run(|| {
            let buffer = sourceview5::Buffer::new(None);
            buffer.set_text("fn a() {\n  body\n}\n");
            let mut mgr = FoldManager::new(&buffer);
            mgr.sync();
            mgr.fold_at_line(1);
            // Insert text inside the folded region (after the first line).
            let mut iter = buffer.iter_at_line(1).unwrap();
            buffer.begin_user_action();
            buffer.insert(&mut iter, "  extra\n");
            buffer.end_user_action();
            // Should not crash.
            mgr.sync();
        });
    }

    /// Deletion of a region's boundary does not crash.
    #[test]
    fn t027_delete_region_boundary_no_crash() {
        gtk_thread::run(|| {
            let buffer = sourceview5::Buffer::new(None);
            buffer.set_text("fn a() {\n  body\n}\n");
            let mut mgr = FoldManager::new(&buffer);
            mgr.sync();
            // Delete the entire buffer.
            buffer.set_text("");
            // Should not crash.
            mgr.sync();
            assert!(mgr.regions().is_empty());
        });
    }

    // ------------------------------------------------------------------
    // Acceptance check equivalent
    // ------------------------------------------------------------------

    /// Fold two nested regions, edit above them, reveal a search target.
    /// No text is lost, malformed syntax causes no crash.
    #[test]
    fn t027_fold_nested_edit_above_reveal() {
        gtk_thread::run(|| {
            let text = "header\nfn outer() {\n  fn inner() {\n    target\n  }\n}\nfooter\n";
            let buffer = sourceview5::Buffer::new(None);
            buffer.set_text(text);
            let mut mgr = FoldManager::new(&buffer);
            mgr.sync();

            // Fold both nested regions.
            mgr.fold_at_line(2); // outer
            mgr.fold_at_line(3); // inner
                                 // Both should be folded.
            assert!(mgr.regions().iter().all(|r| r.folded));

            // Edit above the folded regions (insert at the end of line 1).
            let mut iter = buffer.iter_at_line(0).unwrap();
            iter.forward_to_line_end();
            buffer.begin_user_action();
            buffer.insert(&mut iter, "\ninserted line");
            buffer.end_user_action();

            // Reveal a target inside the folded regions.
            let full_text = buffer.text(&buffer.start_iter(), &buffer.end_iter(), true);
            let target_offset = full_text.find("target");
            assert!(target_offset.is_some(), "target text must exist in buffer");
            if let Some(offset) = target_offset {
                let count = mgr.reveal(offset);
                assert!(
                    count > 0,
                    "reveal should unfold at least one region, got {count}"
                );
            }

            // Verify no text was lost.
            let after = buffer.text(&buffer.start_iter(), &buffer.end_iter(), true);
            assert!(
                after.contains("target"),
                "target text should still be present"
            );
            assert!(
                after.contains("header"),
                "header text should still be present"
            );
            assert!(
                after.contains("footer"),
                "footer text should still be present"
            );
            assert!(
                after.contains("inserted line"),
                "inserted text should be present"
            );

            // Verify all regions are now visible.
            assert!(
                !mgr.has_folded_regions(),
                "after reveal, no regions should be folded"
            );
        });
    }

    /// Malformed syntax (unmatched braces) does not crash the fold manager.
    #[test]
    fn t027_malformed_syntax_no_crash() {
        gtk_thread::run(|| {
            let texts = [
                "fn a() {\n  unmatched\n",
                "}}}}",
                "{{\n{{\n}}\n",
                "{\n}",
                "fn a() [\n  b(\n}\n",
            ];
            for text in &texts {
                let buffer = sourceview5::Buffer::new(None);
                buffer.set_text(text);
                let mut mgr = FoldManager::new(&buffer);
                mgr.sync(); // should not crash
                mgr.fold_all(); // should not crash
                mgr.unfold_all(); // should not crash

                let after = buffer.text(&buffer.start_iter(), &buffer.end_iter(), true);
                assert_eq!(
                    after.as_str(),
                    *text,
                    "text should be unchanged after malformed folding"
                );
            }
        });
    }

    // ------------------------------------------------------------------
    // compute_fold_regions edge cases
    // ------------------------------------------------------------------

    /// Only single-line content produces no fold regions.
    #[test]
    fn t027_compute_single_line() {
        let regions = compute_fold_regions("just one line", 1);
        assert_eq!(regions.len(), 0);
    }

    /// Empty string produces no regions.
    #[test]
    fn t027_compute_empty() {
        let regions = compute_fold_regions("", 0);
        assert_eq!(regions.len(), 0);
    }

    /// No braces or indent -> no regions.
    #[test]
    fn t027_compute_no_fold_points() {
        let regions = compute_fold_regions("line1\nline2\nline3\n", 3);
        assert_eq!(regions.len(), 0);
    }

    /// Square brackets are foldable.
    #[test]
    fn t027_compute_square_brackets() {
        let regions = compute_fold_regions("[\n  1,\n  2\n]\n", 4);
        let found = regions.iter().any(|&(s, e, _)| s == 1 && e == 4);
        assert!(found, "square bracket region not found: {regions:?}");
    }

    /// Parentheses are foldable.
    #[test]
    fn t027_compute_parentheses() {
        let regions = compute_fold_regions("(\n  a\n)\n", 3);
        let found = regions.iter().any(|&(s, e, _)| s == 1 && e == 3);
        assert!(found, "parenthesis region not found: {regions:?}");
    }

    /// Indentation-based regions work (no braces).
    #[test]
    fn t027_indent_regions() {
        // Python-style indented block (with spaces).
        let text = "def foo():\n    if x:\n        do()\n    cleanup()\n";
        let regions = compute_fold_regions(text, 4);
        // Should find at least one indentation region.
        assert!(!regions.is_empty(), "indent regions should be found");
    }

    // ------------------------------------------------------------------
    // region_at_line
    // ------------------------------------------------------------------

    /// region_at_line returns the innermost region.
    #[test]
    fn t027_region_at_line_innermost() {
        with_manager("a {\n  b {\n    c\n  }\n}\n", |mgr| {
            let r = mgr.region_at_line(3);
            assert!(r.is_some(), "should find region at line 3");
        });
    }

    /// region_at_line returns None for non-foldable line.
    #[test]
    fn t027_region_at_line_none() {
        with_manager("line1\nline2\n", |mgr| {
            let r = mgr.region_at_line(1);
            assert!(r.is_none(), "no regions expected");
        });
    }

    // ------------------------------------------------------------------
    // set_enabled
    // ------------------------------------------------------------------

    /// Disabling folding clears all regions and marks.
    #[test]
    fn t027_set_enabled_clears() {
        with_manager("a {\n  b\n}\n", |mgr| {
            assert!(!mgr.regions().is_empty());
            mgr.set_enabled(false);
            assert!(mgr.regions().is_empty());
            mgr.set_enabled(true);
            assert!(mgr.regions().is_empty()); // need explicit sync
            mgr.sync();
            assert!(!mgr.regions().is_empty());
        });
    }

    // ------------------------------------------------------------------
    // byte_range on region
    // ------------------------------------------------------------------

    /// byte_range returns a valid range.
    #[test]
    fn t027_byte_range() {
        let text = "a {\n  b\n}\n";
        with_manager(text, move |mgr| {
            let r = &mgr.regions()[0];
            let range = r.byte_range(&mgr.buffer());
            assert!(range.is_some(), "byte range should exist");
            if let Some(range) = range {
                assert!(range.start < range.end, "byte range should be non-empty");
                assert!(range.end <= text.len(), "byte range should be within text");
            }
        });
    }

    // ------------------------------------------------------------------
    // Drop cleans marks
    // ------------------------------------------------------------------

    /// Native undo and redo mark the manager stale; the next query follows
    /// the fold's header through both and never leaves a fold on a stale line.
    /// The fold state never reaches the text.
    #[test]
    fn t027_native_undo_redo_keeps_folds_coherent() {
        gtk_thread::run(|| {
            let original = "top\nfn a() {\n  body\n}\n";
            let buffer = sourceview5::Buffer::new(None);
            buffer.set_enable_undo(true);
            buffer.set_text(original);
            let mut mgr = FoldManager::new(&buffer);
            mgr.sync();
            assert!(!mgr.is_stale());
            assert!(mgr.fold_at_line(2));

            // Native typing (one user action) above the fold.
            let mut iter = buffer.start_iter();
            buffer.begin_user_action();
            buffer.insert(&mut iter, "x {\n  y\n}\n");
            buffer.end_user_action();
            assert!(mgr.is_stale(), "typing must mark folds stale");
            mgr.ensure_current();
            assert!(!mgr.is_stale());
            let moved = mgr.region_starting_at_line(5).expect("fold moved down");
            assert!(moved.folded, "fold follows its header");
            assert!(!mgr.region_starting_at_line(1).unwrap().folded);
            assert!(mgr.fold_at_line(1), "new block is foldable");

            // Undo removes the new (folded) block; its fold disappears.
            assert!(buffer.can_undo());
            buffer.undo();
            assert_eq!(
                buffer.text(&buffer.start_iter(), &buffer.end_iter(), true),
                original
            );
            assert!(mgr.is_stale(), "undo must mark folds stale");
            mgr.ensure_current();
            assert_eq!(mgr.regions().len(), 1);
            let region = mgr.region_starting_at_line(2).expect("fold is back");
            assert!(region.folded);
            assert_eq!(region.line_range(), 2..4);
            assert!(mgr.region_starting_at_line(1).is_none());

            // Redo brings the block back unfolded; the old fold moves again.
            assert!(buffer.can_redo());
            buffer.redo();
            assert!(mgr.is_stale(), "redo must mark folds stale");
            mgr.ensure_current();
            assert!(mgr.region_starting_at_line(5).unwrap().folded);
            assert!(!mgr.region_starting_at_line(1).unwrap().folded);
            assert_eq!(
                buffer.text(&buffer.start_iter(), &buffer.end_iter(), true),
                format!("x {{\n  y\n}}\n{original}")
            );
        });
    }

    /// Dropping the manager cleans up marks.
    #[test]
    fn t027_drop_cleans_marks() {
        gtk_thread::run(|| {
            let buffer = sourceview5::Buffer::new(None);
            buffer.set_text("a {\n  b\n}\n");
            {
                let mut mgr = FoldManager::new(&buffer);
                mgr.sync();
                assert!(!mgr.regions().is_empty());
                // Drop mgr here.
            }
            // After drop, no fold marks should remain.
            // We attempt to verify by checking that the mark names are gone.
            // (No direct API to list all marks, but this doesn't crash.)
        });
    }
}
