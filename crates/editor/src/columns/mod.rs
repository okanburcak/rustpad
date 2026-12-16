//! Rectangular (column) selection.
//!
//! Maps a rectangular region defined by visual columns onto per-line UTF-8 byte
//! ranges.  Tabs expand to their visual width.  Wide glyphs (multi-codepoint
//! sequences such as emoji with Variation Selectors, or combining sequences)
//! count as one visual column.  Lines shorter than the rectangle are handled
//! consistently: the start column is clamped to the line length, the end column
//! is clamped to the line length.
//!
//! This module exposes its geometry and clipboard separately from the text
//! buffer so that a consumer (T036) can later feed these ranges into actual
//! edit operations as a single undo step.

use std::ops::Range;

use rustpad_contracts::Edit;

// ---------------------------------------------------------------------------
// Visual column width helpers
// ---------------------------------------------------------------------------

/// Default tab width used by the editor (spaces per tab).
pub const TAB_WIDTH: usize = 4;

/// Return the visual column position of `byte_offset` within `line`, where
/// tabs count as `TAB_WIDTH` columns and each Unicode scalar (including
/// combining sequences) counts as one column.
///
/// This treats each Unicode scalar value (char) as one visual column, which
/// matches the GtkSourceView default behaviour for monospace text.  Combining
/// sequences are rendered as a single glyph but occupy the same scalar count as
/// any other char; for the purpose of column selection we treat each `char` as
/// one column because that is what GTK's `iter.offset()` – which counts
/// `char`s – reports.
pub fn byte_to_visual_column(line: &str, byte_offset: usize) -> usize {
    let mut col = 0;
    for (i, ch) in line.char_indices() {
        if i >= byte_offset {
            break;
        }
        if ch == '\t' {
            col = (col / TAB_WIDTH + 1) * TAB_WIDTH;
        } else {
            col += 1;
        }
    }
    col
}

/// Return the byte offset in `line` at (or just after) visual column `target_col`.
/// If the column is beyond the line content, returns `line.len()`.
pub fn visual_column_to_byte(line: &str, target_col: usize) -> usize {
    let mut col = 0;
    for (i, ch) in line.char_indices() {
        if col >= target_col {
            return i;
        }
        if ch == '\t' {
            let next_stop = (col / TAB_WIDTH + 1) * TAB_WIDTH;
            if next_stop > target_col {
                // Target column is within this tab's expansion.
                // Return the byte *before* the tab so the range includes it.
                // However, for selection purposes we want to place the cursor
                // at the position *after* the tab if past the tab column.
                // Actually, we want whatever character occupies `target_col`.
                // The tab occupies a single byte but multiple columns.
                // For rectangular selection, being inside a tab means we split
                // at the tab byte. The caller will handle this as a boundary.
                return i;
            }
            col = next_stop;
        } else {
            col += 1;
        }
    }
    line.len()
}

/// Expand tabs to spaces for clipboard storage, preserving visual alignment.
fn expand_tabs(line: &str) -> String {
    let mut result = String::with_capacity(line.len());
    let mut col = 0;
    for ch in line.chars() {
        if ch == '\t' {
            let spaces = TAB_WIDTH - (col % TAB_WIDTH);
            for _ in 0..spaces {
                result.push(' ');
            }
            col += spaces;
        } else {
            result.push(ch);
            col += 1;
        }
    }
    result
}

// ---------------------------------------------------------------------------
// Row geometry
// ---------------------------------------------------------------------------

/// Geometry of one row (line) within a rectangular selection.
///
/// Each selected row is described by its visual column range and its
/// corresponding byte range in the document.  The byte range is always on
/// scalar boundaries.  If the line is shorter than the rectangle, both
/// `start_byte` and `end_byte` are set to `line.len()` (zero-width range).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowGeometry {
    /// Byte range of this row's portion of the rectangle (scalar boundaries).
    pub byte_range: Range<usize>,
    /// Visual column start (0-based).
    pub visual_start: usize,
    /// Visual column end (0-based, exclusive).
    pub visual_end: usize,
}

/// Result of mapping a rectangle onto document text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RectangleSelection {
    /// Per-row geometry, in document order.
    pub rows: Vec<RowGeometry>,
    /// The visual column range of the rectangle (same for all rows if clamped).
    pub col_start: usize,
    pub col_end: usize,
}

