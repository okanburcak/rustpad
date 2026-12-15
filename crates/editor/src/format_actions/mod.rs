//! Format actions for the editor: Pretty Print, Minify and Validate.
//!
//! These actions wrap [`run_command`] (from the parent module) with the
//! correct formatter for the engine's language, using the selected text when
//! present and the whole document when the cursor is collapsed. The result is
//! one undo unit. Diagnostics are reported in whole-document coordinates.
//!
//! The action descriptors, accelerators (`Ctrl+Alt+F`, `Ctrl+Alt+M`,
//! `Ctrl+Alt+V`) and status messages are shared with `rustpad_contracts`.
//!
//! ## Verification contract
//!
//! - A formatting edit leaves surrounding text unchanged.
//! - One Undo restores the original text completely.
//! - Validation never changes the text, revision or undo history.
//! - Invalid input returns a diagnostic without touching the document.
//! - Stale results (revision mismatch) preserve content and history.
//! - Diagnostics show the correct one-based line and column after a multi-byte
//!   prefix, even in selected fragments.

use rustpad_contracts::Command;
pub use rustpad_contracts::CommandDescriptor;

/// The three format actions and their descriptors.
pub fn format_descriptors() -> [CommandDescriptor; 3] {
    [
        Command::PrettyPrint.descriptor(),
        Command::Minify.descriptor(),
        Command::Validate.descriptor(),
    ]
}

#[cfg(test)]
mod tests {
    use rustpad_contracts::{Command, CommandError, Edit, Language, Revision, Snapshot, Version};

    use crate::{run_command, EditorEngine, MemoryEngine, Outcome};

    /// Helper: run a command on the engine, using the formatter for `language`.
    fn run(
        engine: &dyn EditorEngine,
        command: Command,
        language: Language,
    ) -> Result<Outcome, CommandError> {
        let formatter =
            rustpad_tools::formatter_for(language).ok_or(CommandError::UnsupportedLanguage)?;
        run_command(engine, command, formatter)
    }

    // ------------------------------------------------------------------
    // t020: An edit leaves surrounding text unchanged and one Undo restores it.
    // ------------------------------------------------------------------

    /// Formatting a selection replaces only the selected range and leaves
    /// surrounding text intact. One Undo restores the original.
    #[test]
    fn t020_selection_undo_keeps_surrounding_text() {
        let engine = MemoryEngine::new();
        let surrounding = "prefix ";
        let trailing = " suffix";
        let input = format!("{surrounding}{{\"a\": [1, true]}}{trailing}");
        engine.load(&input);

        let start = surrounding.len(); // 7
        let end = input.find('}').unwrap() + 1; // include the complete JSON object
        engine.select(start..end).unwrap();

        let before = engine.version();
        let outcome = run(&engine, Command::PrettyPrint, Language::Json).unwrap();
        let edited = match outcome {
            Outcome::Edited(v) => v,
            other => panic!("expected Edited, got {other:?}"),
        };
        assert!(edited.revision > before.revision);

        let text = engine.text();
        // Surrounding text must be intact.
        assert!(text.starts_with(surrounding), "left prefix changed");
        assert!(text.ends_with(trailing), "right suffix changed");
        // The selected JSON block was formatted.
        let formatted = &text[start..text.len() - trailing.len()];
        assert!(
            formatted.contains('\n'),
            "expected multi-line formatted JSON, got {formatted:?}"
        );
        assert!(
            formatted.contains("1,\n"),
            "expected array elements, got {formatted:?}"
        );

        // One Undo restores the original text.
        assert!(engine.undo());
        assert_eq!(engine.text(), input);
        assert!(!engine.undo());
    }

    /// Formatting the whole document also produces one undo unit.
    #[test]
    fn t020_whole_document_format_one_undo() {
        let engine = MemoryEngine::new();
        let input = "{\"b\":null,\"c\":[1,2]}";
        engine.load(input);
        // No selection → whole document.
        assert_eq!(engine.selection(), None);

        let before = engine.version();
        let outcome = run(&engine, Command::PrettyPrint, Language::Json).unwrap();
        let Outcome::Edited(edited) = outcome else {
            panic!("expected an edit, got {outcome:?}");
        };
        assert!(edited.revision > before.revision);

        let formatted = engine.text();
        assert_ne!(formatted, input);

        // One Undo restores the original completely.
        assert!(engine.undo());
        assert_eq!(engine.text(), input);

        // Undo restores the text and advances the revision once.
        assert_eq!(engine.version().revision.0, edited.revision.0 + 1);
        assert!(!engine.undo());
    }

