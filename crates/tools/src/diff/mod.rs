//! Read-only, line-oriented side-by-side document comparison.
//!
//! [`diff`] compares two immutable UTF-8 snapshots (two open documents, or a
//! document and an external revision) and returns one immutable [`Diff`]
//! change model. Neither input is ever modified, and line endings and bytes
//! outside the compared lines are never rewritten.
//!
//! The model contains:
//!
//! * [`SourceLine`] values with zero-based line numbers and both content and
//!   whole-line UTF-8 byte ranges into the original input, so a UI can link a
//!   diff row back to the source line it came from;
//! * [`SideBySideRow`] rows aligned left/right for display;
//! * contiguous [`Change`] hunks with [`ChangeKind::Insert`],
//!   [`ChangeKind::Delete`] or [`ChangeKind::Modify`], plus previous/next
//!   navigation (`Diff::next_change_from_row`,
//!   `Diff::previous_change_from_row`, [`ChangeCursor`]).
//!
//! Diff work is bounded by [`DiffOptions::max_cells`] and
//! [`DiffOptions::max_lines`]. Common prefixes and suffixes are removed first,
//! so identical files of any size complete in linear time without building a
//! matrix. If the remaining middle is too large, the comparison falls back to
//! a clearly marked approximate change (`Diff::limited`) that still visits
//! every line in order. Callers that may abandon work can pass the shared
//! [`rustpad_search::Cancellation`] token to
//! [`diff_with_cancellation`].
//!
//! Line *contents* are compared; CRLF, LF and lone CR terminators are parsed
//! and preserved in the byte ranges rather than being folded into the text.

use std::fmt;
use std::ops::Range;

use rustpad_search::Cancellation;

/// Default upper bound on the number of lines in one side of a middle hunk.
pub const DEFAULT_MAX_LINES: usize = 200_000;
/// Default upper bound on the LCS table size (left lines × right lines).
pub const DEFAULT_MAX_CELLS: usize = 4_000_000;

/// Limits for one comparison. Work is driven by the document size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiffOptions {
    /// Maximum number of lines in either side of the differing middle region.
    pub max_lines: usize,
    /// Maximum number of cells in the LCS table (middle left × middle right).
    pub max_cells: usize,
}

impl Default for DiffOptions {
    fn default() -> Self {
        Self {
            max_lines: DEFAULT_MAX_LINES,
            max_cells: DEFAULT_MAX_CELLS,
        }
    }
}

impl DiffOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_max_lines(mut self, max_lines: usize) -> Self {
        self.max_lines = max_lines;
        self
    }

    pub fn with_max_cells(mut self, max_cells: usize) -> Self {
        self.max_cells = max_cells;
        self
    }
}

/// Why a comparison stopped early. Only cancellation can fail; size limits
/// produce a complete, marked-as-limited [`Diff`] instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffError {
    Cancelled,
}

impl fmt::Display for DiffError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DiffError::Cancelled => out.write_str("document comparison cancelled"),
        }
    }
}

impl std::error::Error for DiffError {}

/// Which source document a line or row position belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DiffSide {
    Left,
    Right,
}

/// Short alias used by callers that talk about the previous/next revision.
pub type Side = DiffSide;

/// One logical source line in an immutable input snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceLine {
    /// Zero-based line number in the source document.
    pub line: usize,
    /// Line content without its line terminator (`\r\n`, `\n` or `\r`).
    pub text: String,
    /// UTF-8 byte range of `text` in the source document.
    pub range: Range<usize>,
    /// UTF-8 byte range including the original line terminator, if any.
    pub full_range: Range<usize>,
}

impl SourceLine {
    /// One-based line number for display.
    pub fn number(&self) -> usize {
        self.line + 1
    }

    /// The content byte range (excluding the line terminator).
    pub fn text_range(&self) -> Range<usize> {
        self.range.clone()
    }

    /// The whole-line byte range (including the original terminator).
    pub fn whole_range(&self) -> Range<usize> {
        self.full_range.clone()
    }
}

/// What kind of change a row or hunk represents.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChangeKind {
    /// Both documents have the same line at this position.
    Equal,
    /// Lines exist only in the right (new/external) document.
    Insert,
    /// Lines exist only in the left (old/current) document.
    Delete,
    /// Both sides have lines here, but their contents differ.
    Modify,
}

impl ChangeKind {
    /// Alias for [`ChangeKind::Modify`], matching terminology that calls a
    /// modified hunk a replacement.
    #[allow(non_upper_case_globals)]
    pub const Replace: Self = Self::Modify;

    pub fn label(self) -> &'static str {
        match self {
            ChangeKind::Equal => "equal",
            ChangeKind::Insert => "insertion",
            ChangeKind::Delete => "deletion",
            ChangeKind::Modify => "modification",
        }
    }

    pub fn is_change(self) -> bool {
        !matches!(self, ChangeKind::Equal)
    }
}

