//! Line-level editing operations: duplicate, move up, move down.
//!
//! These operate on the current selection (if non-empty) or the current line
//! (when the selection is empty or the cursor is collapsed).  Each operation
//! is exposed as a single undo step through the `EditorEngine::replace`
//! contract, and the caller must manage version checks as usual.
//!
//! When there is no non-empty selection the "current line" is the line of
//! `EditorEngine::caret` (the live GtkSourceView insert mark). Engines that do
//! not track a caret separately (the headless double) fall back to offset 0,
//! the first line.

use std::ops::Range;

use rustpad_contracts::{CommandError, Edit, Version};

use crate::EditorEngine;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Byte range of the line containing `offset` (0-based byte index).
/// Includes the trailing `\n` if present.  `0..0` for empty text.
fn line_range(text: &str, offset: usize) -> Range<usize> {
    debug_assert!(
        offset <= text.len(),
        "offset {offset} > text len {}",
        text.len()
    );
    if text.is_empty() {
        return 0..0;
    }
    let start = text[..offset].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let end = text[offset..]
        .find('\n')
        .map(|i| offset + i + 1)
        .unwrap_or(text.len());
    start..end
}

/// Split a line (or line block) into its content and its final line ending.
/// Returns an empty ending when the text has no trailing newline.
fn split_line_ending(text: &str) -> (&str, &str) {
    if let Some(content) = text.strip_suffix("\r\n") {
        (content, "\r\n")
    } else if let Some(content) = text.strip_suffix('\n') {
        (content, "\n")
    } else {
        (text, "")
    }
}

/// Byte range spanning all full lines that `selection` touches.
///
/// Expands to full line boundaries (line start → line end including newline).
/// When the selection ends at a `\n`, that newline belongs to the preceding
/// line and is included in the result.
fn selected_lines_range(text: &str, selection: &Range<usize>) -> Range<usize> {
    if text.is_empty() || selection.start > text.len() {
        return selection.start..selection.start;
    }
    let start = text[..selection.start]
        .rfind('\n')
        .map(|i| i + 1)
        .unwrap_or(0);
    let end = if selection.end >= text.len() {
        text.len()
    } else if selection.end == 0 {
        0
    } else {
        // Find next newline from the last byte of selection, so a selection
        // ending at a newline still includes it. Search bytes: the last
        // selected byte may sit inside a multi-byte scalar.
        let search_start = selection.end - 1;
        text.as_bytes()[search_start..]
            .iter()
            .position(|&b| b == b'\n')
            .map(|i| search_start + i + 1)
            .unwrap_or(text.len())
    };
    start..end
}