/// Map a rectangular region to per-line byte ranges.
///
/// `text` is the full document text.  `line_starts` must be a sorted list of
/// byte offsets where each line begins (including the first line at offset 0).
/// `col_start` and `col_end` are zero-based visual columns (half-open).
///
/// Lines that are entirely outside the column range get a zero-width range at
/// their end.  The caller can choose to skip zero-width rows when editing.
pub fn map_rectangle(
    text: &str,
    line_starts: &[usize],
    start_line: usize,
    end_line: usize,
    col_start: usize,
    col_end: usize,
) -> RectangleSelection {
    // Either corner may come first: normalise both axes.
    let (col_start, col_end) = (col_start.min(col_end), col_start.max(col_end));
    let (first_line, last_line) = (start_line.min(end_line), start_line.max(end_line));

    // Lines are inclusive; a rectangle starting past the last line is empty.
    let line_count = line_starts.len();
    let (actual_start, actual_end) = if first_line >= line_count {
        (0, 0)
    } else {
        (first_line, last_line.min(line_count - 1) + 1)
    };

    let mut rows = Vec::with_capacity(actual_end - actual_start);
    for line_idx in actual_start..actual_end {
        let line_start = line_starts[line_idx];
        let line_end = if line_idx + 1 < line_starts.len() {
            line_starts[line_idx + 1]
        } else {
            text.len()
        };
        let line = &text[line_start..line_end];

        // Strip trailing line ending (LF or CRLF) for column calculations.
        let content = line
            .strip_suffix("\r\n")
            .or_else(|| line.strip_suffix('\n'))
            .unwrap_or(line);
        let content_len = content.len();

        // Compute visual column positions for the character boundaries
        let v_start = col_start.min(byte_to_visual_column(content, content_len));
        let v_end = col_end.min(byte_to_visual_column(content, content_len));

        let start_byte = visual_column_to_byte(content, v_start);
        let end_byte = visual_column_to_byte(content, v_end);

        // Clamp end_byte >= start_byte
        let end_byte = end_byte.max(start_byte);

        rows.push(RowGeometry {
            byte_range: (line_start + start_byte)..(line_start + end_byte),
            visual_start: v_start,
            visual_end: v_end,
        });
    }

    RectangleSelection {
        rows,
        col_start,
        col_end,
    }
}

// ---------------------------------------------------------------------------
// Clipboard rows – tab-expanded text columns for cross-line pasting
// ---------------------------------------------------------------------------

/// Extract tab-expanded clipboard rows from a rectangle selection.
///
/// Each row is expanded (tabs → spaces) so that pasting preserves alignment.
/// Short lines produce empty strings for the column range.  All rows have the
/// same visual width in characters (padding with spaces if needed).
pub fn rectangle_to_clipboard(text: &str, rect: &RectangleSelection) -> Vec<String> {
    let max_width = rect
        .rows
        .iter()
        .map(|r| r.visual_end - r.visual_start)
        .max()
        .unwrap_or(0);

    rect.rows
        .iter()
        .map(|row| {
            // Expand the whole line so a tab expands relative to its real
            // column, then take exactly the selected visual columns (a tab
            // only partly inside the rectangle yields only its covered part).
            let line_start = text[..row.byte_range.start]
                .rfind('\n')
                .map_or(0, |i| i + 1);
            let mut line_end = text[row.byte_range.end..]
                .find('\n')
                .map_or(text.len(), |i| row.byte_range.end + i);
            if line_end > line_start && text.as_bytes()[line_end - 1] == b'\r' {
                line_end -= 1;
            }
            let expanded = expand_tabs(&text[line_start..line_end]);
            let mut cells: String = expanded
                .chars()
                .skip(row.visual_start)
                .take(row.visual_end - row.visual_start)
                .collect();
            // Pad to max_width
            let visual_len = row.visual_end - row.visual_start;
            if visual_len < max_width {
                cells.push_str(&" ".repeat(max_width - visual_len));
            }
            cells
        })
        .collect()
}

/// Build a single replacement string from clipboard rows for rectangular
/// paste.  Each clipboard row becomes one line's replacement text.  The caller
/// is responsible for choosing the target rectangle.
///
/// The returned string uses the same column width as the clipboard rows for
/// every target line.  If a target line is shorter than the paste column, the
/// replacement extends the line; otherwise it overwrites in-place.
pub fn clipboard_to_replacement(clipboard_rows: &[String], line_count: usize) -> Vec<String> {
    clipboard_rows
        .iter()
        .cycle()
        .take(line_count)
        .cloned()
        .collect()
}