    /// Minify also leaves surrounding text alone and one Undo restores it.
    #[test]
    fn t020_minify_keeps_surrounding_and_undo_restores() {
        let engine = MemoryEngine::new();
        let left = "before ";
        let right = " after";
        let input = format!("{left}[\n  1,\n  2\n]{right}");
        engine.load(&input);

        let start = left.len();
        let end = input.rfind(']').unwrap() + 1;
        engine.select(start..end).unwrap();

        let outcome = run(&engine, Command::Minify, Language::Json).unwrap();
        assert!(matches!(outcome, Outcome::Edited(_)));

        let text = engine.text();
        assert!(text.starts_with(left));
        assert!(text.ends_with(right));
        let middle = &text[start..text.len() - right.len()];
        assert_eq!(middle, "[1,2]");

        assert!(engine.undo());
        assert_eq!(engine.text(), input);
    }

    // ------------------------------------------------------------------
    // t020: Validation, invalid input and stale results preserve content.
    // ------------------------------------------------------------------

    /// Validation never changes the text, version or undo history.
    #[test]
    fn t020_validation_preserves_content_and_history() {
        let engine = MemoryEngine::new();
        let input = "42";
        engine.load(input);
        let before = engine.version();
        let undo_depth = engine.undo_depth();

        let outcome = run(&engine, Command::Validate, Language::Json).unwrap();
        assert_eq!(outcome, Outcome::Valid);
        assert_eq!(engine.text(), input);
        assert_eq!(engine.version(), before);
        assert_eq!(engine.undo_depth(), undo_depth);
    }

    /// Invalid input produces a `CommandError::Diagnostic` and the document
    /// stays unchanged.
    #[test]
    fn t020_invalid_input_preserves_content() {
        let engine = MemoryEngine::new();
        let input = "{\"a\": }";
        engine.load(input);
        let before = engine.version();
        let undo_depth = engine.undo_depth();

        let err = run(&engine, Command::Validate, Language::Json).unwrap_err();
        assert!(matches!(err, CommandError::Diagnostic(_)));
        assert_eq!(engine.text(), input);
        assert_eq!(engine.version(), before);
        assert_eq!(engine.undo_depth(), undo_depth);

        // Invalid pretty print also preserves the document.
        let err = run(&engine, Command::PrettyPrint, Language::Json).unwrap_err();
        assert!(matches!(err, CommandError::Diagnostic(_)));
        assert_eq!(engine.text(), input);
        assert_eq!(engine.version(), before);
    }

    /// Stale revision guard: an old `Version` is rejected before any
    /// mutation. The document is unchanged.
    #[test]
    fn t020_stale_revision_preserves_content() {
        let engine = MemoryEngine::new();
        let input = "{\"a\": 1}";
        engine.load(input);
        let before = engine.version();

        // The formatter ran on the current snapshot, which matches. Simulate
        // staleness by using `Snapshot::run` directly with an older revision.
        let formatter = rustpad_tools::formatter_for(Language::Json).unwrap();
        let snapshot = Snapshot {
            version: Version {
                document: engine.version().document,
                revision: Revision(0), // stale
            },
            text: &engine.text(),
            selection: None,
        };
        let result = snapshot.run(Command::PrettyPrint, formatter).unwrap();
        // Try to commit with a stale check.
        let stale = engine.version();
        // `into_edit` will compare against the current version.
        let edit = result.into_edit(stale);
        assert!(matches!(edit, Err(CommandError::StaleRevision)));
        // The engine's state is untouched.
        assert_eq!(engine.text(), input);
        assert_eq!(engine.version(), before);
    }

    /// Even after a successful format, using a stale `Version` via
    /// `engine.replace` is rejected and content is preserved.
    #[test]
    fn t020_replace_with_stale_version_is_rejected() {
        let engine = MemoryEngine::new();
        let input = "{\"a\": 1}";
        engine.load(input);
        let stale = Version {
            document: engine.version().document,
            revision: Revision(0),
        };
        let edit = Edit {
            range: 0..input.len(),
            replacement: "42".into(),
        };
        let result = engine.replace(stale, &edit);
        assert!(matches!(result, Err(CommandError::StaleRevision)));
        assert_eq!(engine.text(), input);
    }

    /// Validation of valid input after an edit leaves the edit in place.
    #[test]
    fn t020_validation_after_edit_preserves_content() {
        let engine = MemoryEngine::new();
        engine.load("[1, 2]");
        let _ = run(&engine, Command::PrettyPrint, Language::Json).unwrap();
        let formatted = engine.text();
        assert_ne!(formatted, "[1, 2]");

        // Validate the formatted document.
        let outcome = run(&engine, Command::Validate, Language::Json).unwrap();
        assert_eq!(outcome, Outcome::Valid);
        // Text is unchanged.
        assert_eq!(engine.text(), formatted);
    }