/// Return the cursor position to use when there is no non-empty selection:
/// the engine's caret when it tracks one, otherwise 0 (first line).
fn cursor_offset(engine: &dyn EditorEngine) -> usize {
    let text_len = engine.text().len();
    engine
        .selection()
        .map(|s| s.start)
        .or_else(|| engine.caret())
        .filter(|&offset| offset <= text_len)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Public operations
// ---------------------------------------------------------------------------

/// Duplicate the current selection (if non-empty) or the line at the cursor.
///
/// The duplicate is inserted immediately after the selection / line.  The
/// caret is placed at the start of the duplicated content.
///
/// Returns `None` when the text is empty (nothing to duplicate).
pub fn duplicate(engine: &dyn EditorEngine) -> Option<Edit> {
    plan_duplicate(engine).map(|plan| plan.edit)
}

fn plan_duplicate(engine: &dyn EditorEngine) -> Option<Plan> {
    let text = engine.text();
    let selection = engine.selection().filter(|range| !range.is_empty());
    let range = selection
        .clone()
        .unwrap_or_else(|| line_range(&text, cursor_offset(engine)));
    if range.is_empty() {
        return None;
    }
    let fragment = &text[range.clone()];
    let separator = if selection.is_none() && !fragment.ends_with('\n') {
        if text[..range.start].ends_with("\r\n") {
            "\r\n"
        } else {
            "\n"
        }
    } else {
        ""
    };
    Some(Plan {
        edit: Edit {
            range: range.end..range.end,
            replacement: format!("{separator}{fragment}"),
        },
        new_start: range.end + separator.len(),
        old_block: range,
    })
}

/// Move the selected lines (or the line at the cursor) up by one line.
///
/// Returns the `Edit` that swaps the content.  Returns `None` when already
/// at the first line.
pub fn move_up(engine: &dyn EditorEngine) -> Option<Edit> {
    plan_move_up(engine).map(|plan| plan.edit)
}

/// An edit plus where the moved (or duplicated) block lands.
struct Plan {
    edit: Edit,
    /// Byte range of the block before the edit.
    old_block: Range<usize>,
    /// Byte offset where the block starts after the edit.
    new_start: usize,
}

fn plan_move_up(engine: &dyn EditorEngine) -> Option<Plan> {
    let text = engine.text();
    let cursor = cursor_offset(engine);
    let sel_range = match engine.selection() {
        Some(ref sel) if !sel.is_empty() => selected_lines_range(&text, sel),
        _ => line_range(&text, cursor),
    };
    if sel_range.start == 0 {
        return None;
    }
    // Line boundary before the selected lines.
    let above_start = text[..sel_range.start - 1]
        .rfind('\n')
        .map(|i| i + 1)
        .unwrap_or(0);
    let above_range = above_start..sel_range.start;
    let above = text[above_range.clone()].to_owned();
    let current = text[sel_range.clone()].to_owned();
    // Build the swapped text.  `above` always ends with `\n` (it is not the
    // first line).  If `current` does NOT end with `\n` (last line of the
    // buffer) we need to move the `\n` from above to after `current`.
    let replacement = if current.ends_with('\n') {
        // Both blocks carry a trailing newline: clean swap.
        current + &above
    } else {
        // current (last line, no newline) swaps with above (ends with a
        // newline). Move the whole line ending (CRLF or LF) from above to
        // after current, never leaving a stray `\r` behind.
        let (above_content, ending) = split_line_ending(&above);
        let ending = if ending.is_empty() { "\n" } else { ending };
        format!("{current}{ending}{above_content}")
    };
    Some(Plan {
        edit: Edit {
            range: above_range.start..sel_range.end,
            replacement,
        },
        old_block: sel_range,
        // The block now starts where the line above used to start.
        new_start: above_range.start,
    })
}

/// Move the selected lines (or the line at the cursor) down by one line.
///
/// Returns the `Edit` that swaps the content.  Returns `None` when already
/// at the last line.
pub fn move_down(engine: &dyn EditorEngine) -> Option<Edit> {
    plan_move_down(engine).map(|plan| plan.edit)
}

fn plan_move_down(engine: &dyn EditorEngine) -> Option<Plan> {
    let text = engine.text();
    let cursor = cursor_offset(engine);
    let sel_range = match engine.selection() {
        Some(ref sel) if !sel.is_empty() => selected_lines_range(&text, sel),
        _ => line_range(&text, cursor),
    };
    if sel_range.end >= text.len() {
        return None;
    }
    // Line boundary after the selected lines.
    let below_start = sel_range.end;
    let below_end = text[below_start..]
        .find('\n')
        .map(|i| below_start + i + 1)
        .unwrap_or(text.len());
    let below_range = below_start..below_end;
    let current = text[sel_range.clone()].to_owned();
    let below = text[below_range.clone()].to_owned();
    // Build the swapped text.  `below` may end with `\n` or not.
    // If it doesn't (last line) we need to inject a `\n` before `current`.
    let (replacement, offset_in_replacement) = if below.ends_with('\n') {
        // below keeps its trailing newline; clean swap.
        let offset = below.len();
        (below + &current, offset)
    } else {
        // below is the last line and has no trailing newline. Move the whole
        // line ending (CRLF or LF) from current before below's content.
        let (stripped, ending) = split_line_ending(&current);
        let ending = if ending.is_empty() { "\n" } else { ending };
        (
            format!("{below}{ending}{stripped}"),
            below.len() + ending.len(),
        )
    };
    Some(Plan {
        edit: Edit {
            range: sel_range.start..below_range.end,
            replacement,
        },
        old_block: sel_range.clone(),
        new_start: sel_range.start + offset_in_replacement,
    })
}

// ---------------------------------------------------------------------------
// Action entry point
// ---------------------------------------------------------------------------

/// The line actions the shell binds to its action registry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineAction {
    Duplicate,
    MoveUp,
    MoveDown,
}