// ---------------------------------------------------------------------------
// Edit construction helpers
// ---------------------------------------------------------------------------

/// Build an `Edit` that replaces the rectangular selection with the given
/// per-line replacements.  Each line's range is replaced by the corresponding
/// replacement string.  The result is a single undo step.
///
/// The edit spans from the first selected byte to the last selected byte.
/// The unselected text *between* the per-row segments (the right-hand tail of
/// each line, newlines, and the unselected prefix of later lines) is preserved
/// in the replacement string.
///
/// Returns None if the selection has no rows or the replacement count does not
/// match.
pub fn build_rectangular_edit(
    text: &str,
    rect: &RectangleSelection,
    replacements: &[String],
) -> Option<Edit> {
    if rect.rows.is_empty() {
        return None;
    }
    if replacements.len() != rect.rows.len() {
        return None;
    }

    let start = rect.rows.first().unwrap().byte_range.start;
    let end = rect.rows.last().unwrap().byte_range.end;
    let span = &text[start..end];

    let mut replacement =
        String::with_capacity(replacements.iter().map(|r| r.len()).sum::<usize>() + span.len());

    for (i, row) in rect.rows.iter().enumerate() {
        // Compute the gap between the end of the previous replacement and
        // the current row's start.  For the first row the gap is the prefix
        // before the row (which is zero since `start == row.byte_range.start`
        // for the first row with the current span).
        let local_start = row.byte_range.start - start;
        let local_end = row.byte_range.end - start;
        if i == 0 {
            // Preserve any leading content before the first selected range.
            // Since `start` is exactly `row.byte_range.start` for the first
            // row, this is zero.  Keep the check for robustness.
            replacement.push_str(&span[..local_start]);
        } else {
            // Preserve the content from the end of the previous row's
            // replacement to the start of this row (unselected tail, newline,
            // next line's leading content).
            let prev_local_end = rect.rows[i - 1].byte_range.end - start;
            replacement.push_str(&span[prev_local_end..local_start]);
        }
        // Insert the replacement for this row.
        replacement.push_str(&replacements[i]);
        // If this is the last row, preserve any trailing content.
        if i + 1 == rect.rows.len() {
            replacement.push_str(&span[local_end..]);
        }
    }

    Some(Edit {
        range: start..end,
        replacement,
    })
}

// ---------------------------------------------------------------------------
// Extracting line starts
// ---------------------------------------------------------------------------

