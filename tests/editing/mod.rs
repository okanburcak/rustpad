//! T035: Regression-test editing commands through the adapter harness.
//!
//! Exercises language-aware commands (format, minify, validate), folding,
//! markers, lines (duplicate, move up/down), themes, and bookmarks with
//! two simultaneously open documents. All tests run on the live GTK adapter
//! via `gtk_thread::run`.
//!
//! Acceptance checks:
//! - Edits (format, minify, line actions, indent/outdent, toggle comment)
//!   update only the active tab's content.
//! - View-only actions (validate, bracket matching, whitespace, zoom, wrap,
//!   theme switching, navigation) never modify text or undo history.
//! - Each compound edit (format, minify, line actions, indent, comment, fold)
//!   undoes in exactly one undo step.
//! - Bookmark toggle, navigation and clear are view-only and never create
//!   undo steps.

use std::path::PathBuf;
use std::time::Duration;

use rustpad_contracts::{Command, CommandError, Edit, Language};
use rustpad_editor::{
    bookmarks::LiveBookmarks,
    display, folding, gtk_thread, indent,
    lines::{self, LineAction},
    markers, run_command, EditorEngine, Outcome, SourceEngine,
};
use sourceview5::prelude::*;

// ---------------------------------------------------------------------------
// Fixture helpers
// ---------------------------------------------------------------------------

/// Workspace root (same logic as the harness).
fn workspace_root() -> PathBuf {
    let mut dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    loop {
        let manifest = dir.join("Cargo.toml");
        if std::fs::read_to_string(&manifest).is_ok_and(|text| text.contains("[workspace]")) {
            return dir;
        }
        assert!(dir.pop(), "workspace root not found");
    }
}

/// Text of a fixture file under `fixtures/core/`.
fn fixture_text(name: &str) -> String {
    let path = workspace_root().join("fixtures").join("core").join(name);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("cannot read fixture {}: {e}", path.display()))
}

