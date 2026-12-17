//! T073 tests for Sort and clean lines.

use super::*;
use rustpad_contracts::{DocumentId, Revision};

const VERSION: Version = Version {
    document: DocumentId(73),
    revision: Revision(3),
};

fn snapshot(text: &str, selection: Option<Selection>) -> Snapshot<'_> {
    Snapshot {
        version: VERSION,
        text,
        selection,
    }
}

/// Run an operation and apply the approved edit, as the GTK thread would.
fn apply_op(text: &str, selection: Option<Selection>, op: LineOperation) -> (String, LinesOutcome) {
    let outcome = run_lines(&snapshot(text, selection), op).unwrap();
    let mut out = text.to_owned();
    if let Some(edit) = outcome.clone().into_edit(VERSION).unwrap() {
        out.replace_range(edit.range, &edit.replacement);
    }
    (out, outcome)
}

fn whole(text: &str, op: LineOperation) -> String {
    apply_op(text, None, op).0
}

/// A minimal live document. Each approved edit is one undo entry, the way the
/// editor commits a tool edit as one native user action.
struct Doc {
    text: String,
    version: Version,
    undo: Vec<(Selection, String)>,
}

impl Doc {
    fn new(text: &str) -> Self {
        Self {
            text: text.to_owned(),
            version: VERSION,
            undo: Vec::new(),
        }
    }

    fn run(&self, selection: Option<Selection>, op: LineOperation) -> LinesOutcome {
        run_lines(
            &Snapshot {
                version: self.version,
                text: &self.text,
                selection,
            },
            op,
        )
        .unwrap()
    }

    /// Returns whether an edit (and an undo entry) was made.
    fn commit(&mut self, outcome: LinesOutcome) -> Result<bool, CommandError> {
        let Some(edit) = outcome.into_edit(self.version)? else {
            return Ok(false);
        };
        let removed = self.text[edit.range.clone()].to_owned();
        self.text
            .replace_range(edit.range.clone(), &edit.replacement);
        self.undo.push((
            edit.range.start..edit.range.start + edit.replacement.len(),
            removed,
        ));
        self.version.revision.0 += 1;
        Ok(true)
    }

    fn undo(&mut self) -> bool {
        let Some((range, original)) = self.undo.pop() else {
            return false;
        };
        self.text.replace_range(range, &original);
        self.version.revision.0 += 1;
        true
    }
}

#[test]
fn t073_sort_ascending_and_descending_keep_final_newline_state() {
    use LineOperation::*;
    let text = "pear\nApple\napple\nPear\n";
    assert_eq!(whole(text, SortAscending), "Apple\nPear\napple\npear\n");
    assert_eq!(whole(text, SortDescending), "pear\napple\nPear\nApple\n");
    // No final newline stays absent, whichever line lands last.
    assert_eq!(whole("b\na\nc", SortAscending), "a\nb\nc");
    assert_eq!(whole("b\na\nc", SortDescending), "c\nb\na");
    // Blank lines are ordinary (smallest) lines for sorting.
    assert_eq!(whole("b\n\na\n", SortAscending), "\na\nb\n");
    // Duplicates are kept by sorting.
    assert_eq!(whole("b\na\nb", SortDescending), "b\nb\na");
}

#[test]
fn t073_sort_keeps_line_endings_in_place() {
    use LineOperation::*;
    // Endings are positional: CRLF stays in slot 0, LF in slot 1, none last.
    assert_eq!(whole("b\r\na\nc", SortAscending), "a\r\nb\nc");
    assert_eq!(whole("b\ra\r", SortAscending), "a\rb\r");
    assert_eq!(whole("c\r\nb\r\na\r\n", SortAscending), "a\r\nb\r\nc\r\n");
}

#[test]
fn t073_first_duplicate_survives_in_place() {
    use LineOperation::RemoveDuplicates;
    let (out, outcome) = apply_op("b\na\nb\nc\na\n", None, RemoveDuplicates);
    assert_eq!(out, "b\na\nc\n");
    assert_eq!((outcome.lines_before, outcome.lines_after), (5, 3));
    assert_eq!(outcome.status_message(), "Removed 2 duplicate lines");
    // The first "b" survives at the top. If the last one survived, the result
    // would be "a\nb".
    assert_eq!(whole("b\na\nb", RemoveDuplicates), "b\na");
    // The first occurrence keeps its own CRLF. The last survivor takes the
    // block's final ending.
    assert_eq!(whole("x\r\ny\nx\n", RemoveDuplicates), "x\r\ny\n");
    assert_eq!(whole("x\ny\r\nx", RemoveDuplicates), "x\ny");
    // Exact content comparison: case and trailing spaces differ.
    let (out, outcome) = apply_op("a\na \nA\n", None, RemoveDuplicates);
    assert_eq!(out, "a\na \nA\n");
    assert!(!outcome.changed);
    assert_eq!(outcome.into_edit(VERSION), Ok(None));
}