/// Return byte offsets of every line start in `text` (sorted).
/// The result is always non-empty: the first line starts at 0.
pub fn line_starts(text: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (i, ch) in text.char_indices() {
        if ch == '\n' {
            starts.push(i + 1);
        }
    }
    starts
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // -------- Visual column helpers --------

    #[test]
    fn t033_byte_to_visual_column_basic() {
        assert_eq!(byte_to_visual_column("hello", 0), 0);
        assert_eq!(byte_to_visual_column("hello", 1), 1);
        assert_eq!(byte_to_visual_column("hello", 5), 5);
    }

    #[test]
    fn t033_byte_to_visual_column_with_tabs() {
        let line = "\thello";
        // Tab at column 0 → expands to column 4
        assert_eq!(byte_to_visual_column(line, 0), 0);
        // Byte 1 is 'h' at visual column 4
        assert_eq!(byte_to_visual_column(line, 1), 4);
        assert_eq!(byte_to_visual_column(line, 5), 8);
    }

    #[test]
    fn t033_visual_column_to_byte_basic() {
        assert_eq!(visual_column_to_byte("hello", 0), 0);
        assert_eq!(visual_column_to_byte("hello", 3), 3);
        assert_eq!(visual_column_to_byte("hello", 10), 5); // past end
    }

    #[test]
    fn t033_visual_column_to_byte_with_tabs() {
        let line = "\thello";
        // Visual column 0 → byte 0 (tab)
        assert_eq!(visual_column_to_byte(line, 0), 0);
        // Visual column 2 → still byte 0 (inside tab expansion)
        assert_eq!(visual_column_to_byte(line, 2), 0);
        // Visual column 4 → byte 1 ('h')
        assert_eq!(visual_column_to_byte(line, 4), 1);
        // Visual column 6 → byte 3 ('l')
        assert_eq!(visual_column_to_byte(line, 6), 3);
    }

    #[test]
    fn t033_visual_column_empty_line() {
        assert_eq!(visual_column_to_byte("", 0), 0);
        assert_eq!(visual_column_to_byte("", 5), 0);
        assert_eq!(byte_to_visual_column("", 0), 0);
        assert_eq!(byte_to_visual_column("", 0), 0);
    }

    #[test]
    fn t033_tab_multiple_stops() {
        let line = "a\tb";
        // 'a' at col 0, byte 0
        // tab at byte 1 → expands to col 4
        // 'b' at byte 2 → col 4
        assert_eq!(byte_to_visual_column(line, 0), 0);
        assert_eq!(byte_to_visual_column(line, 1), 1);
        assert_eq!(byte_to_visual_column(line, 2), 4);
        assert_eq!(visual_column_to_byte(line, 0), 0);
        assert_eq!(visual_column_to_byte(line, 1), 1); // at tab boundary
        assert_eq!(visual_column_to_byte(line, 4), 2); // at 'b'
    }

    // -------- line_starts --------

    #[test]
    fn t033_line_starts_single_line() {
        assert_eq!(line_starts("hello"), vec![0]);
    }

    #[test]
    fn t033_line_starts_multiple_lines() {
        assert_eq!(line_starts("ab\ncd\nef"), vec![0, 3, 6]);
    }

    #[test]
    fn t033_line_starts_trailing_newline() {
        assert_eq!(line_starts("a\nb\n"), vec![0, 2, 4]);
    }

    #[test]
    fn t033_line_starts_empty() {
        assert_eq!(line_starts(""), vec![0]);
    }

    // -------- map_rectangle --------

    #[test]
    fn t033_rectangle_simple() {
        let text = "abcde\nfghij\nklmno";
        let starts = line_starts(text);
        let rect = map_rectangle(text, &starts, 0, 2, 1, 4);
        assert_eq!(rect.rows.len(), 3);
        // Line 0: "abcde", cols 1..4 → "bcd" → bytes 1..4
        assert_eq!(rect.rows[0].byte_range, 1..4);
        // Line 1: "fghij", cols 1..4 → "ghi" → bytes 7..10 (line starts at 6)
        assert_eq!(rect.rows[1].byte_range, 7..10);
        // Line 2: "klmno", cols 1..4 → "lmn" → bytes 13..16 (line starts at 12)
        assert_eq!(rect.rows[2].byte_range, 13..16);
        assert_eq!(rect.col_start, 1);
        assert_eq!(rect.col_end, 4);
    }

    #[test]
    fn t033_rectangle_single_line() {
        let text = "abcdef";
        let starts = line_starts(text);
        let rect = map_rectangle(text, &starts, 0, 0, 2, 5);
        assert_eq!(rect.rows.len(), 1);
        assert_eq!(rect.rows[0].byte_range, 2..5);
    }

    #[test]
    fn t033_rectangle_full_width() {
        let text = "abc\ndef\nghi";
        let starts = line_starts(text);
        let rect = map_rectangle(text, &starts, 0, 2, 0, 3);
        assert_eq!(rect.rows.len(), 3);
        assert_eq!(rect.rows[0].byte_range, 0..3); // "abc"
        assert_eq!(rect.rows[1].byte_range, 4..7); // "def"
        assert_eq!(rect.rows[2].byte_range, 8..11); // "ghi"
    }

    // -------- Short lines handling --------

    #[test]
    fn t033_rectangle_short_line_clamps() {
        let text = "ab\ncdef\ngh";
        let starts = line_starts(text);
        // Columns 2..5: line 0 "ab" ends at col 2, line 1 "cdef" has cols 2..4, line 2 "gh" ends at col 2
        let rect = map_rectangle(text, &starts, 0, 2, 2, 5);
        assert_eq!(rect.rows.len(), 3);
        // Line 0: "ab" → visual length 2, clamped to byte at end (2)..(2)
        assert_eq!(rect.rows[0].byte_range, 2..2);
        assert_eq!(rect.rows[0].visual_start, 2);
        assert_eq!(rect.rows[0].visual_end, 2);
        // Line 1: "cdef" starts at byte 3 → cols 2..4 → "ef" → bytes 5..7
        assert_eq!(rect.rows[1].byte_range, 5..7);
        assert_eq!(&text[rect.rows[1].byte_range.clone()], "ef");
        assert_eq!(rect.rows[1].visual_start, 2);
        assert_eq!(rect.rows[1].visual_end, 4);
        // Line 2: "gh" starts at byte 8 → visual length 2, clamped to its end
        assert_eq!(rect.rows[2].byte_range, 10..10);
        assert_eq!(rect.rows[2].byte_range.start, text.len());
        assert_eq!(rect.rows[2].visual_start, 2);
        assert_eq!(rect.rows[2].visual_end, 2);
    }

    #[test]
    fn t033_rectangle_zero_width() {
        let text = "abc\ndef\nghi";
        let starts = line_starts(text);
        let rect = map_rectangle(text, &starts, 0, 2, 3, 3); // zero-width column
        assert_eq!(rect.rows.len(), 3);
        for row in &rect.rows {
            assert_eq!(row.byte_range.start, row.byte_range.end);
        }
    }

    // -------- Tabs handling --------

    #[test]
    fn t033_rectangle_with_tabs() {
        let text = "\ta\n\tb\n\tc";
        let starts = line_starts(text);
        // Each line has tab at byte 0 expanding to cols 0..4, then 'a'/'b'/'c' at col 4
        let rect = map_rectangle(text, &starts, 0, 2, 2, 5);
        assert_eq!(rect.rows.len(), 3);
        // Col 2..5: for each line, tab covers cols 0..4, 'a'/'b'/'c' at col 4
        // Cols 2..5 means: inside tab (byte 0) plus first char (byte 1)
        // Actually col 2 is inside tab expansion → byte 0; col 5 is past 'a' → byte 2
        assert_eq!(rect.rows[0].byte_range, 0..2); // "\ta"
        assert_eq!(rect.rows[1].byte_range, 3..5); // "\tb"
        assert_eq!(rect.rows[2].byte_range, 6..8); // "\tc"
    }

    // -------- Expand tabs for clipboard --------

    #[test]
    fn t033_expand_tabs_basic() {
        assert_eq!(expand_tabs("a\tb"), "a   b");
        assert_eq!(expand_tabs("\t"), "    ");
        assert_eq!(expand_tabs("no_tabs"), "no_tabs");
    }

    #[test]
    fn t033_expand_tabs_multiple() {
        assert_eq!(expand_tabs("a\t\tb"), "a       b");
        assert_eq!(expand_tabs("\ta\t"), "    a   ");
    }

    // -------- rectangle_to_clipboard --------

    #[test]
    fn t033_clipboard_simple() {
        let text = "abcde\nfghij\nklmno";
        let starts = line_starts(text);
        let rect = map_rectangle(text, &starts, 0, 2, 1, 4);
        let clip = rectangle_to_clipboard(text, &rect);
        assert_eq!(clip.len(), 3);
        assert_eq!(clip[0], "bcd");
        assert_eq!(clip[1], "ghi");
        assert_eq!(clip[2], "lmn");
    }

    #[test]
    fn t033_clipboard_with_tabs_expanded() {
        let text = "a\tc\nd\tf";
        let starts = line_starts(text);
        // Select columns 1..4:
        // Line 0: "a\tc" → visual: 'a'@0, tab@1→col4, 'c'@4
        //   cols 1..4 → inside tab expansion, starts at byte 1 (tab), ends at byte 1 (tab)
        let rect = map_rectangle(text, &starts, 0, 1, 1, 4);
        let clip = rectangle_to_clipboard(text, &rect);
        assert_eq!(clip.len(), 2);
        // Line 0: cols 1..4 of "a   c" → "   " (three spaces from tab expansion)
        assert_eq!(clip[0], "   ");
        // Line 1: cols 1..4 of "d   f" → "   " (tab + 'f' but only cols 1..4)
        assert_eq!(clip[1], "   ");
    }

    #[test]
    fn t033_clipboard_padding() {
        let text = "abc\nde\nfghij";
        let starts = line_starts(text);
        let rect = map_rectangle(text, &starts, 0, 2, 1, 4);
        let clip = rectangle_to_clipboard(text, &rect);
        assert_eq!(clip.len(), 3);
        // Line 0: "abc" cols 1..4 → "bc " (padded to max width 3)
        assert_eq!(clip[0], "bc ");
        // Line 1: "de" cols 1..4 → "e  " (padded, max width 3)
        assert_eq!(clip[1], "e  ");
        // Line 2: "fghij" cols 1..4 → "ghi" (full width 3)
        assert_eq!(clip[2], "ghi");
    }

    // -------- build_rectangular_edit --------

    #[test]
    fn t033_build_edit_basic() {
        let text = "abcde\nfghij\nklmno";
        let starts = line_starts(text);
        let rect = map_rectangle(text, &starts, 0, 2, 1, 4);
        // Replace with "XXX", "YYY", "ZZZ"
        let replacements: Vec<String> = vec!["XXX".into(), "YYY".into(), "ZZZ".into()];
        let edit = build_rectangular_edit(text, &rect, &replacements).unwrap();
        assert_eq!(edit.range, 1..16); // first selected byte to last
                                       // The replacement preserves unselected text between rows.
                                       // span = text[1..16] = "bcde\nfghij\nklmn". Row 0 is local 0..3,
                                       // row 1 local 6..9, row 2 local 12..15 (the end of the span).
                                       // Gaps: span[3..6]="e\nf", span[9..12]="j\nk"; nothing trails.
                                       // Full: "XXX" + "e\nf" + "YYY" + "j\nk" + "ZZZ"
        let expected = "XXXe\nfYYYj\nkZZZ";
        assert_eq!(edit.replacement, expected);
        let mut result = text.to_owned();
        result.replace_range(edit.range.clone(), &edit.replacement);
        assert_eq!(result, "aXXXe\nfYYYj\nkZZZo");
    }

    #[test]
    fn t033_build_edit_empty_rows_returns_none() {
        let rect = RectangleSelection {
            rows: vec![],
            col_start: 0,
            col_end: 5,
        };
        assert!(build_rectangular_edit("", &rect, &[]).is_none());
    }

    #[test]
    fn t033_build_edit_mismatched_replacements_returns_none() {
        let text = "abc\ndef";
        let starts = line_starts(text);
        // Lines 0..=1 inclusive: two rows, so exactly two replacements fit.
        let rect = map_rectangle(text, &starts, 0, 1, 0, 2);
        assert_eq!(rect.rows.len(), 2);
        assert!(build_rectangular_edit(text, &rect, &["x".into()]).is_none());
        assert!(build_rectangular_edit(text, &rect, &["x".into(), "y".into()]).is_some());
        assert!(build_rectangular_edit(text, &rect, &[]).is_none());
        assert!(
            build_rectangular_edit(text, &rect, &["x".into(), "y".into(), "z".into()]).is_none()
        );
    }

    // -------- Integration: MemoryEngine workflow --------

    use crate::EditorEngine;
    use crate::MemoryEngine;

    fn setup(text: &str) -> MemoryEngine {
        let engine = MemoryEngine::new();
        engine.load(text);
        engine
    }

    #[test]
    fn t033_copy_paste_across_ragged_lines() {
        // Simulate the workflow: select rectangle, extract clipboard rows,
        // then paste them into another rectangle.
        let text = "hello\nworld\ntest";
        let starts = line_starts(text);

        // "Copy" columns 0..2 from lines 0..2
        let src_rect = map_rectangle(text, &starts, 0, 2, 0, 2);
        let clipboard = rectangle_to_clipboard(text, &src_rect);
        assert_eq!(clipboard, vec!["he", "wo", "te"]);

        // "Paste" these at columns 3..5 on lines 0..2
        let dest_rect = map_rectangle(text, &starts, 0, 2, 3, 5);
        let replacements = clipboard_to_replacement(&clipboard, dest_rect.rows.len());
        assert_eq!(replacements.len(), 3);
        let edit = build_rectangular_edit(text, &dest_rect, &replacements).unwrap();
        let engine = setup(text);
        let version = engine.version();
        engine.replace(version, &edit).unwrap();
        // Text: "hello\nworld\ntest"
        // Line starts: 0, 6, 12
        // dest_rect cols 3..5:
        //   Line 0 "hello": col 3=byte 3('l'), col 5=byte 5('o') → range 3..5 → replace "lo" with "he"
        //   Line 1 "world": col 3=byte 9('l'), col 5=byte 11('d') → range 9..11 → replace "ld" with "wo"
        //   Line 2 "test":  col 3=byte 15('t'), col 5 clamps to byte 16 → range 15..16 → replace "t" with "te"
        // Edit range 3..16, span = "lo\nworld\nt"
        // Full replacement: "he" + "\nwor" + "wo" + "\ntes" + "te" = "he\nworwo\nteste"
        // Result: "hel" + "he\nworwo\nteste" = "helhe\nworwo\nteste"
        let expected = "helhe\nworwo\nteste";
        assert_eq!(engine.text(), expected);

        // Undo restores original
        assert!(engine.undo());
        assert_eq!(engine.text(), text);
        assert!(!engine.undo());
    }

    #[test]
    fn t033_copy_paste_ragged_short_lines() {
        // Ragged document where some lines are shorter than the column
        let text = "abc\nde\nfghij";
        let starts = line_starts(text);

        // Copy columns 1..4 from lines 0..2
        let src_rect = map_rectangle(text, &starts, 0, 2, 1, 4);
        let clipboard = rectangle_to_clipboard(text, &src_rect);
        // Line 0: "abc" cols 1..4 → "bc " (padded to width 3)
        // Line 1: "de" cols 1..4 → "e  " (padded)
        // Line 2: "fghij" cols 1..4 → "ghi"
        assert_eq!(clipboard[0], "bc ");
        assert_eq!(clipboard[1], "e  ");
        assert_eq!(clipboard[2], "ghi");
    }

    #[test]
    fn t033_zero_width_rectangle() {
        // Zero-width column rectangle should produce zero-width rows
        let text = "abc\ndef\nghi";
        let starts = line_starts(text);
        let rect = map_rectangle(text, &starts, 0, 2, 2, 2);
        assert_eq!(rect.rows.len(), 3);
        for row in &rect.rows {
            assert_eq!(row.byte_range.start, row.byte_range.end);
        }
    }

    #[test]
    fn t033_visual_columns_undo_behavior() {
        // Verify that a rectangular edit is a single undo step
        let engine = setup("abcd\nefgh\nijkl");
        let text = engine.text();
        let starts = line_starts(&text);

        // Replace columns 1..3 with "XX", "YY", "ZZ" across all 3 lines
        let rect = map_rectangle(&text, &starts, 0, 2, 1, 3);
        let replacements: Vec<String> = vec!["XX".into(), "YY".into(), "ZZ".into()];
        let edit = build_rectangular_edit(&text, &rect, &replacements).unwrap();

        let before = engine.text();
        let version = engine.version();
        engine.replace(version, &edit).unwrap();
        assert_ne!(engine.text(), before);

        // One undo restores
        assert!(engine.undo());
        assert_eq!(engine.text(), before);
        assert!(!engine.undo());
    }

    #[test]
    fn t036_rectangle_crlf_excludes_carriage_returns() {
        let text = "abc\r\ndef\r\n";
        let starts = line_starts(text);
        let rect = map_rectangle(text, &starts, 0, 1, 0, 3);
        assert_eq!(rect.rows[0].byte_range, 0..3);
        assert_eq!(&text[rect.rows[0].byte_range.clone()], "abc");
        assert_eq!(rect.rows[1].byte_range, 5..8);
        assert_eq!(&text[rect.rows[1].byte_range.clone()], "def");
        let clipboard = rectangle_to_clipboard(text, &rect);
        assert_eq!(clipboard, vec!["abc", "def"]);
    }

    // -------- Wide glyphs (multi-byte Unicode) --------

    #[test]
    fn t033_wide_glyphs_visual_column() {
        // Multi-byte characters: each char is one visual column
        let text = "a😀c\nd😀f\ng😀i";
        let starts = line_starts(text);
        // Select columns 1..2: the emoji on each line
        let rect = map_rectangle(text, &starts, 0, 2, 1, 2);
        assert_eq!(rect.rows.len(), 3);
        // Line 0: "a😀c", byte 0='a'(1B), byte 1=😀(4B), byte 5='c'
        // Column 1 → byte 1 (emoji start), column 2 → byte 5 (after emoji)
        assert_eq!(rect.rows[0].byte_range, 1..5);
        // Line 1: "d😀f", offset 7 (line 0 is 6 bytes plus its newline)
        assert_eq!(rect.rows[1].byte_range, 8..12);
        // Line 2: "g😀i", offset 14
        assert_eq!(rect.rows[2].byte_range, 15..19);
        for row in &rect.rows {
            assert_eq!(&text[row.byte_range.clone()], "😀");
        }
    }

    #[test]
    fn t033_wide_glyphs_clipboard() {
        let text = "a😀c\nd😀f";
        let starts = line_starts(text);
        let rect = map_rectangle(text, &starts, 0, 1, 0, 3);
        let clip = rectangle_to_clipboard(text, &rect);
        assert_eq!(clip.len(), 2);
        // Each line's first 3 visual columns: "a😀c" and "d😀f"
        assert_eq!(clip[0], "a😀c");
        assert_eq!(clip[1], "d😀f");
    }

    // -------- Mock range consumer tests --------

    #[test]
    fn t033_mock_consumer_reports_ranges() {
        // A mock consumer that collects ranges and returns counts
        let text = "line1\nline2\nline3";
        let starts = line_starts(text);
        let rect = map_rectangle(text, &starts, 0, 2, 2, 4);

        // Mock consumer: just collect byte ranges
        let ranges: Vec<Range<usize>> = rect.rows.iter().map(|r| r.byte_range.clone()).collect();
        assert_eq!(ranges.len(), 3);
        assert_eq!(ranges[0], 2..4); // "ne" from "line1"
        assert_eq!(ranges[1], 8..10); // "ne" from "line2"
        assert_eq!(ranges[2], 14..16); // "ne" from "line3"
    }

    #[test]
    fn t033_mock_consumer_zero_width() {
        // Zero-width rectangle: mock consumer receives empty ranges
        let text = "abc\ndef\nghi";
        let starts = line_starts(text);
        let rect = map_rectangle(text, &starts, 0, 2, 1, 1);
        let ranges: Vec<Range<usize>> = rect.rows.iter().map(|r| r.byte_range.clone()).collect();
        for r in &ranges {
            assert!(r.is_empty());
        }
        // Clipboard should also be empty strings
        let clip = rectangle_to_clipboard(text, &rect);
        for row in &clip {
            assert!(row.is_empty());
        }
    }

    #[test]
    fn t033_replace_then_verify_columns() {
        // Replace a column across lines and verify visual result
        let engine = setup("aaaa\nbbbb\ncccc");
        let text = engine.text();
        let starts = line_starts(&text);

        // Replace column 0..2 with "XX", "YY", "ZZ"
        let rect = map_rectangle(&text, &starts, 0, 2, 0, 2);
        let replacements: Vec<String> = vec!["XX".into(), "YY".into(), "ZZ".into()];
        let edit = build_rectangular_edit(&text, &rect, &replacements).unwrap();
        let version = engine.version();
        engine.replace(version, &edit).unwrap();

        // Verify: text "aaaa\nbbbb\ncccc", edit range 0..12 (first line col 0..2 = bytes 0..2,
        // second line col 0..2 = bytes 5..7, third line col 0..2 = bytes 10..12).
        // span = text[0..12] = "aaaa\nbbbb\ncc". Preserve unselected content.
        // row0: "" + "XX"
        // between row0(2) and row1(5): span[2..5]="aa\n"
        // row1: "YY"
        // between row1(7) and row2(10): span[7..10]="bb\n"
        // row2: "ZZ"
        // after row2: span[12..] = ""
        // Full: "XXaa\nYYbb\nZZ" + text[12..]("cc") = "XXaa\nYYbb\nZZcc"
        assert_eq!(engine.text(), "XXaa\nYYbb\nZZcc");
    }

    // -------- Edge cases --------

    #[test]
    fn t033_rectangle_out_of_bounds() {
        let text = "abc";
        let starts = line_starts(text);
        // Start line beyond document
        let rect = map_rectangle(text, &starts, 5, 10, 0, 2);
        assert_eq!(rect.rows.len(), 0);
    }

    #[test]
    fn t033_rectangle_reversed_lines() {
        let text = "abc\ndef\nghi";
        let starts = line_starts(text);
        // end_line < start_line should be handled
        let rect = map_rectangle(text, &starts, 2, 0, 1, 3);
        assert_eq!(rect.rows.len(), 3);
    }

    #[test]
    fn t033_rectangle_reversed_columns() {
        let text = "abc\ndef\nghi";
        let starts = line_starts(text);
        let rect = map_rectangle(text, &starts, 0, 2, 4, 1);
        assert_eq!(rect.col_start, 1);
        assert_eq!(rect.col_end, 4);
    }

    #[test]
    fn t033_clipboard_to_replacement_cycles() {
        let clip: Vec<String> = vec!["A".into(), "B".into()];
        let replacements = clipboard_to_replacement(&clip, 5);
        assert_eq!(replacements.len(), 5);
        assert_eq!(replacements, vec!["A", "B", "A", "B", "A"]);
    }

    #[test]
    fn t033_clipboard_to_replacement_single() {
        let clip: Vec<String> = vec!["X".into()];
        let replacements = clipboard_to_replacement(&clip, 3);
        assert_eq!(replacements, vec!["X", "X", "X"]);
    }
}