/// Pump the GTK main context a few iterations to allow async highlighting.
fn pump_a_few() {
    let context = gtk::glib::MainContext::default();
    for _ in 0..64 {
        if !context.iteration(false) {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Install a test style scheme for theme checks, returning the engine.
fn themed_engine() -> SourceEngine {
    let manager = sourceview5::StyleSchemeManager::new();
    let path = workspace_root().join("tests/highlighting");
    manager.append_search_path(path.to_str().unwrap());
    let scheme = manager.scheme("rustpad-tokens").expect("token test scheme");
    let engine = SourceEngine::new();
    engine.buffer().set_style_scheme(Some(&scheme));
    engine
}

// ---------------------------------------------------------------------------
// Two-document helpers
// ---------------------------------------------------------------------------

/// A pair of simultaneously open documents, each with its own SourceEngine.
struct TwoDocs {
    active: SourceEngine,
    inactive: SourceEngine,
}

impl TwoDocs {
    fn new(active_text: &str, inactive_text: &str) -> Self {
        let active = SourceEngine::new();
        active.set_language(Some(Language::Json));
        active.load(active_text);
        let inactive = SourceEngine::new();
        inactive.set_language(Some(Language::Json));
        inactive.load(inactive_text);
        Self { active, inactive }
    }

    fn new_with_languages(
        active_text: &str,
        active_lang: Option<Language>,
        inactive_text: &str,
        inactive_lang: Option<Language>,
    ) -> Self {
        let active = SourceEngine::new();
        if let Some(lang) = active_lang {
            active.set_language(Some(lang));
        }
        active.load(active_text);
        let inactive = SourceEngine::new();
        if let Some(lang) = inactive_lang {
            inactive.set_language(Some(lang));
        }
        inactive.load(inactive_text);
        Self { active, inactive }
    }
}

// ---------------------------------------------------------------------------
// Test: t035_edits_stay_in_active_tab
// ---------------------------------------------------------------------------

#[test]
fn t035_edits_stay_in_active_tab() {
    gtk_thread::run(|| {
        let docs = TwoDocs::new_with_languages(
            "{\"a\": [1, true]}",
            Some(Language::Json),
            "{\"b\": [2, false]}",
            Some(Language::Json),
        );

        let formatter = rustpad_tools::formatter_for(Language::Json).unwrap();
        let before_inactive = docs.inactive.text();

        // Pretty-Print the active document.
        let outcome = run_command(&docs.active, Command::PrettyPrint, formatter).unwrap();
        assert!(
            matches!(outcome, Outcome::Edited(_)),
            "active doc was edited"
        );

        let active_after = docs.active.text();
        assert!(active_after.contains('\n'), "active doc was pretty-printed");
        assert_eq!(
            docs.inactive.text(),
            before_inactive,
            "inactive tab content unchanged by edit on active tab"
        );

        // Minify the active document back.
        let formatter = rustpad_tools::formatter_for(Language::Json).unwrap();
        let outcome = run_command(&docs.active, Command::Minify, formatter).unwrap();
        assert!(matches!(outcome, Outcome::Edited(_)));
        assert!(!docs.active.text().contains('\n'));

        assert_eq!(
            docs.inactive.text(),
            before_inactive,
            "inactive still unchanged after second edit"
        );
    });
}

// ---------------------------------------------------------------------------
// Test: t035_line_actions_stay_in_active_tab
// ---------------------------------------------------------------------------

#[test]
fn t035_line_actions_stay_in_active_tab() {
    gtk_thread::run(|| {
        let docs = TwoDocs::new("line1\nline2\nline3\n", "other1\nother2\nother3\n");

        let inactive_before = docs.inactive.text();

        // Duplicate the first line in the active document.
        lines::run(&docs.active, LineAction::Duplicate)
            .unwrap()
            .unwrap();
        assert_eq!(docs.active.text(), "line1\nline1\nline2\nline3\n");

        // Inactive is untouched.
        assert_eq!(docs.inactive.text(), inactive_before);

        // Move the second line up.
        let iki = docs.inactive.text().find("other2").unwrap();
        docs.inactive.select(iki..iki + 6).unwrap();
        lines::run(&docs.inactive, LineAction::MoveUp)
            .unwrap()
            .unwrap();
        assert_eq!(docs.inactive.text(), "other2\nother1\nother3\n");

        // Active is still as before.
        assert_eq!(docs.active.text(), "line1\nline1\nline2\nline3\n");
    });
}

// ---------------------------------------------------------------------------
// Test: t035_view_only_actions_leave_content_untouched
// ---------------------------------------------------------------------------

#[test]
fn t035_view_only_actions_leave_content_untouched() {
    gtk_thread::run(|| {
        let text = "{\"key\": \"value\", \"num\": 42}";
        let docs =
            TwoDocs::new_with_languages(text, Some(Language::Json), "different content here", None);

        // Validate — view-only, should not modify any document.
        let formatter = rustpad_tools::formatter_for(Language::Json).unwrap();
        let outcome = run_command(&docs.active, Command::Validate, formatter).unwrap();
        assert_eq!(outcome, Outcome::Valid);

        assert_eq!(docs.active.text(), text, "validate does not change text");
        assert!(
            !docs.active.buffer().can_undo(),
            "validate must not create undo steps"
        );
        assert_eq!(docs.inactive.text(), "different content here");
        assert!(!docs.inactive.buffer().can_undo());

        // Bracket matching toggle — view-only.
        let was_modified = docs.active.buffer().is_modified();
        let new_state = markers::toggle_bracket_matching(docs.active.buffer());
        assert!(new_state);
        assert_eq!(docs.active.text(), text, "bracket matching is view-only");
        assert_eq!(
            docs.active.buffer().is_modified(),
            was_modified,
            "dirty flag preserved after bracket matching toggle"
        );

        // Whitespace toggle — view-only.
        let was_modified = docs.active.buffer().is_modified();
        markers::toggle_whitespace_visible(docs.active.view());
        assert_eq!(docs.active.text(), text, "whitespace toggle is view-only");
        assert_eq!(
            docs.active.buffer().is_modified(),
            was_modified,
            "dirty flag preserved after whitespace toggle"
        );

        // Zoom — view-only.
        let was_modified = docs.active.buffer().is_modified();
        display::zoom_in(docs.active.view());
        assert_eq!(display::zoom_level(docs.active.view()), 110);
        assert_eq!(
            docs.active.buffer().is_modified(),
            was_modified,
            "zoom does not dirty buffer"
        );
        assert_eq!(docs.active.text(), text, "zoom is view-only");

        // Wrap toggle — view-only.
        let was_modified = docs.active.buffer().is_modified();
        let before_wrap = display::wrap_enabled(docs.active.view());
        display::toggle_wrap(docs.active.view());
        assert_ne!(display::wrap_enabled(docs.active.view()), before_wrap);
        assert_eq!(
            docs.active.buffer().is_modified(),
            was_modified,
            "wrap toggle does not dirty buffer"
        );
        assert_eq!(docs.active.text(), text, "wrap toggle is view-only");
    });
}

// ---------------------------------------------------------------------------
// Test: t035_theme_switch_is_view_only
// ---------------------------------------------------------------------------

#[test]
fn t035_theme_switch_is_view_only() {
    gtk_thread::run(|| {
        let json_text = fixture_text("valid_json_01.json");
        let active = themed_engine();
        active.set_language(Some(Language::Json));
        active.load(&json_text);
        let inactive = SourceEngine::new();
        inactive.set_language(Some(Language::Xml));
        inactive.load("<root><child/></root>");
        let docs = TwoDocs { active, inactive };

        let text_a_before = docs.active.text();
        let text_b_before = docs.inactive.text();
        assert!(
            docs.active.buffer().style_scheme().is_some(),
            "token test scheme installed before theme switch"
        );

        // Switch the style scheme on the active engine.
        let manager = sourceview5::StyleSchemeManager::new();
        if let Some(scheme) = manager.scheme("oblivion") {
            docs.active.buffer().set_style_scheme(Some(&scheme));
        } else {
            // If "oblivion" is not installed, try "classic" or just re-set the current.
            if let Some(scheme) = manager.scheme("classic") {
                docs.active.buffer().set_style_scheme(Some(&scheme));
            }
        }

        // Theme switch must not change text.
        assert_eq!(
            docs.active.text(),
            text_a_before,
            "theme switch on active tab does not change text"
        );
        assert_eq!(
            docs.inactive.text(),
            text_b_before,
            "inactive tab text unchanged after theme switch"
        );

        // No undo steps created.
        assert!(!docs.active.buffer().can_undo());
        assert!(!docs.inactive.buffer().can_undo());
    });
}

// ---------------------------------------------------------------------------
// Test: t035_bookmarks_are_view_only
// ---------------------------------------------------------------------------

#[test]
fn t035_bookmarks_are_view_only() {
    gtk_thread::run(|| {
        let text = "line one\nline two\nline three\nline four\n";
        let docs = TwoDocs::new(text, "other tab\ncontent here\n");

        // Attach LiveBookmarks to the active document.
        let marks = LiveBookmarks::attach(docs.active.buffer());

        // Toggle a bookmark on line 1 (0-based).
        assert!(marks.toggle(1));
        assert!(marks.controller().bookmarks().has(1));
        assert_eq!(marks.controller().bookmarks().all(), vec![1]);

        // Text and undo history must be untouched.
        assert_eq!(
            docs.active.text(),
            text,
            "bookmark toggle does not change text"
        );
        assert!(
            !docs.active.buffer().can_undo(),
            "bookmark toggle must not create undo steps"
        );

        // Toggle another bookmark on line 3.
        assert!(marks.toggle(3));
        assert_eq!(marks.controller().bookmarks().all(), vec![1, 3]);
        assert!(!docs.active.buffer().can_undo());

        // Navigate to next bookmark (line 1 → line 3). Navigation starts
        // from the caret's line, so put the caret on line 1 first.
        let line1 = docs.active.buffer().iter_at_line(1).unwrap();
        docs.active.buffer().place_cursor(&line1);
        assert_eq!(marks.goto_next(), Some(3));
        assert!(!docs.active.buffer().can_undo());
        assert_eq!(docs.active.text(), text);

        // Navigate to previous bookmark (line 3 → line 1).
        assert_eq!(marks.goto_previous(), Some(1));
        assert!(!docs.active.buffer().can_undo());

        // Clear bookmarks.
        marks.clear();
        assert!(marks.controller().bookmarks().is_empty());
        assert!(!docs.active.buffer().can_undo());
        assert_eq!(docs.active.text(), text);

        // Inactive document is unchanged.
        assert_eq!(docs.inactive.text(), "other tab\ncontent here\n");
    });
}

// ---------------------------------------------------------------------------
// Test: t035_indent_undoes_in_one_step
// ---------------------------------------------------------------------------

#[test]
fn t035_indent_undoes_in_one_step() {
    gtk_thread::run(|| {
        let text = "hello\nworld\nfoo";
        let docs = TwoDocs::new(text, "inactive text");

        // Indent the first line in the active document.
        docs.active
            .buffer()
            .place_cursor(&docs.active.buffer().iter_at_offset(0));
        indent::indent(docs.active.buffer(), 4, false).unwrap();

        let indented = docs.active.text();
        assert!(indented.starts_with('\t'), "first line indented");
        assert_eq!(
            docs.inactive.text(),
            "inactive text",
            "inactive unchanged after indent"
        );

        // One undo restores the original.
        assert!(docs.active.buffer().can_undo());
        docs.active.undo();
        assert_eq!(docs.active.text(), text, "one undo restores original");
        assert!(
            !docs.active.buffer().can_undo(),
            "no more undo steps after single indent"
        );
    });
}

// ---------------------------------------------------------------------------
// Test: t035_toggle_comment_undoes_in_one_step
// ---------------------------------------------------------------------------

#[test]
fn t035_toggle_comment_undoes_in_one_step() {
    gtk_thread::run(|| {
        let text = "fn main() {\n    let x = 1;\n}";
        let docs = TwoDocs::new_with_languages(
            text,
            Some(Language::Rust),
            "{\"keep\": \"me\"}",
            Some(Language::Json),
        );

        // Select the content and toggle comment.
        docs.active.buffer().set_language(Some(
            &sourceview5::LanguageManager::default()
                .language("rust")
                .unwrap(),
        ));
        pump_a_few();

        let start = docs.active.buffer().iter_at_offset(0);
        let end = docs.active.buffer().end_iter();
        docs.active.buffer().select_range(&start, &end);

        indent::toggle_comment(docs.active.buffer(), Some("rust")).unwrap();
        let commented = docs.active.text();
        assert!(commented.contains("/*"), "block comment applied");

        // Inactive is unchanged.
        assert_eq!(docs.inactive.text(), "{\"keep\": \"me\"}");

        // One undo restores the original.
        assert!(docs.active.buffer().can_undo());
        docs.active.undo();
        assert_eq!(docs.active.text(), text, "one undo restores original");
        assert!(
            !docs.active.buffer().can_undo(),
            "no more undo steps after single comment toggle"
        );
    });
}

// ---------------------------------------------------------------------------
// Test: t035_fold_undoes_in_one_step
// ---------------------------------------------------------------------------

#[test]
fn t035_fold_undoes_in_one_step() {
    gtk_thread::run(|| {
        let text = "fn a() {\n  if x {\n    do();\n  }\n}\nfooter\n";
        let docs = TwoDocs::new_with_languages(
            text,
            Some(Language::Rust),
            "{\"other\": \"unaffected\"}",
            Some(Language::Json),
        );

        docs.active.buffer().set_language(Some(
            &sourceview5::LanguageManager::default()
                .language("rust")
                .unwrap(),
        ));
        pump_a_few();

        let mut mgr = folding::FoldManager::new(docs.active.buffer());
        mgr.sync();

        // Fold the outer region (starting at line 1).
        let folded = mgr.fold_at_line(1);
        assert!(folded, "outer region should be foldable");
        assert!(mgr.regions().iter().any(|r| r.folded));

        // Fold state is metadata; text itself is unchanged.
        assert_eq!(docs.active.text(), text, "fold is view-only / metadata");
        assert!(
            !docs.active.buffer().can_undo(),
            "fold must not create undo steps"
        );

        // Inactive is untouched.
        assert_eq!(docs.inactive.text(), "{\"other\": \"unaffected\"}");

        // Do an actual edit after fold — edit should still be one undo step.
        let edit = Edit {
            range: 0..0,
            replacement: "preamble\n".into(),
        };
        let version = docs.active.version();
        docs.active.replace(version, &edit).unwrap();
        assert_eq!(
            docs.active.text(),
            "preamble\nfn a() {\n  if x {\n    do();\n  }\n}\nfooter\n"
        );

        // One undo restores original.
        assert!(docs.active.buffer().can_undo());
        docs.active.undo();
        assert_eq!(docs.active.text(), text, "one undo restores original");
        assert!(
            !docs.active.buffer().can_undo(),
            "no more undo steps after single edit"
        );
    });
}

// ---------------------------------------------------------------------------
// Test: t035_line_action_undoes_in_one_step
// ---------------------------------------------------------------------------

#[test]
fn t035_line_action_undoes_in_one_step() {
    gtk_thread::run(|| {
        let original = "önce\nİki 😀\nüç";
        let docs = TwoDocs::new_with_languages(
            original,
            Some(Language::Rust),
            "{\"untouched\": true}",
            Some(Language::Json),
        );

        // --- Move down: second line selected ---
        let iki = original.find('İ').unwrap();
        let end = iki + "İki 😀".len();
        docs.active.select(iki..end).unwrap();
        let version = docs.active.version();
        let moved = lines::run(&docs.active, LineAction::MoveDown)
            .unwrap()
            .unwrap();
        assert!(moved.revision > version.revision);
        let expected = "önce\nüç\nİki 😀";
        assert_eq!(docs.active.text(), expected);

        // Inactive untouched.
        assert_eq!(docs.inactive.text(), "{\"untouched\": true}");

        // One undo restores original.
        assert!(docs.active.undo());
        assert_eq!(docs.active.text(), original);
        assert!(!docs.active.undo(), "exactly one undo step for move down");

        // --- Duplicate: no selection → first line ---
        docs.active.load(original);
        let before = docs.active.text();
        let edit = lines::duplicate(&docs.active).unwrap();
        let version = docs.active.version();
        docs.active.replace(version, &edit).unwrap();
        assert_ne!(docs.active.text(), before);

        // One undo restores original.
        assert!(docs.active.undo());
        assert_eq!(docs.active.text(), before);
        assert!(!docs.active.undo());

        // Inactive still untouched.
        assert_eq!(docs.inactive.text(), "{\"untouched\": true}");
    });
}

// ---------------------------------------------------------------------------
// Test: t035_bookmarks_do_not_affect_undo_or_dirty
// ---------------------------------------------------------------------------

#[test]
fn t035_bookmarks_do_not_affect_undo_or_dirty() {
    gtk_thread::run(|| {
        let text = "bookmark test line 1\nbookmark test line 2\nbookmark test line 3\n";
        let docs = TwoDocs::new(text, "inactive bookmark tab");

        let marks = LiveBookmarks::attach(docs.active.buffer());

        // Simulate a dirty active document.
        docs.active.buffer().set_modified(true);
        assert!(docs.active.buffer().is_modified());

        // Bookmark operations must not change dirty state or create undo steps.
        marks.toggle(0);
        marks.toggle(2);
        assert!(docs.active.buffer().is_modified(), "dirty flag preserved");
        assert!(!docs.active.buffer().can_undo(), "no undo steps");
        assert_eq!(docs.active.text(), text);

        marks.goto_next();
        assert!(
            docs.active.buffer().is_modified(),
            "dirty flag preserved after goto"
        );
        assert!(!docs.active.buffer().can_undo(), "no undo steps after goto");

        marks.clear();
        assert!(
            docs.active.buffer().is_modified(),
            "dirty flag preserved after clear"
        );
        assert!(
            !docs.active.buffer().can_undo(),
            "no undo steps after clear"
        );

        // Inactive unchanged.
        assert_eq!(docs.inactive.text(), "inactive bookmark tab");
    });
}

// ---------------------------------------------------------------------------
// Test: t035_format_edits_are_one_undo_step
// ---------------------------------------------------------------------------

#[test]
fn t035_format_edits_are_one_undo_step() {
    gtk_thread::run(|| {
        let input = "{\"b\":null,\"c\":[1,2]}";
        let docs = TwoDocs::new_with_languages(
            input,
            Some(Language::Json),
            "<root><a attr=\"val\"/></root>",
            Some(Language::Xml),
        );

        // --- Pretty print JSON on active ---
        let json_fmt = rustpad_tools::formatter_for(Language::Json).unwrap();
        let outcome = run_command(&docs.active, Command::PrettyPrint, json_fmt).unwrap();
        assert!(matches!(outcome, Outcome::Edited(_)));
        let formatted = docs.active.text();
        assert_ne!(formatted, input);
        assert!(formatted.contains('\n'));

        // Inactive unchanged.
        assert_eq!(docs.inactive.text(), "<root><a attr=\"val\"/></root>");

        // One undo restores.
        assert!(docs.active.undo());
        assert_eq!(docs.active.text(), input);
        assert!(
            !docs.active.undo(),
            "exactly one undo step for pretty-print"
        );

        // --- Minify on active ---
        docs.active.load(input);
        let json_fmt = rustpad_tools::formatter_for(Language::Json).unwrap();
        let outcome = run_command(&docs.active, Command::Minify, json_fmt).unwrap();
        // Already minified → Unchanged.
        assert_eq!(outcome, Outcome::Unchanged);

        // Pretty print first, then minify.
        let json_fmt = rustpad_tools::formatter_for(Language::Json).unwrap();
        let _ = run_command(&docs.active, Command::PrettyPrint, json_fmt).unwrap();
        let formatted = docs.active.text();
        assert!(formatted.contains('\n'));

        let json_fmt = rustpad_tools::formatter_for(Language::Json).unwrap();
        let outcome = run_command(&docs.active, Command::Minify, json_fmt).unwrap();
        assert!(matches!(outcome, Outcome::Edited(_)));
        assert!(!docs.active.text().contains('\n'));

        // One undo restores the pretty-printed version, so minify is exactly
        // one undo step.
        assert!(docs.active.undo());
        assert_eq!(docs.active.text(), formatted);
        // The pretty-print that preceded it is likewise exactly one step: the
        // next undo restores the original input and the history is then empty.
        // (`load` is irreversible, so it leaves no undo step of its own.)
        assert!(docs.active.undo(), "pretty-print step precedes minify");
        assert_eq!(
            docs.active.text(),
            input,
            "exactly one undo step for minify"
        );
        assert!(
            !docs.active.undo(),
            "exactly one undo step for minify and pretty-print"
        );

        // Inactive still unchanged.
        assert_eq!(docs.inactive.text(), "<root><a attr=\"val\"/></root>");
    });
}

// ---------------------------------------------------------------------------
// Test: t035_markers_toggle_on_both_docs_are_independent
// ---------------------------------------------------------------------------

#[test]
fn t035_markers_toggle_on_both_docs_are_independent() {
    gtk_thread::run(|| {
        let docs = TwoDocs::new_with_languages(
            "json content",
            Some(Language::Json),
            "xml content",
            Some(Language::Xml),
        );

        // Both start with markers off.
        assert!(!markers::bracket_matching_enabled(docs.active.buffer()));
        assert!(!markers::whitespace_visible(docs.active.view()));
        assert!(!markers::bracket_matching_enabled(docs.inactive.buffer()));
        assert!(!markers::whitespace_visible(docs.inactive.view()));

        // Toggle bracket matching on active only.
        markers::toggle_bracket_matching(docs.active.buffer());
        assert!(markers::bracket_matching_enabled(docs.active.buffer()));
        assert!(!markers::bracket_matching_enabled(docs.inactive.buffer()));

        // Toggle whitespace on inactive only.
        markers::toggle_whitespace_visible(docs.inactive.view());
        assert!(!markers::whitespace_visible(docs.active.view()));
        assert!(markers::whitespace_visible(docs.inactive.view()));

        // Both documents' content untouched.
        assert_eq!(docs.active.text(), "json content");
        assert_eq!(docs.inactive.text(), "xml content");

        // No undo steps created by any marker toggle.
        assert!(!docs.active.buffer().can_undo());
        assert!(!docs.inactive.buffer().can_undo());
    });
}

// ---------------------------------------------------------------------------
// Test: t035_fold_on_one_doc_does_not_affect_other
// ---------------------------------------------------------------------------

#[test]
fn t035_fold_on_one_doc_does_not_affect_other() {
    gtk_thread::run(|| {
        let text_a = "fn a() {\n  body\n}\nfn b() {\n  other\n}\n";
        let text_b = "fn x() {\n  y\n}\n";
        let docs =
            TwoDocs::new_with_languages(text_a, Some(Language::Rust), text_b, Some(Language::Rust));

        docs.active.buffer().set_language(Some(
            &sourceview5::LanguageManager::default()
                .language("rust")
                .unwrap(),
        ));
        docs.inactive.buffer().set_language(Some(
            &sourceview5::LanguageManager::default()
                .language("rust")
                .unwrap(),
        ));
        pump_a_few();

        let mut mgr_a = folding::FoldManager::new(docs.active.buffer());
        mgr_a.sync();
        let mut mgr_b = folding::FoldManager::new(docs.inactive.buffer());
        mgr_b.sync();

        // Fold on doc A.
        assert!(mgr_a.fold_at_line(1));
        assert!(mgr_a.regions().iter().any(|r| r.folded));
        assert!(!mgr_b.regions().iter().any(|r| r.folded));

        // Fold on doc B.
        assert!(mgr_b.fold_at_line(1));
        assert!(mgr_b.regions().iter().any(|r| r.folded));

        // Unfold all on doc A.
        mgr_a.unfold_all();
        assert!(!mgr_a.regions().iter().any(|r| r.folded));
        assert!(
            mgr_b.regions().iter().any(|r| r.folded),
            "B fold unaffected by A"
        );

        // Both texts unchanged.
        assert_eq!(docs.active.text(), text_a);
        assert_eq!(docs.inactive.text(), text_b);

        // No undo steps from fold operations.
        assert!(!docs.active.buffer().can_undo());
        assert!(!docs.inactive.buffer().can_undo());
    });
}

// ---------------------------------------------------------------------------
// Test: t035_bookmarks_independent_per_document
// ---------------------------------------------------------------------------

#[test]
fn t035_bookmarks_independent_per_document() {
    gtk_thread::run(|| {
        let docs = TwoDocs::new(
            "alpha line 1\nalpha line 2\nalpha line 3\n",
            "beta line 1\nbeta line 2\n",
        );

        let marks_a = LiveBookmarks::attach(docs.active.buffer());
        let marks_b = LiveBookmarks::attach(docs.inactive.buffer());

        // Toggle bookmarks on the active document.
        marks_a.toggle(0);
        marks_a.toggle(2);
        assert_eq!(marks_a.controller().bookmarks().all(), vec![0, 2]);
        assert!(marks_b.controller().bookmarks().is_empty());

        // Toggle bookmarks on the inactive document.
        marks_b.toggle(1);
        assert_eq!(marks_a.controller().bookmarks().all(), vec![0, 2]);
        assert_eq!(marks_b.controller().bookmarks().all(), vec![1]);

        // Clear active.
        marks_a.clear();
        assert!(marks_a.controller().bookmarks().is_empty());
        assert_eq!(marks_b.controller().bookmarks().all(), vec![1]);

        // Texts unchanged.
        assert_eq!(
            docs.active.text(),
            "alpha line 1\nalpha line 2\nalpha line 3\n"
        );
        assert_eq!(docs.inactive.text(), "beta line 1\nbeta line 2\n");

        // No undo steps.
        assert!(!docs.active.buffer().can_undo());
        assert!(!docs.inactive.buffer().can_undo());
    });
}

// ---------------------------------------------------------------------------
// Test: t035_zoom_and_wrap_independent_per_document
// ---------------------------------------------------------------------------

#[test]
fn t035_zoom_and_wrap_independent_per_document() {
    gtk_thread::run(|| {
        let docs = TwoDocs::new("zoom test doc a", "zoom test doc b");

        // Both start at default zoom and same wrap state.
        assert_eq!(display::zoom_level(docs.active.view()), 100);
        assert_eq!(display::zoom_level(docs.inactive.view()), 100);
        let default_wrap = display::wrap_enabled(docs.active.view());
        assert_eq!(display::wrap_enabled(docs.inactive.view()), default_wrap);

        // Zoom in on active.
        display::zoom_in(docs.active.view());
        assert_eq!(display::zoom_level(docs.active.view()), 110);
        assert_eq!(display::zoom_level(docs.inactive.view()), 100);

        // Zoom out on inactive.
        display::zoom_out(docs.inactive.view());
        assert_eq!(display::zoom_level(docs.active.view()), 110);
        assert_eq!(display::zoom_level(docs.inactive.view()), 90);

        // Toggle wrap on active.
        display::toggle_wrap(docs.active.view());
        assert_ne!(display::wrap_enabled(docs.active.view()), default_wrap);
        assert_eq!(display::wrap_enabled(docs.inactive.view()), default_wrap);

        // Both texts unchanged.
        assert_eq!(docs.active.text(), "zoom test doc a");
        assert_eq!(docs.inactive.text(), "zoom test doc b");

        // No undo steps.
        assert!(!docs.active.buffer().can_undo());
        assert!(!docs.inactive.buffer().can_undo());
    });
}

// ---------------------------------------------------------------------------
// Test: t035_validation_across_two_docs_independent
// ---------------------------------------------------------------------------

#[test]
fn t035_validation_across_two_docs_independent() {
    gtk_thread::run(|| {
        let docs = TwoDocs::new_with_languages(
            "{\"valid\": true}",
            Some(Language::Json),
            "{\"invalid\": }",
            Some(Language::Json),
        );

        let json_fmt = rustpad_tools::formatter_for(Language::Json).unwrap();

        // Validate the active document (valid).
        let outcome = run_command(&docs.active, Command::Validate, json_fmt).unwrap();
        assert_eq!(outcome, Outcome::Valid);
        assert!(!docs.active.buffer().can_undo());

        // Validate the inactive document (invalid → diagnostic).
        let json_fmt = rustpad_tools::formatter_for(Language::Json).unwrap();
        let err = run_command(&docs.inactive, Command::Validate, json_fmt).unwrap_err();
        assert!(matches!(err, CommandError::Diagnostic(_)));
        assert!(!docs.inactive.buffer().can_undo());

        // Both texts unchanged.
        assert_eq!(docs.active.text(), "{\"valid\": true}");
        assert_eq!(docs.inactive.text(), "{\"invalid\": }");
    });
}

// ---------------------------------------------------------------------------
// Test: t035_line_move_undoes_in_one_step_on_live_gtk
// ---------------------------------------------------------------------------

#[test]
fn t035_line_move_undoes_in_one_step_on_live_gtk() {
    gtk_thread::run(|| {
        let original = "aaa\nbbb\nccc";
        let docs = TwoDocs::new(original, "inactive doc\nstill here\n");

        // --- Move up on active ---
        docs.active.select(4..7).unwrap(); // "bbb"
        let version = docs.active.version();
        let result = lines::run(&docs.active, LineAction::MoveUp)
            .unwrap()
            .unwrap();
        assert!(result.revision > version.revision);
        assert_eq!(docs.active.text(), "bbb\naaa\nccc");
        assert_eq!(docs.inactive.text(), "inactive doc\nstill here\n");

        // One undo restores.
        assert!(docs.active.undo());
        assert_eq!(docs.active.text(), original);
        assert!(!docs.active.undo(), "exactly one undo step for move up");

        // --- Move down on active ---
        docs.active.load(original);
        docs.active.select(4..7).unwrap(); // "bbb"
        let version = docs.active.version();
        let result = lines::run(&docs.active, LineAction::MoveDown)
            .unwrap()
            .unwrap();
        assert!(result.revision > version.revision);
        assert_eq!(docs.active.text(), "aaa\nccc\nbbb");

        // One undo restores.
        assert!(docs.active.undo());
        assert_eq!(docs.active.text(), original);
        assert!(!docs.active.undo(), "exactly one undo step for move down");
    });
}

// ---------------------------------------------------------------------------
// Test: t035_line_duplicate_undoes_in_one_step_on_live_gtk
// ---------------------------------------------------------------------------

#[test]
fn t035_line_duplicate_undoes_in_one_step_on_live_gtk() {
    gtk_thread::run(|| {
        let original = "hello\nworld";
        let docs = TwoDocs::new(original, "inactive");

        // Duplicate first line (no selection → cursor defaults to 0).
        let edit = lines::duplicate(&docs.active).unwrap();
        let version = docs.active.version();
        docs.active.replace(version, &edit).unwrap();
        assert_eq!(docs.active.text(), "hello\nhello\nworld");
        assert_eq!(docs.inactive.text(), "inactive");

        // One undo restores.
        assert!(docs.active.undo());
        assert_eq!(docs.active.text(), original);
        assert!(!docs.active.undo(), "exactly one undo step for duplicate");
    });
}

// ---------------------------------------------------------------------------
// Test: t035_selection_indent_outdent_undoes_in_one_step
// ---------------------------------------------------------------------------

#[test]
fn t035_selection_indent_outdent_undoes_in_one_step() {
    gtk_thread::run(|| {
        let text = "line a\nline b\nline c\n";
        let docs = TwoDocs::new(text, "inactive\ntext");

        // Select all and indent with spaces.
        let start = docs.active.buffer().start_iter();
        let end = docs.active.buffer().end_iter();
        docs.active.buffer().select_range(&start, &end);
        indent::indent(docs.active.buffer(), 4, true).unwrap();

        let indented = docs.active.text();
        assert!(indented.starts_with("    "), "lines were indented");
        assert_eq!(docs.inactive.text(), "inactive\ntext");

        // One undo restores original.
        assert!(docs.active.buffer().can_undo());
        docs.active.undo();
        assert_eq!(docs.active.text(), text, "one undo restores original");
        assert!(!docs.active.buffer().can_undo());

        // Now outdent.
        docs.active.buffer().select_range(
            &docs.active.buffer().start_iter(),
            &docs.active.buffer().end_iter(),
        );
        indent::indent(docs.active.buffer(), 4, true).unwrap();
        assert!(docs.active.text().starts_with("    "));
        docs.active.buffer().select_range(
            &docs.active.buffer().start_iter(),
            &docs.active.buffer().end_iter(),
        );
        indent::outdent(docs.active.buffer(), 4, true).unwrap();
        assert_eq!(docs.active.text(), text, "outdent restored");

        // One undo restores the indented version; one more restores original.
        assert!(docs.active.undo());
        assert!(docs.active.text().starts_with("    "));
        assert!(docs.active.undo());
        assert_eq!(docs.active.text(), text);
        assert!(!docs.active.undo());
    });
}