#[test]
fn t073_remove_empty_and_whitespace_only_lines() {
    use LineOperation::RemoveBlank;
    let (out, outcome) = apply_op("a\n\n  \t\nb\r\n \r\n\u{3000}\nc", None, RemoveBlank);
    assert_eq!(out, "a\nb\r\nc");
    assert_eq!(outcome.removed(), 4);
    assert_eq!(
        outcome.status_message(),
        "Removed 4 empty or whitespace-only lines"
    );
    // Final newline kept when the removed trailing line had one.
    assert_eq!(whole("a\n\n", RemoveBlank), "a\n");
    assert_eq!(whole("a\n \n", RemoveBlank), "a\n");
    // Final newline stays absent when the removed last line had none.
    assert_eq!(whole("a\n ", RemoveBlank), "a");
    // A zero-width space is not whitespace: that line is content.
    assert_eq!(whole("\u{200b}\n\n", RemoveBlank), "\u{200b}\n");
    // Everything blank removes the whole scope.
    let (out, outcome) = apply_op("\n \n", None, RemoveBlank);
    assert_eq!(out, "");
    assert_eq!(outcome.lines_after, 0);
}

#[test]
fn t073_selection_expands_to_touched_lines_and_keeps_prefix_and_suffix() {
    use LineOperation::*;
    let text = "top\ncherry\nbanana\napple\nbottom\n";
    let cherry = text.find("cherry").unwrap();
    let apple = text.find("apple").unwrap();
    let bottom = text.find("bottom").unwrap();

    // Mid-line start and mid-line end cover the three middle lines.
    let (out, outcome) = apply_op(text, Some(cherry + 1..apple + 2), SortAscending);
    assert_eq!(out, "top\napple\nbanana\ncherry\nbottom\n");
    assert_eq!(outcome.scope, cherry..bottom);
    assert_eq!(outcome.after, cherry..bottom);
    let edit = outcome.into_edit(VERSION).unwrap().unwrap();
    assert_eq!(edit.range, cherry..bottom);
    assert_eq!(&out[..cherry], &text[..cherry]);
    assert_eq!(&out[bottom..], &text[bottom..]);

    // A selection ending at column 0 of "apple" leaves "apple" alone.
    let (out, outcome) = apply_op(text, Some(cherry..apple), SortAscending);
    assert_eq!(out, "top\nbanana\ncherry\napple\nbottom\n");
    assert_eq!(outcome.scope, cherry..apple);

    // The unterminated last line stays unterminated after moving.
    let (out, _) = apply_op("z\ny\nx", Some(2..5), SortAscending);
    assert_eq!(out, "z\nx\ny");

    // Multi-byte lines: the selection ends after the last byte of "çay".
    let text = "önce\nzeta\nçay\nara\nson";
    let zeta = text.find("zeta").unwrap();
    let ara = text.find("ara").unwrap();
    let (out, outcome) = apply_op(text, Some(zeta + 1..ara - 1), SortDescending);
    assert_eq!(out, "önce\nçay\nzeta\nara\nson");
    assert_eq!(outcome.scope, zeta..ara);

    // A single-line scope never changes.
    let (out, outcome) = apply_op("b\na\n", Some(0..1), SortAscending);
    assert_eq!(out, "b\na\n");
    assert_eq!(outcome.into_edit(VERSION), Ok(None));
}

/// Regression: a selection boundary between the CR and LF of a CRLF must not
/// split the line ending into a separate empty line.
#[test]
fn t073_selection_boundary_inside_crlf_keeps_whole_line() {
    let text = "b\r\na\r\nc";
    let (out, outcome) = apply_op(text, Some(2..text.len()), LineOperation::SortAscending);
    assert_eq!(outcome.scope, 0..text.len());
    assert_eq!(out, "a\r\nb\r\nc");

    // Ending after the CR still takes the whole CRLF.
    let (_, outcome) = apply_op(text, Some(0..2), LineOperation::SortAscending);
    assert_eq!(outcome.scope, 0..3);
}

#[test]
fn t073_leading_bom_stays_in_front() {
    let (out, outcome) = apply_op("\u{feff}b\na\n", None, LineOperation::SortAscending);
    assert_eq!(out, "\u{feff}a\nb\n");
    assert_eq!(outcome.scope.start, '\u{feff}'.len_utf8());
    let (out, _) = apply_op("\u{feff}b\na\n", Some(0..5), LineOperation::SortDescending);
    assert_eq!(out, "\u{feff}b\na\n");
    // A BOM-only document has no lines and no edit.
    let (out, outcome) = apply_op("\u{feff}", None, LineOperation::RemoveBlank);
    assert_eq!(out, "\u{feff}");
    assert_eq!(outcome.status_message(), "No lines to process");
}

