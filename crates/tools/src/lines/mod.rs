//! Sort and clean lines (T073).
//!
//! Four operations on an immutable [`Snapshot`]:
//! ascending sort, descending sort, stable removal of duplicate lines, and
//! removal of empty or whitespace-only lines.
//!
//! Scope:
//! - No selection, or a collapsed caret, targets the whole document.
//! - A non-empty selection expands to the full lines it touches. A selection
//!   that ends exactly at the start of a line (column 0) does not include that
//!   line, so selecting whole lines with the mouse or Shift+Down behaves as
//!   expected.
//! - A leading BOM is never moved: it stays in front of the scope.
//! - Bytes before and after the scope are never part of the edit.
//!
//! Line endings (`\r\n`, `\n` and a lone `\r` all terminate a line):
//! - Sorting reorders line *contents* only. Endings keep their positions, so a
//!   mixed-ending block keeps the same ending sequence and an unterminated
//!   final line stays unterminated.
//! - Deduplication and blank removal keep each surviving line's own ending,
//!   except that the last surviving line takes the original final ending of the
//!   block. Present or absent, the final newline is preserved.
//!
//! Comparison is by exact content without the ending, in Unicode scalar
//! (UTF-8 byte) order. Both sorts are stable. When lines are duplicates, the
//! first one survives in its original position.
//!
//! The outcome holds a [`CommandResult`] tied to the snapshot's [`Version`].
//! The GTK thread converts it with [`LinesOutcome::into_edit`] against the live
//! document. It applies the single [`Edit`] as one native user action (one
//! Undo), and only after its read-only guard has allowed the edit. A stale or
//! foreign result is refused and leaves the document unchanged.

use std::collections::HashSet;

use rustpad_contracts::{
    Command, CommandError, CommandResult, Diagnostic, Edit, Formatter, Selection, Snapshot, Version,
};

const BOM: char = '\u{feff}';

/// The line tools exposed to the Tools menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LineOperation {
    SortAscending,
    SortDescending,
    /// Stable: the first occurrence of each line survives.
    RemoveDuplicates,
    /// Removes empty lines and lines made only of Unicode whitespace.
    RemoveBlank,
}

impl LineOperation {
    pub const ALL: [LineOperation; 4] = [
        LineOperation::SortAscending,
        LineOperation::SortDescending,
        LineOperation::RemoveDuplicates,
        LineOperation::RemoveBlank,
    ];

    /// Registry action name (`win.<name>`). Distinct from the editor's
    /// `duplicate-line`, `move-line-up` and `move-line-down`.
    pub fn action_name(self) -> &'static str {
        match self {
            LineOperation::SortAscending => "sort-lines-ascending",
            LineOperation::SortDescending => "sort-lines-descending",
            LineOperation::RemoveDuplicates => "remove-duplicate-lines",
            LineOperation::RemoveBlank => "remove-blank-lines",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            LineOperation::SortAscending => "Sort Lines _Ascending",
            LineOperation::SortDescending => "Sort Lines _Descending",
            LineOperation::RemoveDuplicates => "Remove D_uplicate Lines",
            LineOperation::RemoveBlank => "Remove _Empty Lines",
        }
    }

    /// Every line operation may edit. It needs a writable document.
    pub fn may_edit(self) -> bool {
        true
    }
}

/// One line: its content and its terminator (`""` only for a final
/// unterminated line).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Line<'a> {
    content: &'a str,
    ending: &'a str,
}

/// Split a block into lines. A trailing terminator does not start an extra
/// empty line, and an empty block has no lines.
fn split_lines(block: &str) -> Vec<Line<'_>> {
    let bytes = block.as_bytes();
    let mut lines = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        let end = match bytes[i] {
            b'\n' => i + 1,
            b'\r' if bytes.get(i + 1) == Some(&b'\n') => i + 2,
            b'\r' => i + 1,
            _ => {
                i += 1;
                continue;
            }
        };
        lines.push(Line {
            content: &block[start..i],
            ending: &block[i..end],
        });
        start = end;
        i = end;
    }
    if start < bytes.len() {
        lines.push(Line {
            content: &block[start..],
            ending: "",
        });
    }
    lines
}