impl LineAction {
    pub const ALL: [LineAction; 3] = [
        LineAction::Duplicate,
        LineAction::MoveUp,
        LineAction::MoveDown,
    ];

    /// Registry action name (`win.<name>`).
    pub fn action_name(self) -> &'static str {
        match self {
            LineAction::Duplicate => "duplicate-line",
            LineAction::MoveUp => "move-line-up",
            LineAction::MoveDown => "move-line-down",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            LineAction::Duplicate => "_Duplicate Line",
            LineAction::MoveUp => "Move Line _Up",
            LineAction::MoveDown => "Move Line _Down",
        }
    }
}

/// Run a line action on the live engine: the edit is checked against the
/// current revision and applied as exactly one undo step. Afterwards a
/// duplicate leaves the caret at the start of the copy; a move keeps the
/// moved text selected (or the caret at the start of the moved line when
/// nothing was selected). Returns `Ok(None)` when there is nothing to do
/// (empty document, first line up, last line down); the text is untouched.
pub fn run(engine: &dyn EditorEngine, action: LineAction) -> Result<Option<Version>, CommandError> {
    let expected = engine.version();
    let selection = engine.selection().filter(|range| !range.is_empty());
    let plan = match action {
        LineAction::Duplicate => plan_duplicate(engine),
        LineAction::MoveUp => plan_move_up(engine),
        LineAction::MoveDown => plan_move_down(engine),
    };
    let Some(plan) = plan else {
        return Ok(None);
    };
    engine.replace(expected, &plan.edit)?;
    let new_len = engine.text().len();
    let after = match (action, selection) {
        (LineAction::Duplicate, _) | (_, None) => plan.new_start..plan.new_start,
        (_, Some(selected)) => {
            let start = plan.new_start + (selected.start - plan.old_block.start);
            let end = plan.new_start + (selected.end - plan.old_block.start);
            start.min(new_len)..end.min(new_len)
        }
    };
    engine.select(after)?;
    Ok(Some(engine.version()))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MemoryEngine;

    /// Create a MemoryEngine pre-loaded with `text`.
    fn setup(text: &str) -> MemoryEngine {
        let engine = MemoryEngine::new();
        engine.load(text);
        engine
    }

    /// Apply the edit returned by `f`, verifying version and undo
    /// compatibility.
    fn apply<E: EditorEngine>(engine: &E, edit: &Edit) {
        let version = engine.version();
        engine
            .replace(version, edit)
            .expect("replace should succeed");
    }

    // -------- duplicate --------

    #[test]
    fn t030_duplicate_first_line() {
        let engine = setup("hello\nworld");
        // No selection → cursor defaults to 0 → duplicates "hello\n".
        // The action entry point leaves a caret (no selection) at the copy.
        run(&engine, LineAction::Duplicate).unwrap().unwrap();
        assert_eq!(engine.text(), "hello\nhello\nworld");
        assert!(engine.selection().is_none_or(|s| s.is_empty()));
        // Undo restores
        assert!(engine.undo());
        assert_eq!(engine.text(), "hello\nworld");
    }

    #[test]
    fn t030_duplicate_last_line_no_newline() {
        let engine = setup("hello\nworld");
        // Select part of the last line so we can target it.
        engine.select(6..11).unwrap(); // "world"
        let edit = duplicate(&engine).unwrap();
        apply(&engine, &edit);
        assert_eq!(engine.text(), "hello\nworldworld");
    }

    #[test]
    fn t030_duplicate_multiline_selection() {
        let engine = setup("abc\ndef\nghi");
        engine.select(0..7).unwrap(); // "abc\ndef" (including newline)
        let edit = duplicate(&engine).unwrap();
        apply(&engine, &edit);
        assert_eq!(engine.text(), "abc\ndefabc\ndef\nghi");
    }

    #[test]
    fn t030_duplicate_undo_restores() {
        let engine = setup("hello\nworld");
        let before = engine.text();
        let edit = duplicate(&engine).unwrap();
        let version = engine.version();
        engine.replace(version, &edit).unwrap();
        assert_ne!(engine.text(), before);
        assert!(engine.undo());
        assert_eq!(engine.text(), before);
    }

    #[test]
    fn t030_duplicate_empty_buffer_returns_none() {
        let engine = setup("");
        assert!(duplicate(&engine).is_none());
    }

    // -------- move up --------

    #[test]
    fn t030_move_up_first_line_noop() {
        let engine = setup("hello\nworld");
        // Cursor defaults to 0 (first line) – cannot move up.
        assert_eq!(move_up(&engine), None);
    }

    #[test]
    fn t030_move_up_second_line() {
        let engine = setup("hello\nworld");
        engine.select(6..11).unwrap(); // "world"
        let edit = move_up(&engine).unwrap();
        apply(&engine, &edit);
        assert_eq!(engine.text(), "world\nhello");
    }

    #[test]
    fn t030_move_up_undo_restores() {
        let engine = setup("hello\nworld");
        engine.select(6..11).unwrap(); // "world"
        let before = engine.text();
        let edit = move_up(&engine).unwrap();
        let version = engine.version();
        engine.replace(version, &edit).unwrap();
        assert_ne!(engine.text(), before);
        assert!(engine.undo());
        assert_eq!(engine.text(), before);
    }

    #[test]
    fn t030_move_up_single_line_noop() {
        let engine = setup("only one line");
        assert_eq!(move_up(&engine), None);
    }

    // -------- move down --------

    #[test]
    fn t030_move_down_last_line_noop() {
        let engine = setup("hello\nworld");
        engine.select(6..11).unwrap(); // "world"
        assert_eq!(move_down(&engine), None);
    }

    #[test]
    fn t030_move_down_first_line() {
        let engine = setup("hello\nworld");
        // No selection → cursor 0 → first line "hello\n"
        let edit = move_down(&engine).unwrap();
        apply(&engine, &edit);
        assert_eq!(engine.text(), "world\nhello");
    }

    #[test]
    fn t030_move_down_undo_restores() {
        let engine = setup("hello\nworld");
        let before = engine.text();
        let edit = move_down(&engine).unwrap();
        let version = engine.version();
        engine.replace(version, &edit).unwrap();
        assert_ne!(engine.text(), before);
        assert!(engine.undo());
        assert_eq!(engine.text(), before);
    }

    #[test]
    fn t030_move_down_single_line_noop() {
        let engine = setup("only one line");
        assert_eq!(move_down(&engine), None);
    }

    // -------- Acceptance test from T030 spec --------

    #[test]
    fn t030_first_line_last_line_and_multiline_selection_each_undo_one() {
        // ---- duplicate: first line ----
        let engine = setup("first line\nsecond line\nthird line");
        // No selection → first line
        let before = engine.text();
        let edit = duplicate(&engine).unwrap();
        engine.replace(engine.version(), &edit).unwrap();
        assert_ne!(engine.text(), before);
        assert!(engine.undo());
        assert_eq!(engine.text(), before);
        assert!(!engine.undo());

        // ---- duplicate: last line (no trailing newline) ----
        let engine2 = setup("first line\nsecond line\nlast");
        engine2.select(22..26).unwrap(); // "last"
        let before2 = engine2.text();
        let edit2 = duplicate(&engine2).unwrap();
        engine2.replace(engine2.version(), &edit2).unwrap();
        assert_ne!(engine2.text(), before2);
        assert!(engine2.undo());
        assert_eq!(engine2.text(), before2);
        assert!(!engine2.undo());

        // ---- duplicate: multiline selection ----
        let engine3 = setup("line a\nline b\nline c\nline d");
        engine3.select(0..12).unwrap(); // "line a\nline b\n"
        let before3 = engine3.text();
        let edit3 = duplicate(&engine3).unwrap();
        engine3.replace(engine3.version(), &edit3).unwrap();
        assert_ne!(engine3.text(), before3);
        assert!(engine3.undo());
        assert_eq!(engine3.text(), before3);
        assert!(!engine3.undo());

        // ---- move up: second line ----
        let engine4 = setup("line a\nline b\nline c\nline d");
        engine4.select(7..13).unwrap(); // "line b\n"
        let before4 = engine4.text();
        let edit4 = move_up(&engine4).unwrap();
        engine4.replace(engine4.version(), &edit4).unwrap();
        assert_ne!(engine4.text(), before4);
        assert!(engine4.undo());
        assert_eq!(engine4.text(), before4);
        assert!(!engine4.undo());

        // ---- move down: second line ----
        let engine5 = setup("line a\nline b\nline c\nline d");
        engine5.select(7..13).unwrap(); // "line b\n"
        let before5 = engine5.text();
        let edit5 = move_down(&engine5).unwrap();
        engine5.replace(engine5.version(), &edit5).unwrap();
        assert_ne!(engine5.text(), before5);
        assert!(engine5.undo());
        assert_eq!(engine5.text(), before5);
        assert!(!engine5.undo());
    }

    // -------- Selection tracking --------

    #[test]
    fn t030_move_up_preserves_selection() {
        let engine = setup("aaa\nbbb\nccc");
        engine.select(4..7).unwrap(); // "bbb"
        let edit = move_up(&engine).unwrap();
        apply(&engine, &edit);
        assert_eq!(engine.text(), "bbb\naaa\nccc");
        // Selected content "bbb" moved to line 1
        assert!(engine.selection().is_some_and(|s| s.start == 0));
    }

    #[test]
    fn t030_move_down_preserves_selection() {
        let engine = setup("aaa\nbbb\nccc");
        engine.select(4..7).unwrap(); // "bbb"
        let edit = move_down(&engine).unwrap();
        apply(&engine, &edit);
        assert_eq!(engine.text(), "aaa\nccc\nbbb");
        assert!(engine.selection().is_some_and(|s| s.end == 11));
    }

    #[test]
    fn t030_move_up_with_multiline_selection() {
        let engine = setup("line a\nline b\nline c\nline d");
        engine.select(7..19).unwrap(); // "line b\nline c\n"
        let edit = move_up(&engine).unwrap();
        apply(&engine, &edit);
        assert_eq!(engine.text(), "line b\nline c\nline a\nline d");
        assert!(engine.undo());
        assert_eq!(engine.text(), "line a\nline b\nline c\nline d");
    }

    #[test]
    fn t030_move_down_with_multiline_selection() {
        let engine = setup("line a\nline b\nline c\nline d");
        engine.select(7..19).unwrap(); // "line b\nline c\n"
        let edit = move_down(&engine).unwrap();
        apply(&engine, &edit);
        assert_eq!(engine.text(), "line a\nline d\nline b\nline c");
        assert!(engine.undo());
        assert_eq!(engine.text(), "line a\nline b\nline c\nline d");
    }

    // -------- SourceEngine integration --------

    #[test]
    fn t030_source_duplicate_undo() {
        crate::gtk_thread::run(|| {
            use crate::SourceEngine;
            let engine = SourceEngine::new();
            engine.load("hello\nworld");
            let edit = duplicate(&engine).unwrap();
            let version = engine.version();
            let _new_version = engine.replace(version, &edit).unwrap();
            assert_eq!(engine.text(), "hello\nhello\nworld");
            assert!(engine.undo());
            assert_eq!(engine.text(), "hello\nworld");
            assert!(!engine.undo());
        });
    }

    #[test]
    fn t030_source_move_up_undo() {
        crate::gtk_thread::run(|| {
            use crate::SourceEngine;
            let engine = SourceEngine::new();
            engine.load("aaa\nbbb\nccc");
            engine.select(4..7).unwrap(); // "bbb"
            let edit = move_up(&engine).unwrap();
            let version = engine.version();
            let _new_version = engine.replace(version, &edit).unwrap();
            assert_eq!(engine.text(), "bbb\naaa\nccc");
            assert!(engine.undo());
            assert_eq!(engine.text(), "aaa\nbbb\nccc");
            assert!(!engine.undo());
        });
    }

    #[test]
    fn t030_source_move_down_undo() {
        crate::gtk_thread::run(|| {
            use crate::SourceEngine;
            let engine = SourceEngine::new();
            engine.load("aaa\nbbb\nccc");
            engine.select(4..7).unwrap(); // "bbb"
            let edit = move_down(&engine).unwrap();
            let version = engine.version();
            let _new_version = engine.replace(version, &edit).unwrap();
            assert_eq!(engine.text(), "aaa\nccc\nbbb");
            assert!(engine.undo());
            assert_eq!(engine.text(), "aaa\nbbb\nccc");
            assert!(!engine.undo());
        });
    }

    // -------- Action entry point on the live GtkSourceView engine --------

    #[test]
    fn t030_run_actions_on_source_engine_one_undo_each() {
        crate::gtk_thread::run(|| {
            use crate::SourceEngine;
            let original = "önce\nİki 😀\nüç";
            let engine = SourceEngine::new();
            engine.load(original);

            // Move the selected middle line (non-ASCII) down: the moved text
            // stays selected and one undo restores the document.
            let iki = original.find('İ').unwrap();
            let end = iki + "İki 😀".len();
            engine.select(iki..end).unwrap();
            let loaded = engine.version();
            let moved = run(&engine, LineAction::MoveDown).unwrap().unwrap();
            assert!(moved.revision > loaded.revision);
            let expected = "önce\nüç\nİki 😀";
            assert_eq!(engine.text(), expected);
            let at = expected.find('İ').unwrap();
            assert_eq!(engine.selection(), Some(at..expected.len()));
            assert!(engine.undo());
            assert_eq!(engine.text(), original);
            assert!(!engine.undo(), "exactly one undo step");

            // Move up from the first line: nothing happens, nothing to undo.
            engine.select(0.."önce".len()).unwrap();
            assert_eq!(run(&engine, LineAction::MoveUp), Ok(None));
            assert_eq!(engine.text(), original);
            assert!(!engine.undo());

            // Duplicate leaves a caret, not a selection.
            engine.select(0.."önce".len()).unwrap();
            run(&engine, LineAction::Duplicate).unwrap().unwrap();
            assert_eq!(engine.text(), "önceönce\nİki 😀\nüç");
            assert_eq!(engine.selection(), None);
            assert!(engine.undo());
            assert_eq!(engine.text(), original);
            assert!(!engine.undo());
        });
    }

    #[test]
    fn t030_run_move_up_keeps_selection_on_memory_engine() {
        let engine = setup("aaa\nbbb\nccc");
        engine.select(4..7).unwrap();
        let before = engine.version();
        run(&engine, LineAction::MoveUp).unwrap().unwrap();
        assert_eq!(engine.text(), "bbb\naaa\nccc");
        assert_eq!(engine.selection(), Some(0..3));
        assert!(engine.version().revision > before.revision);
        assert!(engine.undo());
        assert_eq!(engine.text(), "aaa\nbbb\nccc");
        assert!(!engine.undo());
    }

    /// With no selection, the live engine's caret picks the current line.
    #[test]
    fn t034_source_caret_line_actions_use_current_line() {
        crate::gtk_thread::run(|| {
            use crate::SourceEngine;
            let original = "aaa\nbğb\nccc";
            let engine = SourceEngine::new();
            engine.load(original);
            // Collapsed caret inside the second line, after the "ğ".
            let at = "aaa\nbğ".len();
            engine.select(at..at).unwrap();
            assert_eq!(engine.selection(), None);
            assert_eq!(engine.caret(), Some(at));

            run(&engine, LineAction::MoveUp).unwrap().unwrap();
            assert_eq!(engine.text(), "bğb\naaa\nccc");
            assert!(engine.undo());
            assert_eq!(engine.text(), original);
            assert!(!engine.undo(), "exactly one undo step");

            engine.select(at..at).unwrap();
            run(&engine, LineAction::Duplicate).unwrap().unwrap();
            assert_eq!(engine.text(), "aaa\nbğb\nbğb\nccc");
            assert!(engine.undo());
            assert_eq!(engine.text(), original);
            assert!(!engine.undo());
        });
    }

    #[test]
    fn t036_duplicate_unterminated_current_line_inserts_matching_separator() {
        crate::gtk_thread::run(|| {
            for (original, separator) in [("baş\r\nson", "\r\n"), ("baş\nson", "\n"), ("son", "\n")]
            {
                let engine = crate::SourceEngine::new();
                engine.load(original);
                let caret = original.len();
                engine.select(caret..caret).unwrap();
                run(&engine, LineAction::Duplicate).unwrap().unwrap();
                assert_eq!(engine.text(), format!("{original}{separator}son"));
                assert_eq!(engine.caret(), Some(caret + separator.len()));
                assert!(engine.undo());
                assert_eq!(engine.text(), original);
                assert!(!engine.undo());
            }
        });
    }

    #[test]
    fn t030_line_action_names_are_unique() {
        let names: Vec<_> = LineAction::ALL.iter().map(|a| a.action_name()).collect();
        assert_eq!(names, ["duplicate-line", "move-line-up", "move-line-down"]);
        assert!(LineAction::ALL.iter().all(|a| !a.label().is_empty()));
    }

    // -------- CRLF line-ending preservation --------

    #[test]
    fn t036_crlf_line_moves_preserve_endings() {
        let original = "aaa\r\nbbb";

        // Move the final CRLF line up: the CRLF separator must move with it,
        // not degrade into a bare LF plus a stray CR.
        let up = setup(original);
        up.select("aaa\r\n".len()..original.len()).unwrap(); // "bbb"
        let edit = move_up(&up).unwrap();
        apply(&up, &edit);
        assert_eq!(up.text(), "bbb\r\naaa");
        assert!(up.undo());
        assert_eq!(up.text(), original);
        assert!(!up.undo(), "CRLF move up is one undo step");

        // Move the first line down past the unterminated final line.
        let down = setup(original);
        down.select(0.."aaa".len()).unwrap();
        let edit = move_down(&down).unwrap();
        apply(&down, &edit);
        assert_eq!(down.text(), "bbb\r\naaa");
        assert!(down.undo());
        assert_eq!(down.text(), original);
        assert!(!down.undo(), "CRLF move down is one undo step");

        // A multi-line block ending at an unterminated final line keeps every
        // original separator intact.
        let mixed = setup("one\r\ntwo\nthree\r\nfour");
        mixed.select("one\r\n".len()..mixed.text().len()).unwrap();
        let edit = move_up(&mixed).unwrap();
        apply(&mixed, &edit);
        assert_eq!(mixed.text(), "two\nthree\r\nfour\r\none");
        assert!(mixed.undo());
        assert_eq!(mixed.text(), "one\r\ntwo\nthree\r\nfour");
    }

    // -------- Edge cases --------

    #[test]
    fn t030_duplicate_last_line_with_trailing_newline() {
        let engine = setup("line1\nline2\n");
        // Select part of last line
        engine.select(6..12).unwrap(); // "line2\n"
        let edit = duplicate(&engine).unwrap();
        apply(&engine, &edit);
        assert_eq!(engine.text(), "line1\nline2\nline2\n");
    }

    #[test]
    fn t030_move_up_at_top_with_selection_returns_none() {
        let engine = setup("aaa\nbbb\nccc");
        engine.select(0..3).unwrap(); // "aaa" on first line
        assert_eq!(move_up(&engine), None);
    }

    #[test]
    fn t030_move_down_at_bottom_with_selection_returns_none() {
        let engine = setup("aaa\nbbb\nccc");
        engine.select(8..11).unwrap(); // "ccc" on last line
        assert_eq!(move_down(&engine), None);
    }

    #[test]
    fn t030_move_up_second_line_no_selection() {
        let engine = setup("aaa\nbbb\nccc");
        // No selection → cursor defaults to 0 → first line → noop
        assert_eq!(move_up(&engine), None);
    }

    #[test]
    fn t030_duplicate_selection_at_end() {
        let engine = setup("hello");
        engine.select(0..5).unwrap(); // "hello"
        let edit = duplicate(&engine).unwrap();
        apply(&engine, &edit);
        assert_eq!(engine.text(), "hellohello");
    }
}