/// The acceptance check: for each operation the selected block changes, the
/// prefix and suffix bytes are untouched, the edit is one undo entry, and one
/// Undo restores the exact original.
#[test]
fn t073_each_operation_is_one_edit_and_one_undo_with_untouched_prefix_and_suffix() {
    let original = "\u{feff}keep\r\nb\n\nb\n  \na\nend";
    let start = original.find('b').unwrap();
    let end = original.find("end").unwrap();
    let prefix = &original[..start];
    let suffix = &original[end..];
    let cases = [
        (LineOperation::SortAscending, "\n  \na\nb\nb\n"),
        (LineOperation::SortDescending, "b\nb\na\n  \n\n"),
        (LineOperation::RemoveDuplicates, "b\n\n  \na\n"),
        (LineOperation::RemoveBlank, "b\nb\na\n"),
    ];
    for (op, block) in cases {
        let mut doc = Doc::new(original);
        let outcome = doc.run(Some(start..end), op);
        assert!(outcome.changed, "{op:?}");
        let after = outcome.after.clone();
        assert!(doc.commit(outcome).unwrap(), "{op:?}");
        assert_eq!(doc.text, format!("{prefix}{block}{suffix}"), "{op:?}");
        assert_eq!(&doc.text[after.clone()], block, "{op:?}");
        assert_eq!(doc.undo.len(), 1, "{op:?}: one undo entry");

        // Running again on the reported range is a no-op: no second entry.
        let again = doc.run(Some(after), op);
        assert!(!again.changed, "{op:?}");
        assert!(!doc.commit(again).unwrap(), "{op:?}");
        assert_eq!(doc.undo.len(), 1, "{op:?}");

        assert!(doc.undo(), "{op:?}");
        assert_eq!(doc.text, original, "{op:?}: one Undo restores exactly");
        assert!(!doc.undo(), "{op:?}: exactly one undo step");
    }
}

#[test]
fn t073_stale_foreign_and_invalid_targets_leave_text_unchanged() {
    let mut doc = Doc::new("ğb\nğa\n");
    let outcome = doc.run(None, LineOperation::SortAscending);
    // The document changed after the snapshot was taken.
    doc.version.revision.0 += 1;
    assert_eq!(
        doc.commit(outcome.clone()),
        Err(CommandError::StaleRevision)
    );
    let mut other = doc.version;
    other.document = DocumentId(74);
    assert_eq!(outcome.into_edit(other), Err(CommandError::WrongDocument));
    assert_eq!(doc.text, "ğb\nğa\n");
    assert!(doc.undo.is_empty());

    // Inside "ğ", reversed, and out of bounds.
    let reversed = Selection { start: 3, end: 1 };
    for selection in [1..3, reversed, 0..99] {
        assert_eq!(
            run_lines(
                &snapshot("ğb\nğa\n", Some(selection.clone())),
                LineOperation::RemoveBlank
            ),
            Err(CommandError::InvalidSelection),
            "{selection:?}"
        );
    }
}

#[test]
fn t073_empty_caret_and_unchanged_targets() {
    use LineOperation::*;
    for op in LineOperation::ALL {
        let (out, outcome) = apply_op("", None, op);
        assert_eq!(out, "");
        assert_eq!(outcome.lines_before, 0);
        assert_eq!(outcome.status_message(), "No lines to process");
        assert_eq!(outcome.into_edit(VERSION), Ok(None));
    }
    // A collapsed caret targets the whole document.
    assert_eq!(apply_op("b\na", Some(2..2), SortAscending).0, "a\nb");
    let (_, outcome) = apply_op("a\nb\n", None, SortAscending);
    assert_eq!(
        outcome.status_message(),
        "Lines are already in ascending order"
    );
    assert_eq!(outcome.into_edit(VERSION), Ok(None));
    let (_, outcome) = apply_op("a\nb\n", None, SortDescending);
    assert_eq!(outcome.status_message(), "Sorted 2 lines descending");
    let (_, outcome) = apply_op("a\na\n", None, RemoveDuplicates);
    assert_eq!(outcome.status_message(), "Removed 1 duplicate line");
    let (_, outcome) = apply_op("a\n", None, RemoveBlank);
    assert_eq!(
        outcome.status_message(),
        "No empty or whitespace-only lines"
    );
}

#[test]
fn t073_action_names_are_unique_and_do_not_shadow_editor_line_actions() {
    let names: Vec<_> = LineOperation::ALL
        .iter()
        .map(|op| op.action_name())
        .collect();
    for (i, a) in names.iter().enumerate() {
        assert!(!names[i + 1..].contains(a), "{a}");
        for editor in ["duplicate-line", "move-line-up", "move-line-down"] {
            assert_ne!(*a, editor);
        }
    }
    assert!(LineOperation::ALL
        .iter()
        .all(|op| !op.label().is_empty() && op.may_edit()));
}