/// Start of the line containing byte `pos`. A position between the `\r` and
/// `\n` of a CRLF belongs to the line that the CRLF terminates.
fn line_start(text: &str, pos: usize) -> usize {
    let bytes = text.as_bytes();
    let mut pos = pos;
    loop {
        match bytes[..pos].iter().rposition(|&b| b == b'\n' || b == b'\r') {
            None => return 0,
            Some(k) if bytes[k] == b'\r' && k + 1 == pos && bytes.get(pos) == Some(&b'\n') => {
                pos = k;
            }
            Some(k) => return k + 1,
        }
    }
}

/// End (after the terminator) of the line containing byte `last`.
fn line_end(text: &str, last: usize) -> usize {
    let bytes = text.as_bytes();
    match bytes[last..].iter().position(|&b| b == b'\n' || b == b'\r') {
        None => text.len(),
        Some(offset) => {
            let j = last + offset;
            if bytes[j] == b'\r' && bytes.get(j + 1) == Some(&b'\n') {
                j + 2
            } else {
                j + 1
            }
        }
    }
}

/// The byte range of whole lines that an operation reads and may replace.
fn scope(text: &str, selection: Option<&Selection>) -> Result<Selection, CommandError> {
    let (start, end) = match selection {
        Some(range) if text.get(range.clone()).is_none() => {
            return Err(CommandError::InvalidSelection)
        }
        Some(range) if !range.is_empty() => {
            (line_start(text, range.start), line_end(text, range.end - 1))
        }
        _ => (0, text.len()),
    };
    let start = if start == 0 && text.starts_with(BOM) {
        BOM.len_utf8()
    } else {
        start
    };
    Ok(start..end.max(start))
}

/// The transformed block plus line counts.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Transformed {
    text: String,
    lines_before: usize,
    lines_after: usize,
}

fn transform(block: &str, operation: LineOperation) -> Transformed {
    let lines = split_lines(block);
    let lines_before = lines.len();
    let mut text = String::with_capacity(block.len());
    let lines_after = match operation {
        LineOperation::SortAscending | LineOperation::SortDescending => {
            let mut contents: Vec<&str> = lines.iter().map(|line| line.content).collect();
            // Both sorts are stable (`sort`/`sort_by_key` on slices).
            if operation == LineOperation::SortAscending {
                contents.sort();
            } else {
                contents.sort_by_key(|content| std::cmp::Reverse(*content));
            }
            // Endings keep their positions.
            for (content, slot) in contents.iter().zip(&lines) {
                text.push_str(content);
                text.push_str(slot.ending);
            }
            lines_before
        }
        LineOperation::RemoveDuplicates | LineOperation::RemoveBlank => {
            let survivors: Vec<Line<'_>> = if operation == LineOperation::RemoveDuplicates {
                let mut seen = HashSet::with_capacity(lines.len());
                lines
                    .iter()
                    .copied()
                    .filter(|line| seen.insert(line.content))
                    .collect()
            } else {
                lines
                    .iter()
                    .copied()
                    .filter(|line| !line.content.chars().all(char::is_whitespace))
                    .collect()
            };
            let final_ending = lines.last().map_or("", |line| line.ending);
            for (index, line) in survivors.iter().enumerate() {
                text.push_str(line.content);
                text.push_str(if index + 1 == survivors.len() {
                    final_ending
                } else {
                    line.ending
                });
            }
            survivors.len()
        }
    };
    Transformed {
        text,
        lines_before,
        lines_after,
    }
}

/// A [`Formatter`] adapter so line results go through the existing
/// [`Snapshot::run`] path and keep the [`CommandResult`] revision guard.
struct LineFormatter<'a> {
    operation: LineOperation,
    /// The prepared scope text and its output, to avoid transforming twice.
    input: &'a str,
    output: &'a str,
}

impl Formatter for LineFormatter<'_> {
    fn pretty_print(&self, input: &str) -> Result<String, Diagnostic> {
        Ok(if std::ptr::eq(input, self.input) {
            self.output.to_owned()
        } else {
            transform(input, self.operation).text
        })
    }

    fn minify(&self, input: &str) -> Result<String, Diagnostic> {
        self.pretty_print(input)
    }

    fn validate(&self, _input: &str) -> Result<(), Diagnostic> {
        Ok(())
    }
}