/// One aligned row of a side-by-side comparison.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SideBySideRow {
    /// Left source line, or `None` when this row was inserted on the right.
    pub left: Option<SourceLine>,
    /// Right source line, or `None` when this row was deleted from the left.
    pub right: Option<SourceLine>,
    /// Row classification.
    pub kind: ChangeKind,
    /// Index into [`Diff::changes`] for non-equal rows.
    pub change: Option<usize>,
}

impl SideBySideRow {
    pub fn left_number(&self) -> Option<usize> {
        self.left.as_ref().map(SourceLine::number)
    }

    pub fn right_number(&self) -> Option<usize> {
        self.right.as_ref().map(SourceLine::number)
    }

    pub fn is_change(&self) -> bool {
        self.kind.is_change()
    }
}

/// A contiguous hunk of changes between two equal regions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    /// Position in [`Diff::changes`].
    pub index: usize,
    /// Overall hunk classification.
    pub kind: ChangeKind,
    /// Row range in [`Diff::rows`] covered by this hunk.
    pub rows: Range<usize>,
    /// Zero-based half-open range of affected left lines. For a pure
    /// insertion this is an empty range at the insertion point.
    pub left_lines: Range<usize>,
    /// Zero-based half-open range of affected right lines. For a pure
    /// deletion this is an empty range at the deletion point.
    pub right_lines: Range<usize>,
    /// Whole-line byte range in the left document, or `None` for a pure
    /// insertion.
    pub left_range: Option<Range<usize>>,
    /// Whole-line byte range in the right document, or `None` for a pure
    /// deletion.
    pub right_range: Option<Range<usize>>,
}

impl Change {
    /// The first diff row of this hunk.
    pub fn first_row(&self) -> usize {
        self.rows.start
    }

    /// The left insertion point or first affected left line (zero-based).
    pub fn left_line(&self) -> usize {
        self.left_lines.start
    }

    /// The right insertion point or first affected right line (zero-based).
    pub fn right_line(&self) -> usize {
        self.right_lines.start
    }
}

/// The immutable result of comparing two snapshots.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diff {
    /// All left source lines, in order.
    pub left_lines: Vec<SourceLine>,
    /// All right source lines, in order.
    pub right_lines: Vec<SourceLine>,
    /// Side-by-side rows covering both documents in order.
    pub rows: Vec<SideBySideRow>,
    /// Contiguous change hunks in row order.
    pub changes: Vec<Change>,
    /// True when document size limits prevented a full LCS comparison. The
    /// rows are still complete and ordered, but the middle differs as one
    /// approximate replace hunk.
    pub limited: bool,
    /// True when the two input byte strings are exactly equal.
    pub byte_identical: bool,
    /// Byte length of the left input.
    pub left_bytes: usize,
    /// Byte length of the right input.
    pub right_bytes: usize,
    left_to_row: Vec<usize>,
    right_to_row: Vec<usize>,
}

impl Diff {
    /// True when there are no line-content changes. Line-ending style alone is
    /// not reported as a change; use [`Diff::byte_identical`] for exact byte
    /// equality.
    pub fn is_identical(&self) -> bool {
        self.changes.is_empty()
    }

    pub fn has_changes(&self) -> bool {
        !self.changes.is_empty()
    }

    pub fn change_count(&self) -> usize {
        self.changes.len()
    }

    pub fn change(&self, index: usize) -> Option<&Change> {
        self.changes.get(index)
    }

    /// The side-by-side rows belonging to one change hunk.
    pub fn rows_for_change(&self, index: usize) -> Option<&[SideBySideRow]> {
        let change = self.changes.get(index)?;
        self.rows.get(change.rows.clone())
    }

    pub fn row(&self, index: usize) -> Option<&SideBySideRow> {
        self.rows.get(index)
    }

    pub fn source_line(&self, side: DiffSide, line: usize) -> Option<&SourceLine> {
        match side {
            DiffSide::Left => self.left_lines.get(line),
            DiffSide::Right => self.right_lines.get(line),
        }
    }

    /// Link a source line in either document to its side-by-side row.
    pub fn locate_row(&self, side: DiffSide, line: usize) -> Option<usize> {
        let map = match side {
            DiffSide::Left => &self.left_to_row,
            DiffSide::Right => &self.right_to_row,
        };
        map.get(line).copied()
    }

    /// The change hunk containing a diff row, if any.
    pub fn change_at_row(&self, row: usize) -> Option<usize> {
        self.rows.get(row).and_then(|row| row.change)
    }

    /// Index of the next change hunk starting after `row`.
    pub fn next_change_from_row(&self, row: usize) -> Option<usize> {
        let index = self
            .changes
            .partition_point(|change| change.rows.start <= row);
        (index < self.changes.len()).then_some(index)
    }

    /// Index of the previous change hunk ending at or before `row`.
    pub fn previous_change_from_row(&self, row: usize) -> Option<usize> {
        let index = self
            .changes
            .partition_point(|change| change.rows.end <= row);
        index.checked_sub(1)
    }

    /// Index of the next change relative to a raw change index.
    pub fn next_change_index(&self, current: Option<usize>) -> Option<usize> {
        match current {
            None => (!self.changes.is_empty()).then_some(0),
            Some(index) => (index + 1 < self.changes.len()).then_some(index + 1),
        }
    }

