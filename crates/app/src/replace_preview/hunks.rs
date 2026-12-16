//! Line-based before/after hunks for a planned set of replacements.
//!
//! Rules:
//!
//! * Edits are half-open UTF-8 byte ranges into the decoded file text (no BOM,
//!   original line endings). They must be sorted and non-overlapping.
//! * `\n`, `\r\n` and a lone `\r` each end one line, matching
//!   `rustpad_storage::LineEnding`.
//! * A hunk covers every whole line touched by its edits, without the final
//!   line terminator. Edits whose line spans overlap (for example two matches
//!   on one line, or a multi-line match ending on the next match's line) are
//!   merged into a single hunk. Adjacent but distinct lines stay separate.
//! * `first_line` is 1-based. `before` is the original text of the covered
//!   lines and `after` is the same lines with all of the hunk's edits applied.

use std::ops::Range;

/// One proposed replacement in the decoded file text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedEdit {
    pub range: Range<usize>,
    pub replacement: String,
}

/// A read-only before/after view of the lines touched by some edits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hunk {
    /// 1-based number of the first covered line.
    pub first_line: usize,
    /// Number of covered lines in the original text.
    pub line_count: usize,
    /// Byte range of the covered lines in the original text.
    pub span: Range<usize>,
    /// Indices into the file's edit list covered by this hunk.
    pub edits: Range<usize>,
    pub before: String,
    pub after: String,
}

fn is_break(c: char) -> bool {
    c == '\n' || c == '\r'
}

fn line_start(text: &str, pos: usize) -> usize {
    text[..pos].rfind(is_break).map_or(0, |index| index + 1)
}

fn line_end(text: &str, pos: usize) -> usize {
    text[pos..]
        .find(is_break)
        .map_or(text.len(), |index| pos + index)
}

/// Number of line breaks in `text`; `\r\n` counts once.
pub fn count_line_breaks(text: &str) -> usize {
    let bytes = text.as_bytes();
    let mut count = 0;
    for (index, byte) in bytes.iter().enumerate() {
        match byte {
            b'\n' => count += 1,
            b'\r' if bytes.get(index + 1) != Some(&b'\n') => count += 1,
            _ => {}
        }
    }
    count
}

fn edit_span(text: &str, range: &Range<usize>) -> Range<usize> {
    let start = line_start(text, range.start);
    // Use the start of the last matched scalar so a match ending right after a
    // line break does not pull in the following line.
    let last = text[range.start..range.end]
        .char_indices()
        .next_back()
        .map_or(range.start, |(offset, _)| range.start + offset);
    let end = line_end(text, last).max(range.end);
    start..end
}

/// Apply sorted, non-overlapping `edits` (relative to `base`) to `text[span]`.
fn apply_within(text: &str, span: &Range<usize>, edits: &[PlannedEdit]) -> String {
    let mut out = String::with_capacity(span.len());
    let mut cursor = span.start;
    for edit in edits {
        out.push_str(&text[cursor..edit.range.start]);
        out.push_str(&edit.replacement);
        cursor = edit.range.end;
    }
    out.push_str(&text[cursor..span.end]);
    out
}

/// Apply sorted, non-overlapping edits to the whole text.
pub fn apply_edits(text: &str, edits: &[PlannedEdit]) -> String {
    apply_within(text, &(0..text.len()), edits)
}

/// Group sorted, non-overlapping edits into line hunks.
pub fn build_hunks(text: &str, edits: &[PlannedEdit]) -> Vec<Hunk> {
    let mut groups: Vec<(Range<usize>, Range<usize>)> = Vec::new();
    for (index, edit) in edits.iter().enumerate() {
        let span = edit_span(text, &edit.range);
        match groups.last_mut() {
            Some((current, members)) if span.start <= current.end => {
                current.end = current.end.max(span.end);
                members.end = index + 1;
            }
            _ => groups.push((span, index..index + 1)),
        }
    }

    let mut hunks = Vec::with_capacity(groups.len());
    let mut cursor = 0;
    let mut line = 1;
    for (span, members) in groups {
        line += count_line_breaks(&text[cursor..span.start]);
        cursor = span.start;
        let before = text[span.clone()].to_string();
        let after = apply_within(text, &span, &edits[members.clone()]);
        hunks.push(Hunk {
            first_line: line,
            line_count: count_line_breaks(&before) + 1,
            span,
            edits: members,
            before,
            after,
        });
    }
    hunks
}