/// The result of a line operation on one snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinesOutcome {
    pub operation: LineOperation,
    /// Whole-line byte range that was read. It is the edit range when
    /// `changed` is true.
    pub scope: Selection,
    /// Where the processed lines sit after the edit, in the new text. The
    /// caller may reselect them when the user had a selection.
    pub after: Selection,
    pub lines_before: usize,
    pub lines_after: usize,
    pub changed: bool,
    result: CommandResult,
}

impl LinesOutcome {
    /// The single edit to commit as one undo action. It is checked against the
    /// live document first, so stale or foreign results are refused. `Ok(None)`
    /// means leave the text, revision and undo history untouched.
    pub fn into_edit(self, current: Version) -> Result<Option<Edit>, CommandError> {
        self.result.into_edit(current)
    }

    pub fn removed(&self) -> usize {
        self.lines_before - self.lines_after
    }

    /// A status bar message. Never contains document text.
    pub fn status_message(&self) -> String {
        if self.lines_before == 0 {
            return "No lines to process".to_owned();
        }
        let removed = self.removed();
        match (self.operation, self.changed) {
            (LineOperation::SortAscending, true) => {
                format!("Sorted {} ascending", count(self.lines_before))
            }
            (LineOperation::SortAscending, false) => {
                "Lines are already in ascending order".to_owned()
            }
            (LineOperation::SortDescending, true) => {
                format!("Sorted {} descending", count(self.lines_before))
            }
            (LineOperation::SortDescending, false) => {
                "Lines are already in descending order".to_owned()
            }
            (LineOperation::RemoveDuplicates, true) => {
                format!("Removed {} duplicate {}", removed, noun(removed))
            }
            (LineOperation::RemoveDuplicates, false) => "No duplicate lines".to_owned(),
            (LineOperation::RemoveBlank, true) => format!(
                "Removed {} empty or whitespace-only {}",
                removed,
                noun(removed)
            ),
            (LineOperation::RemoveBlank, false) => "No empty or whitespace-only lines".to_owned(),
        }
    }
}

fn noun(n: usize) -> &'static str {
    if n == 1 {
        "line"
    } else {
        "lines"
    }
}

fn count(n: usize) -> String {
    format!("{n} {}", noun(n))
}

/// Run a line operation on a snapshot without touching the document.
///
/// Errors: [`CommandError::InvalidSelection`] for a selection that is out of
/// bounds, reversed or splits a character.
pub fn run_lines(
    snapshot: &Snapshot<'_>,
    operation: LineOperation,
) -> Result<LinesOutcome, CommandError> {
    let text = snapshot.text;
    let scope = scope(text, snapshot.selection.as_ref())?;
    let input = &text[scope.clone()];
    let transformed = transform(input, operation);
    let formatter = LineFormatter {
        operation,
        input,
        output: &transformed.text,
    };
    // `Snapshot::run` treats an empty selection as the whole document, so an
    // empty scope (empty document, BOM only) runs the no-edit validation.
    let command = if scope.is_empty() {
        Command::Validate
    } else {
        Command::PrettyPrint
    };
    let scoped = Snapshot {
        version: snapshot.version,
        text,
        selection: Some(scope.clone()),
    };
    let result = scoped.run(command, &formatter)?;
    Ok(LinesOutcome {
        operation,
        after: scope.start..scope.start + transformed.text.len(),
        changed: transformed.text != input,
        lines_before: transformed.lines_before,
        lines_after: transformed.lines_after,
        scope,
        result,
    })
}

pub fn sort_ascending(snapshot: &Snapshot<'_>) -> Result<LinesOutcome, CommandError> {
    run_lines(snapshot, LineOperation::SortAscending)
}

pub fn sort_descending(snapshot: &Snapshot<'_>) -> Result<LinesOutcome, CommandError> {
    run_lines(snapshot, LineOperation::SortDescending)
}

pub fn remove_duplicates(snapshot: &Snapshot<'_>) -> Result<LinesOutcome, CommandError> {
    run_lines(snapshot, LineOperation::RemoveDuplicates)
}

pub fn remove_blank(snapshot: &Snapshot<'_>) -> Result<LinesOutcome, CommandError> {
    run_lines(snapshot, LineOperation::RemoveBlank)
}

#[cfg(test)]
mod tests;