    /// Index of the previous change relative to a raw change index.
    pub fn previous_change_index(&self, current: Option<usize>) -> Option<usize> {
        match current {
            None => self.changes.len().checked_sub(1),
            Some(index) => index.checked_sub(1),
        }
    }

    /// A short status label suitable for a status bar.
    pub fn status_message(&self) -> String {
        let count = self.changes.len();
        let base = match count {
            0 => "No differences".to_owned(),
            1 => "1 change".to_owned(),
            n => format!("{n} changes"),
        };
        if self.limited && count > 0 {
            format!("{base} (document too large for a full line comparison)")
        } else {
            base
        }
    }
}

/// Alias for callers treating the model as a complete line diff result.
pub type LineDiff = Diff;

/// Compare two immutable UTF-8 snapshots with default limits.
pub fn diff(left: &str, right: &str) -> Diff {
    diff_with_options(left, right, &DiffOptions::default())
}

/// Alias for [`diff`].
pub fn compare(left: &str, right: &str) -> Diff {
    diff(left, right)
}

/// Compare against an optional external revision. A missing revision (for
/// example a file deleted on disk) shows every left line as a deletion.
pub fn compare_optional(left: &str, right: Option<&str>) -> Diff {
    diff(left, right.unwrap_or(""))
}

/// Compare two snapshots with explicit size limits, without cancellation.
pub fn diff_with_options(left: &str, right: &str, options: &DiffOptions) -> Diff {
    compute(left, right, options, None)
        .expect("comparison without a cancellation token cannot fail")
}

/// Compare two snapshots and honour a shared cancellation token.
pub fn diff_with_cancellation(
    left: &str,
    right: &str,
    options: &DiffOptions,
    cancellation: &Cancellation,
) -> Result<Diff, DiffError> {
    compute(left, right, options, Some(cancellation))
}

/// Cancellable alias for [`diff_with_cancellation`].
pub fn try_diff(
    left: &str,
    right: &str,
    options: &DiffOptions,
    cancellation: &Cancellation,
) -> Result<Diff, DiffError> {
    diff_with_cancellation(left, right, options, cancellation)
}

/// Stateful previous/next change navigation over an immutable [`Diff`].
#[derive(Clone, Debug)]
pub struct ChangeCursor<'a> {
    diff: &'a Diff,
    current: Option<usize>,
}

impl<'a> ChangeCursor<'a> {
    pub fn new(diff: &'a Diff) -> Self {
        Self {
            diff,
            current: None,
        }
    }

    pub fn current_index(&self) -> Option<usize> {
        self.current
    }

    pub fn current(&self) -> Option<&'a Change> {
        self.current.and_then(|index| self.diff.change(index))
    }

    /// The first row of the current change, for scrolling the diff view.
    pub fn current_row(&self) -> Option<usize> {
        self.current().map(Change::first_row)
    }

    /// Jump to the last change, or the change before the current one. At the
    /// start the cursor stays on the first change and returns `None`.
    pub fn previous(&mut self) -> Option<&'a Change> {
        match self.diff.previous_change_index(self.current) {
            Some(index) => {
                self.current = Some(index);
                self.current()
            }
            None => None,
        }
    }

    /// Next change with wrap-around for keyboard navigation.
    pub fn next_wrapping(&mut self) -> Option<&'a Change> {
        let len = self.diff.changes.len();
        if len == 0 {
            return None;
        }
        let index = match self.current {
            None => 0,
            Some(index) => (index + 1) % len,
        };
        self.current = Some(index);
        self.current()
    }

    /// Previous change with wrap-around for keyboard navigation.
    pub fn previous_wrapping(&mut self) -> Option<&'a Change> {
        let len = self.diff.changes.len();
        if len == 0 {
            return None;
        }
        let index = match self.current {
            None => len - 1,
            Some(index) => (index + len - 1) % len,
        };
        self.current = Some(index);
        self.current()
    }

    /// Select a specific change index, leaving the cursor unchanged on an
    /// invalid index.
    pub fn select(&mut self, index: usize) -> Option<&'a Change> {
        if index < self.diff.changes.len() {
            self.current = Some(index);
            self.current()
        } else {
            None
        }
    }
}

impl<'a> Iterator for ChangeCursor<'a> {
    type Item = &'a Change;