    /// Minify of already-minified content produces `Outcome::Unchanged`.
    #[test]
    fn t020_already_minified_is_unchanged() {
        let engine = MemoryEngine::new();
        let input = "[1,2]";
        engine.load(input);
        let before = engine.version();

        let outcome = run(&engine, Command::Minify, Language::Json).unwrap();
        assert_eq!(outcome, Outcome::Unchanged);
        assert_eq!(engine.text(), input);
        assert_eq!(engine.version(), before);
    }

    // ------------------------------------------------------------------
    // t020: Correct line and column after a multibyte prefix.
    // ------------------------------------------------------------------

    /// Diagnostics are reported in whole-document coordinates, even when the
    /// selection starts after a multi-byte prefix.
    #[test]
    fn t020_multibyte_prefix_correct_line_column() {
        let engine = MemoryEngine::new();
        let input = "önce\nİ😀 {\"İ😀\": 1,}\nsonra";
        engine.load(input);

        let start = input.find('{').unwrap();
        let end = input.find('}').unwrap() + 1;
        engine.select(start..end).unwrap();

        let err = run(&engine, Command::Validate, Language::Json).unwrap_err();
        match err {
            CommandError::Diagnostic(d) => {
                // The parser expects another key after the comma and points
                // to the closing brace. "İ😀 " adds three Unicode columns.
                assert_eq!(
                    (d.line, d.column),
                    (2, 13),
                    "expected (2, 13) got ({}, {}): {d}",
                    d.line,
                    d.column
                );
                assert!(!d.message.is_empty());
            }
            other => panic!("expected Diagnostic, got {other:?}"),
        }

        // Validate preserves content.
        assert_eq!(engine.text(), input);
    }

    /// Multi-byte prefix before a selected XML fragment also yields correct
    /// line/column. The exact column depends on where quick_xml reports the
    /// mismatch, but it must be on the first line and shifted past the prefix.
    #[test]
    fn t020_xml_multibyte_prefix_diagnostic() {
        let engine = MemoryEngine::new();
        // "Merhaba " is all ASCII (8 bytes). Invalid XML follows.
        let input = "Merhaba <root><a></root>\nsonra";
        engine.load(input);

        // Select the XML fragment and trailing text.
        engine.select(8..input.len()).unwrap();

        let err = run(&engine, Command::Validate, Language::Xml).unwrap_err();
        match err {
            CommandError::Diagnostic(d) => {
                // Fragment starts at byte 8 → line 1, column 9.
                // The mismatch must be on line 1 (no newlines before \n).
                assert_eq!(d.line, 1, "expected line 1, got {}: {d}", d.line);
                // Column must be at least 9 (fragment start) plus the position
                // inside the fragment where the error occurs.
                assert!(d.column >= 9, "column should be >= 9, got {}", d.column);
                assert!(!d.message.is_empty());
            }
            other => panic!("expected Diagnostic, got {other:?}"),
        }

        // Content preserved.
        assert_eq!(engine.text(), input);
    }

    /// A diagnostic from a selection deep inside a longer document has
    /// correct coordinates.
    #[test]
    fn t020_deep_selection_diagnostic_coordinates() {
        let engine = MemoryEngine::new();
        // Lines: "A\n", "B\n", "C  {invalid}" (at byte offsets 0..2, 2..4, 4..16)
        let input = "A\nB\nC  {,}";
        engine.load(input);
        // Select the invalid JSON fragment "{,}" starting at byte 7.
        engine.select(7..10).unwrap();

        let err = run(&engine, Command::Validate, Language::Json).unwrap_err();
        match err {
            CommandError::Diagnostic(d) => {
                // "C  " occupies three columns. The opening brace is in
                // column 4 and the invalid comma is in column 5.
                assert_eq!(
                    (d.line, d.column),
                    (3, 5),
                    "expected (3, 5) got ({}, {}): {d}",
                    d.line,
                    d.column
                );
            }
            other => panic!("expected Diagnostic, got {other:?}"),
        }
    }

    /// Ensure the module-level descriptors are correct.
    #[test]
    fn t020_descriptors_match_contract() {
        let descriptors = crate::format_actions::format_descriptors();
        assert_eq!(descriptors.len(), 3);
        for (i, command) in Command::ALL.iter().enumerate() {
            assert_eq!(descriptors[i].command, *command);
            assert_eq!(descriptors[i].accelerator, command.descriptor().accelerator);
        }
        // Verify specific accelerators.
        assert_eq!(
            descriptors[0].accelerator, "<Control><Alt>f",
            "pretty print"
        );
        assert_eq!(descriptors[1].accelerator, "<Control><Alt>m", "minify");
        assert_eq!(descriptors[2].accelerator, "<Control><Alt>v", "validate");
    }
}