    /// Advance to the first change, or the change after the current one. At
    /// the end the cursor stays on the last change and returns `None`.
    fn next(&mut self) -> Option<&'a Change> {
        match self.diff.next_change_index(self.current) {
            Some(index) => {
                self.current = Some(index);
                self.current()
            }
            None => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Implementation
// ---------------------------------------------------------------------------

fn check(cancellation: Option<&Cancellation>) -> Result<(), DiffError> {
    match cancellation {
        Some(token) if token.is_cancelled() => Err(DiffError::Cancelled),
        _ => Ok(()),
    }
}

fn split_lines(
    text: &str,
    cancellation: Option<&Cancellation>,
) -> Result<Vec<SourceLine>, DiffError> {
    let bytes = text.as_bytes();
    let mut lines = Vec::new();
    let mut start = 0;
    let mut line_number: usize = 0;
    while start < bytes.len() {
        if line_number.is_multiple_of(4096) {
            check(cancellation)?;
        }
        let mut index = start;
        let (content_end, full_end) = loop {
            if index >= bytes.len() {
                break (bytes.len(), bytes.len());
            }
            match bytes[index] {
                b'\r' => {
                    let end = if index + 1 < bytes.len() && bytes[index + 1] == b'\n' {
                        index + 2
                    } else {
                        index + 1
                    };
                    break (index, end);
                }
                b'\n' => break (index, index + 1),
                _ => index += 1,
            }
        };
        lines.push(SourceLine {
            line: line_number,
            text: text[start..content_end].to_owned(),
            range: start..content_end,
            full_range: start..full_end,
        });
        start = full_end;
        line_number += 1;
    }
    check(cancellation)?;
    Ok(lines)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Equal(usize, usize),
    Delete(usize),
    Insert(usize),
}

fn compute(
    left: &str,
    right: &str,
    options: &DiffOptions,
    cancellation: Option<&Cancellation>,
) -> Result<Diff, DiffError> {
    check(cancellation)?;
    let left_lines = split_lines(left, cancellation)?;
    let right_lines = split_lines(right, cancellation)?;
    let n = left_lines.len();
    let m = right_lines.len();

    // Common prefix and suffix keep identical/near-identical large files
    // linear without consulting the cell limit.
    let min_len = n.min(m);
    let mut prefix = 0;
    while prefix < min_len && left_lines[prefix].text == right_lines[prefix].text {
        prefix += 1;
        if prefix.is_multiple_of(4096) {
            check(cancellation)?;
        }
    }
    let mut suffix = 0;
    while suffix < min_len - prefix
        && left_lines[n - 1 - suffix].text == right_lines[m - 1 - suffix].text
    {
        suffix += 1;
        if suffix.is_multiple_of(4096) {
            check(cancellation)?;
        }
    }

    let left_mid_start = prefix;
    let left_mid_end = n - suffix;
    let right_mid_start = prefix;
    let right_mid_end = m - suffix;
    let mid_n = left_mid_end - left_mid_start;
    let mid_m = right_mid_end - right_mid_start;

    let mut limited = false;
    let mut ops = Vec::with_capacity(mid_n + mid_m + prefix + suffix);
    for index in 0..prefix {
        ops.push(Op::Equal(index, index));
    }

    let cells = mid_n.checked_mul(mid_m);
    let over_bounds = mid_n > options.max_lines || mid_m > options.max_lines;
    let over_cells = cells.is_none_or(|cells| cells > options.max_cells);

    if mid_n == 0 || mid_m == 0 {
        // A pure insertion/deletion is exact regardless of the cell limit.
        for line in left_mid_start..left_mid_end {
            ops.push(Op::Delete(line));
        }
        for line in right_mid_start..right_mid_end {
            ops.push(Op::Insert(line));
        }
    } else if over_bounds || over_cells {
        // Fall back to one replace hunk over the differing middle. Rows still
        // cover every line in order, and the limitation is explicit.
        limited = true;
        for line in left_mid_start..left_mid_end {
            ops.push(Op::Delete(line));
        }
        for line in right_mid_start..right_mid_end {
            ops.push(Op::Insert(line));
        }
    } else {
        let stride = mid_m + 1;
        let size = (mid_n + 1) * stride;
        let mut lcs = vec![0u32; size];
        for i in (0..mid_n).rev() {
            check(cancellation)?;
            let left_line = &left_lines[left_mid_start + i].text;
            let row = i * stride;
            let next_row = (i + 1) * stride;
            for j in (0..mid_m).rev() {
                let value = if left_line == &right_lines[right_mid_start + j].text {
                    lcs[next_row + j + 1] + 1
                } else {
                    lcs[next_row + j].max(lcs[row + j + 1])
                };
                lcs[row + j] = value;
            }
        }
        let mut i = 0;
        let mut j = 0;
        while i < mid_n && j < mid_m {
            if left_lines[left_mid_start + i].text == right_lines[right_mid_start + j].text {
                ops.push(Op::Equal(left_mid_start + i, right_mid_start + j));
                i += 1;
                j += 1;
            } else if lcs[(i + 1) * stride + j] >= lcs[i * stride + j + 1] {
                ops.push(Op::Delete(left_mid_start + i));
                i += 1;
            } else {
                ops.push(Op::Insert(right_mid_start + j));
                j += 1;
            }
        }
        while i < mid_n {
            ops.push(Op::Delete(left_mid_start + i));
            i += 1;
        }
        while j < mid_m {
            ops.push(Op::Insert(right_mid_start + j));
            j += 1;
        }
    }

    for offset in 0..suffix {
        ops.push(Op::Equal(n - suffix + offset, m - suffix + offset));
    }

    build_diff(
        left,
        right,
        left_lines,
        right_lines,
        ops,
        limited,
        cancellation,
    )
}

fn build_diff(
    left: &str,
    right: &str,
    left_lines: Vec<SourceLine>,
    right_lines: Vec<SourceLine>,
    ops: Vec<Op>,
    limited: bool,
    cancellation: Option<&Cancellation>,
) -> Result<Diff, DiffError> {
    let mut rows = Vec::new();
    let mut changes = Vec::new();
    let mut left_to_row = vec![0usize; left_lines.len()];
    let mut right_to_row = vec![0usize; right_lines.len()];
    let mut next_left = 0usize;
    let mut next_right = 0usize;
    let mut op_index = 0usize;

    while op_index < ops.len() {
        if op_index.is_multiple_of(4096) {
            check(cancellation)?;
        }
        match ops[op_index] {
            Op::Equal(left_line, right_line) => {
                let row_index = rows.len();
                rows.push(SideBySideRow {
                    left: Some(left_lines[left_line].clone()),
                    right: Some(right_lines[right_line].clone()),
                    kind: ChangeKind::Equal,
                    change: None,
                });
                left_to_row[left_line] = row_index;
                right_to_row[right_line] = row_index;
                next_left = left_line + 1;
                next_right = right_line + 1;
                op_index += 1;
            }
            _ => {
                let hunk_left_start = next_left;
                let hunk_right_start = next_right;
                let row_start = rows.len();
                let mut deletions = Vec::new();
                let mut insertions = Vec::new();
                while op_index < ops.len() {
                    match ops[op_index] {
                        Op::Equal(_, _) => break,
                        Op::Delete(line) => {
                            deletions.push(line);
                            next_left = line + 1;
                        }
                        Op::Insert(line) => {
                            insertions.push(line);
                            next_right = line + 1;
                        }
                    }
                    op_index += 1;
                }

                let change_index = changes.len();
                let kind = match (deletions.is_empty(), insertions.is_empty()) {
                    (true, false) => ChangeKind::Insert,
                    (false, true) => ChangeKind::Delete,
                    (false, false) => ChangeKind::Modify,
                    (true, true) => unreachable!("hunk must contain a change"),
                };
                let left_range_lines = if deletions.is_empty() {
                    hunk_left_start..hunk_left_start
                } else {
                    deletions[0]..deletions[deletions.len() - 1] + 1
                };
                let right_range_lines = if insertions.is_empty() {
                    hunk_right_start..hunk_right_start
                } else {
                    insertions[0]..insertions[insertions.len() - 1] + 1
                };

                let paired = deletions.len().max(insertions.len());
                for index in 0..paired {
                    let left_line = deletions.get(index).copied();
                    let right_line = insertions.get(index).copied();
                    let row_kind = match (left_line, right_line) {
                        (Some(_), Some(_)) => ChangeKind::Modify,
                        (Some(_), None) => ChangeKind::Delete,
                        (None, Some(_)) => ChangeKind::Insert,
                        (None, None) => unreachable!("pairing loop is non-empty"),
                    };
                    let row_index = rows.len();
                    if let Some(line) = left_line {
                        left_to_row[line] = row_index;
                    }
                    if let Some(line) = right_line {
                        right_to_row[line] = row_index;
                    }
                    rows.push(SideBySideRow {
                        left: left_line.map(|line| left_lines[line].clone()),
                        right: right_line.map(|line| right_lines[line].clone()),
                        kind: row_kind,
                        change: Some(change_index),
                    });
                }

                let left_range = (!left_range_lines.is_empty()).then(|| {
                    let start = left_lines[left_range_lines.start].range.start;
                    let end = left_lines[left_range_lines.end - 1].full_range.end;
                    start..end
                });
                let right_range = (!right_range_lines.is_empty()).then(|| {
                    let start = right_lines[right_range_lines.start].range.start;
                    let end = right_lines[right_range_lines.end - 1].full_range.end;
                    start..end
                });
                changes.push(Change {
                    index: change_index,
                    kind,
                    rows: row_start..rows.len(),
                    left_lines: left_range_lines,
                    right_lines: right_range_lines,
                    left_range,
                    right_range,
                });
            }
        }
    }

    check(cancellation)?;
    Ok(Diff {
        left_lines,
        right_lines,
        rows,
        changes,
        limited,
        byte_identical: left == right,
        left_bytes: left.len(),
        right_bytes: right.len(),
        left_to_row,
        right_to_row,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t071_known_insert_delete_modify_positions() {
        let left = "one\ntwo\nthree\nfour\nfive\nsix\n";
        let right = "one\nTWO\nthree\nfive\nsix\nseven\n";
        let diff = diff(left, right);

        assert!(!diff.is_identical());
        assert!(!diff.limited);
        assert!(!diff.byte_identical);
        assert_eq!(diff.change_count(), 3);
        assert_eq!(diff.status_message(), "3 changes");

        // Modification at left line 2 / right line 2 (zero-based line 1).
        let modified = &diff.changes[0];
        assert_eq!(modified.kind, ChangeKind::Modify);
        assert_eq!(modified.left_lines, 1..2);
        assert_eq!(modified.right_lines, 1..2);
        assert_eq!(
            modified.left_range.as_ref().map(|r| &left[r.clone()]),
            Some("two\n")
        );
        assert_eq!(
            modified.right_range.as_ref().map(|r| &right[r.clone()]),
            Some("TWO\n")
        );
        let row = &diff.rows[modified.rows.start];
        assert_eq!(row.kind, ChangeKind::Modify);
        assert_eq!(row.left.as_ref().unwrap().text, "two");
        assert_eq!(row.right.as_ref().unwrap().text, "TWO");
        assert_eq!((row.left_number(), row.right_number()), (Some(2), Some(2)));
        assert_eq!(row.change, Some(0));

        // Deletion at left line 4 (zero-based 3), no right line.
        let deleted = &diff.changes[1];
        assert_eq!(deleted.kind, ChangeKind::Delete);
        assert_eq!(deleted.left_lines, 3..4);
        assert_eq!(deleted.right_lines, 3..3);
        assert_eq!(
            deleted.left_range.as_ref().map(|r| &left[r.clone()]),
            Some("four\n")
        );
        assert_eq!(deleted.right_range, None);
        let row = &diff.rows[deleted.rows.start];
        assert_eq!(row.kind, ChangeKind::Delete);
        assert_eq!(row.left.as_ref().unwrap().text, "four");
        assert!(row.right.is_none());
        assert_eq!(row.left_number(), Some(4));

        // Insertion after left line 6 (zero-based anchor 6), right line 6.
        let inserted = &diff.changes[2];
        assert_eq!(inserted.kind, ChangeKind::Insert);
        assert_eq!(inserted.left_lines, 6..6);
        assert_eq!(inserted.right_lines, 5..6);
        assert_eq!(inserted.left_range, None);
        assert_eq!(
            inserted.right_range.as_ref().map(|r| &right[r.clone()]),
            Some("seven\n")
        );
        let row = &diff.rows[inserted.rows.start];
        assert_eq!(row.kind, ChangeKind::Insert);
        assert!(row.left.is_none());
        assert_eq!(row.right.as_ref().unwrap().text, "seven");
        assert_eq!(row.right_number(), Some(6));

        // Every source line appears exactly once and in order on both sides.
        let left_seen: Vec<_> = diff
            .rows
            .iter()
            .filter_map(|row| row.left.as_ref().map(|line| line.line))
            .collect();
        assert_eq!(left_seen, (0..diff.left_lines.len()).collect::<Vec<_>>());
        let right_seen: Vec<_> = diff
            .rows
            .iter()
            .filter_map(|row| row.right.as_ref().map(|line| line.line))
            .collect();
        assert_eq!(right_seen, (0..diff.right_lines.len()).collect::<Vec<_>>());

        // Inputs are untouched (the model only borrowed them).
        assert_eq!(left, "one\ntwo\nthree\nfour\nfive\nsix\n");
        assert_eq!(right, "one\nTWO\nthree\nfive\nsix\nseven\n");
    }

    #[test]
    fn t071_identical_files_and_empty_documents_are_graceful() {
        let diff = super::diff("same\ntext\n", "same\ntext\n");
        assert!(diff.is_identical());
        assert!(!diff.has_changes());
        assert_eq!(diff.change_count(), 0);
        assert!(!diff.limited);
        assert!(diff.byte_identical);
        assert_eq!(diff.status_message(), "No differences");
        assert!(diff.rows.iter().all(|row| row.kind == ChangeKind::Equal));
        assert_eq!(diff.rows.len(), 2);
        assert!(diff.change_at_row(0).is_none());
        assert_eq!(diff.next_change_from_row(0), None);
        assert_eq!(diff.previous_change_from_row(0), None);
        assert_eq!(diff.next_change_index(None), None);
        assert_eq!(diff.previous_change_index(None), None);
        let mut cursor = ChangeCursor::new(&diff);
        assert!(cursor.next().is_none());
        assert!(cursor.previous().is_none());
        assert!(cursor.next_wrapping().is_none());
        assert!(cursor.previous_wrapping().is_none());

        // Two empty documents.
        let empty = super::diff("", "");
        assert!(empty.is_identical());
        assert!(empty.rows.is_empty());
        assert!(empty.changes.is_empty());
        assert_eq!(empty.status_message(), "No differences");

        // Empty vs non-empty is one pure insertion / deletion.
        let insert = super::diff("", "new\n");
        assert_eq!(insert.change_count(), 1);
        assert_eq!(insert.changes[0].kind, ChangeKind::Insert);
        assert_eq!(insert.changes[0].left_lines, 0..0);
        assert_eq!(insert.changes[0].right_lines, 0..1);
        let delete = super::diff("old\n", "");
        assert_eq!(delete.changes[0].kind, ChangeKind::Delete);
        assert_eq!(delete.changes[0].left_lines, 0..1);
        assert_eq!(delete.changes[0].right_lines, 0..0);

        // A large identical file never hits the LCS table limit.
        let large = "line\n".repeat(10_000);
        let options = DiffOptions::new().with_max_cells(1).with_max_lines(1);
        let fast = diff_with_options(&large, &large, &options);
        assert!(fast.is_identical());
        assert!(!fast.limited);
    }

    #[test]
    fn t071_previous_and_next_change_navigation() {
        let diff = super::diff("a\nb\nc\nd\ne\n", "a\nB\nc\nd\nE\nf\n");
        // Row 0: a, row 1: b -> B, rows 2-3: c/d, rows 4-5: e -> E and f.
        assert_eq!(diff.change_count(), 2);
        assert_eq!(diff.changes[0].rows, 1..2);
        assert_eq!(diff.changes[1].rows, 4..6);

        assert_eq!(diff.change_at_row(0), None);
        assert_eq!(diff.change_at_row(1), Some(0));
        assert_eq!(diff.change_at_row(2), None);
        assert_eq!(diff.change_at_row(4), Some(1));
        assert_eq!(diff.change_at_row(5), Some(1));

        // Row-driven navigation finds the next/previous hunk.
        assert_eq!(diff.next_change_from_row(0), Some(0));
        assert_eq!(diff.next_change_from_row(1), Some(1));
        assert_eq!(diff.next_change_from_row(5), None);
        assert_eq!(diff.previous_change_from_row(5), Some(0));
        assert_eq!(diff.previous_change_from_row(1), None);
        assert_eq!(diff.previous_change_from_row(2), Some(0));

        let mut cursor = ChangeCursor::new(&diff);
        assert_eq!(cursor.current_index(), None);
        assert_eq!(cursor.next().unwrap().index, 0);
        assert_eq!(cursor.current_row(), Some(1));
        assert_eq!(cursor.next().unwrap().index, 1);
        assert!(cursor.next().is_none(), "stays at the end without wrapping");
        assert_eq!(cursor.current_index(), Some(1));
        assert_eq!(cursor.previous().unwrap().index, 0);
        assert!(cursor.previous().is_none(), "stays at the start");
        assert_eq!(cursor.current_index(), Some(0));
        assert_eq!(cursor.next_wrapping().unwrap().index, 1);
        assert_eq!(cursor.next_wrapping().unwrap().index, 0);
        assert_eq!(cursor.previous_wrapping().unwrap().index, 1);
        assert_eq!(cursor.select(0).unwrap().index, 0);
        assert!(cursor.select(99).is_none());
        assert_eq!(cursor.current_index(), Some(0));
    }

    #[test]
    fn t071_source_line_links_cover_original_utf8_and_crlf_bytes() {
        let left = "başlık 😀\r\nikinci\r\nüçüncü";
        let right = "başlık 😀\r\nİKİNCİ\r\nüçüncü\r\nson";
        let diff = super::diff(left, right);

        // Every parsed line points at its exact content and full byte range,
        // including multi-byte scalars and CRLF terminators.
        for (side, source, lines) in [
            (DiffSide::Left, left, &diff.left_lines),
            (DiffSide::Right, right, &diff.right_lines),
        ] {
            for (index, line) in lines.iter().enumerate() {
                assert_eq!(line.line, index);
                assert_eq!(line.number(), index + 1);
                assert_eq!(&source[line.range.clone()], line.text.as_str());
                assert!(!line.text.ends_with('\r'));
                assert!(!line.text.ends_with('\n'));
                let full = &source[line.full_range.clone()];
                let expected_ending = if index + 1 < lines.len() {
                    "\r\n"
                } else if source.ends_with('\n') {
                    "\n"
                } else {
                    ""
                };
                assert_eq!(full, format!("{}{expected_ending}", line.text).as_str());
                assert_eq!(diff.source_line(side, index), Some(line));
            }
        }
        assert_eq!(diff.left_lines[0].range, 0.."başlık 😀".len());
        assert_eq!(diff.left_lines[0].full_range, 0.."başlık 😀\r\n".len());
        assert_eq!(diff.left_lines[2].full_range, {
            let start = "başlık 😀\r\nikinci\r\n".len();
            start..left.len()
        });

        // Row lookup links every source line back to its aligned row.
        for (side, source) in [(DiffSide::Left, left), (DiffSide::Right, right)] {
            let count = match side {
                DiffSide::Left => diff.left_lines.len(),
                DiffSide::Right => diff.right_lines.len(),
            };
            for line in 0..count {
                let row_index = diff.locate_row(side, line).unwrap();
                let row = &diff.rows[row_index];
                let cell = match side {
                    DiffSide::Left => row.left.as_ref().unwrap(),
                    DiffSide::Right => row.right.as_ref().unwrap(),
                };
                assert_eq!(cell.line, line);
                assert_eq!(&source[cell.range.clone()], cell.text.as_str());
            }
            assert_eq!(diff.locate_row(side, count), None);
        }

        // The modification hunk links to the original modified lines only.
        let change = &diff.changes[0];
        assert_eq!(change.kind, ChangeKind::Modify);
        assert_eq!(&left[change.left_range.clone().unwrap()], "ikinci\r\n");
        assert_eq!(&right[change.right_range.clone().unwrap()], "İKİNCİ\r\n");
        assert_eq!(diff.changes[1].kind, ChangeKind::Insert);
        assert_eq!(diff.changes[1].left_range, None);
        assert_eq!(&right[diff.changes[1].right_range.clone().unwrap()], "son");
    }

    #[test]
    fn t071_size_limit_marks_approximate_diff_and_visits_every_line() {
        // Deliberately different middle with a tiny cell budget.
        let left = "a\nb\nc\nd\n";
        let right = "w\nx\ny\nz\n";
        let options = DiffOptions::new().with_max_cells(1);
        let diff = diff_with_options(left, right, &options);
        assert!(diff.limited);
        assert_eq!(diff.change_count(), 1);
        assert_eq!(diff.changes[0].kind, ChangeKind::Modify);
        assert_eq!(diff.changes[0].left_lines, 0..4);
        assert_eq!(diff.changes[0].right_lines, 0..4);
        assert!(diff.status_message().contains("too large"));
        let left_lines: Vec<_> = diff
            .rows
            .iter()
            .filter_map(|row| row.left.as_ref().map(|line| line.text.as_str()))
            .collect();
        assert_eq!(left_lines, ["a", "b", "c", "d"]);
        let right_lines: Vec<_> = diff
            .rows
            .iter()
            .filter_map(|row| row.right.as_ref().map(|line| line.text.as_str()))
            .collect();
        assert_eq!(right_lines, ["w", "x", "y", "z"]);

        // Prefix/suffix trimming means a small real change in a large file is
        // still compared exactly, even with a tiny table budget.
        let mut big_left = String::new();
        let mut big_right = String::new();
        for index in 0..1000 {
            big_left.push_str(&format!("line {index}\n"));
            if index == 500 {
                big_right.push_str("changed\n");
            } else {
                big_right.push_str(&format!("line {index}\n"));
            }
        }
        let exact = diff_with_options(&big_left, &big_right, &options);
        assert!(!exact.limited);
        assert_eq!(exact.change_count(), 1);
        assert_eq!(exact.changes[0].kind, ChangeKind::Modify);
        assert_eq!(exact.changes[0].left_lines, 500..501);
    }

    #[test]
    fn t071_cancellation_and_multiline_hunk_pairing() {
        // Multi-line replace hunk pairs extra deletions as deletions and
        // extra insertions as insertions, all within one navigable change.
        let diff = super::diff("a\nb\nc\nd\n", "a\nB\nC\nX\nY\nd\n");
        assert_eq!(diff.change_count(), 1);
        let change = &diff.changes[0];
        assert_eq!(change.kind, ChangeKind::Modify);
        assert_eq!(change.left_lines, 1..3);
        assert_eq!(change.right_lines, 1..5);
        let rows: Vec<_> = diff.rows[change.rows.clone()]
            .iter()
            .map(|row| {
                (
                    row.kind,
                    row.left.as_ref().map(|line| line.text.as_str()),
                    row.right.as_ref().map(|line| line.text.as_str()),
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                (ChangeKind::Modify, Some("b"), Some("B")),
                (ChangeKind::Modify, Some("c"), Some("C")),
                (ChangeKind::Insert, None, Some("X")),
                (ChangeKind::Insert, None, Some("Y")),
            ]
        );

        let cancellation = Cancellation::default();
        let ok = diff_with_cancellation("a\nb\n", "a\nc\n", &DiffOptions::default(), &cancellation)
            .unwrap();
        assert_eq!(ok.change_count(), 1);
        cancellation.cancel();
        assert_eq!(
            diff_with_cancellation("a\nb\n", "a\nc\n", &DiffOptions::default(), &cancellation)
                .unwrap_err(),
            DiffError::Cancelled
        );
    }

    #[test]
    fn t078_large_line_splitting_preserves_source_line_numbers() {
        let mut left = String::new();
        let mut right = String::new();
        for index in 0..4100 {
            left.push_str(&format!("line {index}\n"));
            if index == 4096 {
                right.push_str("changed\n");
            } else {
                right.push_str(&format!("line {index}\n"));
            }
        }
        let diff = super::diff(&left, &right);
        assert!(!diff.limited);
        assert_eq!(diff.left_lines.len(), 4100);
        assert_eq!(diff.right_lines.len(), 4100);
        assert_eq!(diff.left_lines[4096].line, 4096);
        assert_eq!(diff.right_lines[4096].line, 4096);
        assert_eq!(diff.right_lines[4096].number(), 4097);
        assert_eq!(&right[diff.right_lines[4096].range.clone()], "changed");
        assert_eq!(
            &right[diff.right_lines[4096].full_range.clone()],
            "changed\n"
        );
        assert_eq!(diff.change_count(), 1);
        assert_eq!(diff.changes[0].left_lines, 4096..4097);
        assert_eq!(diff.changes[0].right_lines, 4096..4097);
    }
}
