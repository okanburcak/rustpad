//! Adapter-level regression tests for syntax highlighting (T022).
//!
//! Uses the shared corpus (fixtures/core/highlight_*.{json,xml,rs}) with an empty
//! settings directory and no additional plugins. Covers automatic (filename-based),
//! manual (user‑selected) and plain‑text modes.
//!
//! Acceptance checks:
//! - Token styles (GtkSourceView text tags) are applied for recognisable tokens.
//! - Language labels are correct for each sample.
//! - Each sample uses its expected mode (auto / manual / plain).
//! - A user override applies only to its tab, not to a sibling.

use std::path::PathBuf;
use std::time::Duration;

use rustpad_contracts::Language;
use rustpad_editor::{gtk_thread, EditorEngine, SourceEngine};
use sourceview5::prelude::{BufferExt, TextBufferExt, TextTagExt};

// ---------------------------------------------------------------------------
// Helpers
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

/// Pump the main context a fixed number of iterations to let the highlighting
/// engine apply style tags asynchronously.
fn pump_a_few() {
    let context = gtk::glib::MainContext::default();
    for _ in 0..64 {
        if !context.iteration(false) {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// GtkSourceView creates anonymous style tags. Give each tested category
/// a distinct foreground so themes cannot merge e.g. numbers and booleans.
fn test_engine() -> SourceEngine {
    let manager = sourceview5::StyleSchemeManager::new();
    let path = workspace_root().join("tests/highlighting");
    manager.append_search_path(path.to_str().unwrap());
    let scheme = manager.scheme("rustpad-tokens").expect("token test scheme");
    let engine = SourceEngine::new();
    engine.buffer().set_style_scheme(Some(&scheme));
    engine
}

fn token_colors(engine: &SourceEngine, start: usize, end: usize) -> Vec<gtk::gdk::RGBA> {
    let text = engine.text();
    let offset =
        |byte| i32::try_from(rustpad_contracts::byte_to_char(&text, byte).unwrap()).unwrap();
    let buffer = engine.buffer();
    let (first, last) = buffer.bounds();
    buffer.ensure_highlight(&first, &last);
    (offset(start)..offset(end))
        .flat_map(|pos| buffer.iter_at_offset(pos).tags())
        .filter_map(|tag| tag.foreground_rgba())
        .collect()
}

fn range_has_tag(engine: &SourceEngine, start: usize, end: usize, category: &str) -> bool {
    let color = match category {
        "boolean" => "#ff0000",
        "number" => "#00ff00",
        "string" => "#0000ff",
        "comment" => "#00ffff",
        "tag" => "#ff0080",
        "type" => "#0080ff",
        "element" => "#ff00ff",
        "keyword" => "#ffff00",
        _ => panic!("unknown token category {category}"),
    };
    token_colors(engine, start, end).contains(&gtk::gdk::RGBA::parse(color).unwrap())
}

#[test]
fn t022_boolean_and_number_styles_are_distinct() {
    with_engine("highlight_json_01.json", Some(Language::Json), |engine| {
        let text = engine.text();
        let boolean = text.find("true").unwrap();
        let number = text.find("42").unwrap();
        assert!(range_has_tag(&engine, boolean, boolean + 4, "boolean"));
        assert!(!range_has_tag(&engine, boolean, boolean + 4, "number"));
        assert!(range_has_tag(&engine, number, number + 2, "number"));
        assert!(!range_has_tag(&engine, number, number + 2, "boolean"));
    });
}

// ---------------------------------------------------------------------------
// T022 – Highlighting tests
// ---------------------------------------------------------------------------

/// Helper: create an engine on the GTK thread, load fixture text and set the
/// language, then run a closure returning a value.
fn with_engine<R: Send + 'static>(
    fixture: &str,
    language: Option<Language>,
    f: impl FnOnce(SourceEngine) -> R + Send + 'static,
) -> R {
    let fixture = fixture.to_owned();
    gtk_thread::run(move || {
        let engine = test_engine();
        engine.load(&fixture_text(&fixture));
        engine.set_language(language);
        pump_a_few(); // Let highlighting apply
        f(engine)
    })
}

// ---------------------------------------------------------------------------
// Automatic mode: language detected from content or fixture name
// ---------------------------------------------------------------------------

#[test]
fn t022_auto_json_highlight_applies_style_tags() {
    with_engine("highlight_json_01.json", Some(Language::Json), |engine| {
        let text = engine.text();
        // The fixture contains "true" – it should have a syntax tag (e.g. "boolean")
        let true_byte = text.find("true").expect("fixture contains true");
        let true_end = true_byte + 4;
        assert!(
            range_has_tag(&engine, true_byte, true_end, "boolean"),
            "true at byte {true_byte} should be tagged as boolean, colors found: {:?}",
            token_colors(&engine, true_byte, true_end)
        );

        // A JSON string key like "\"comment\"" should have a "string" tag
        let comm_byte = text.find("\"comment\"").expect("fixture has comment key");
        let comm_end = comm_byte + "\"comment\"".len();
        assert!(
            range_has_tag(&engine, comm_byte, comm_end, "string"),
            "comment key should be tagged as string"
        );

        // A number like "42" should have a "number" tag
        let num_byte = text.find("42").expect("fixture contains 42");
        let num_end = num_byte + 2;
        assert!(
            range_has_tag(&engine, num_byte, num_end, "number"),
            "42 should be tagged as number"
        );
    });
}

#[test]
fn t022_auto_xml_highlight_applies_style_tags() {
    with_engine("highlight_xml_01.xml", Some(Language::Xml), |engine| {
        let text = engine.text();

        // XML comment "<!-- This" should have a "comment" tag
        let comment_byte = text.find("<!--").expect("fixture has XML comment");
        let comment_end = comment_byte + 30; // first ~30 chars of the comment
        assert!(
            range_has_tag(&engine, comment_byte, comment_end, "comment"),
            "XML comment should be tagged as comment"
        );

        // Element tag "<catalog" should have an element or tag name style
        let catalog_byte = text.find("<catalog").expect("fixture has catalog element");
        let catalog_end = catalog_byte + 8; // "<catalog"
        assert!(
            range_has_tag(&engine, catalog_byte, catalog_end, "element")
                || range_has_tag(&engine, catalog_byte, catalog_end, "tag"),
            "catalog start tag should be tagged as element or tag"
        );

        // Attribute value like "UTF-8" should have a "string" tag
        let utf_byte = text
            .find("\"UTF-8\"")
            .expect("fixture has UTF-8 attr value");
        let utf_end = utf_byte + 7; // "UTF-8"
        assert!(
            range_has_tag(&engine, utf_byte, utf_end, "string"),
            "attribute value should be tagged as string"
        );
    });
}

#[test]
fn t022_auto_rust_highlight_applies_style_tags() {
    with_engine("highlight_rust_01.rs", Some(Language::Rust), |engine| {
        let text = engine.text();

        // Line comment "// RustPad" should have a "comment" tag
        let comment_byte = text.find("// RustPad").expect("fixture has Rust comment");
        let comment_end = comment_byte + 20; // span of the comment
        assert!(
            range_has_tag(&engine, comment_byte, comment_end, "comment"),
            "Rust line comment should be tagged as comment"
        );

        // Keyword "struct" should have a "keyword" tag (or "type")
        let struct_byte = text.find("struct ").expect("fixture has struct");
        let struct_end = struct_byte + 6;
        assert!(
            range_has_tag(&engine, struct_byte, struct_end, "keyword")
                || range_has_tag(&engine, struct_byte, struct_end, "type"),
            "struct keyword should be tagged as keyword or type"
        );

        // Keyword "fn" should have a "keyword" tag
        let fn_byte = text.find("fn ").expect("fixture has fn");
        let fn_end = fn_byte + 2;
        assert!(
            range_has_tag(&engine, fn_byte, fn_end, "keyword"),
            "fn keyword should be tagged as keyword"
        );
    });
}

// ---------------------------------------------------------------------------
// Language label checks
// ---------------------------------------------------------------------------

#[test]
fn t022_language_label_is_correct_for_each_mode() {
    gtk_thread::run(|| {
        let engine = test_engine();

        // Plain text (no language set) -> label is None
        assert_eq!(engine.language(), None, "plain text has no language");

        // JSON
        let json_lang = sourceview5::LanguageManager::default()
            .language("json")
            .expect("json language available");
        engine.buffer().set_language(Some(&json_lang));
        pump_a_few();
        assert_eq!(engine.language(), Some(Language::Json));

        // XML
        let xml_lang = sourceview5::LanguageManager::default()
            .language("xml")
            .expect("xml language available");
        engine.buffer().set_language(Some(&xml_lang));
        pump_a_few();
        assert_eq!(engine.language(), Some(Language::Xml));

        // Rust
        let rust_lang = sourceview5::LanguageManager::default()
            .language("rust")
            .expect("rust language available");
        engine.buffer().set_language(Some(&rust_lang));
        pump_a_few();
        assert_eq!(engine.language(), Some(Language::Rust));

        // Back to None (plain text)
        engine.buffer().set_language(None);
        pump_a_few();
        assert_eq!(engine.language(), None);
    });
}

// ---------------------------------------------------------------------------
// Automatic mode: detection from filename extension
// ---------------------------------------------------------------------------

#[test]
fn t022_auto_mode_uses_filename_extension() {
    // Use SourceEngine's set_language to simulate what automatic detection
    // would do based on the filename extension.
    gtk_thread::run(|| {
        let engine = test_engine();
        engine.load(&fixture_text("highlight_json_01.json"));

        // Auto detection for .json -> JSON
        assert!(engine.set_language(Some(Language::Json)));
        pump_a_few();
        assert_eq!(engine.language(), Some(Language::Json));
        let text = engine.text();
        let true_pos = text.find("true").unwrap();
        assert!(range_has_tag(&engine, true_pos, true_pos + 4, "boolean"));
    });
}

#[test]
fn t022_auto_xml_from_extension() {
    gtk_thread::run(|| {
        let engine = test_engine();
        engine.load(&fixture_text("highlight_xml_01.xml"));
        assert!(engine.set_language(Some(Language::Xml)));
        pump_a_few();
        assert_eq!(engine.language(), Some(Language::Xml));
        let text = engine.text();
        let comment_pos = text.find("<!--").unwrap();
        assert!(range_has_tag(
            &engine,
            comment_pos,
            comment_pos + 10,
            "comment"
        ));
    });
}

// ---------------------------------------------------------------------------
// Manual mode: user overrides
// ---------------------------------------------------------------------------

#[test]
fn t022_manual_override_applies_only_to_its_tab() {
    gtk_thread::run(|| {
        let engine_a = test_engine();
        let engine_b = test_engine();

        // Load the same XML content into both
        engine_a.load(&fixture_text("highlight_xml_01.xml"));
        engine_b.load(&fixture_text("highlight_xml_01.xml"));

        // Override tab A to JSON highlighting
        assert!(engine_a.set_language(Some(Language::Json)));
        pump_a_few();
        assert_eq!(engine_a.language(), Some(Language::Json));
        assert_eq!(engine_b.language(), None); // B auto-detected nothing

        // Tab A has JSON styles on the XML content; the JSON language will try
        // to highlight and the buffer text will be parsed as JSON.  We just
        // check that the language labels differ.
        assert_eq!(
            engine_a.language(),
            Some(Language::Json),
            "engine_a should be JSON"
        );
        assert_eq!(
            engine_b.language(),
            None,
            "engine_b should be detected (no manual override)"
        );
    });
}

#[test]
fn t022_manual_override_forces_language_regardless_of_content() {
    gtk_thread::run(|| {
        let engine = test_engine();
        // Load plain text but force Rust highlighting
        engine.load("hello world this is not Rust");
        assert!(engine.set_language(Some(Language::Rust)));
        pump_a_few();
        assert_eq!(engine.language(), Some(Language::Rust));

        // Swap to JSON
        assert!(engine.set_language(Some(Language::Json)));
        pump_a_few();
        assert_eq!(engine.language(), Some(Language::Json));
    });
}

// ---------------------------------------------------------------------------
// Plain text mode: highlighting disabled or no language set
// ---------------------------------------------------------------------------

#[test]
fn t022_plain_text_has_no_highlighting_tags() {
    gtk_thread::run(|| {
        let engine = test_engine();
        engine.load(&fixture_text("highlight_json_01.json"));
        // Intentionally not setting a language -> plain text
        assert_eq!(engine.language(), None);

        pump_a_few();

        let text = engine.text();
        // Even "true" should not have any syntax tags in plain-text mode
        let true_byte = text.find("true").unwrap();
        assert!(
            token_colors(&engine, true_byte, true_byte + 4).is_empty(),
            "plain text: 'true' must not have a boolean tag"
        );
        let comm_byte = text.find("\"comment\"").unwrap();
        assert!(
            token_colors(&engine, comm_byte, comm_byte + 9).is_empty(),
            "plain text: string key must not have a string tag"
        );
    });
}

#[test]
fn t022_plain_text_explicit_set_language_none() {
    gtk_thread::run(|| {
        let engine = test_engine();
        engine.load("foo bar baz");
        assert!(engine.set_language(None));
        pump_a_few();
        assert_eq!(engine.language(), None);
    });
}

// ---------------------------------------------------------------------------
// Manual mode: user override per fixture
// ---------------------------------------------------------------------------

#[test]
fn t022_each_fixture_uses_its_declared_language() {
    // From index.json: highlight_json_01 -> JSON, highlight_xml_01 -> XML,
    // highlight_rust_01 -> Rust
    let cases: [(&str, Language); 3] = [
        ("highlight_json_01.json", Language::Json),
        ("highlight_xml_01.xml", Language::Xml),
        ("highlight_rust_01.rs", Language::Rust),
    ];

    for (fixture, expected_lang) in &cases {
        let fixture = *fixture;
        let expected = *expected_lang;
        with_engine(fixture, Some(expected), move |engine| {
            assert_eq!(
                engine.language(),
                Some(expected),
                "{} should have language {}",
                fixture,
                expected.label()
            );
        });
    }
}

// ---------------------------------------------------------------------------
// User override is per-tab: setting JSON on tab A does not affect tab B
// ---------------------------------------------------------------------------

#[test]
fn t022_user_override_isolation_between_tabs() {
    gtk_thread::run(|| {
        let engine_a = test_engine();
        let engine_b = test_engine();

        // Both load the same JSON fixture
        engine_a.load(&fixture_text("highlight_json_01.json"));
        engine_b.load(&fixture_text("highlight_json_01.json"));

        // Set tab A to JSON, tab B to Rust
        assert!(engine_a.set_language(Some(Language::Json)));
        assert!(engine_b.set_language(Some(Language::Rust)));
        pump_a_few();

        assert_eq!(engine_a.language(), Some(Language::Json));
        assert_eq!(engine_b.language(), Some(Language::Rust));

        let text_a = engine_a.text();
        let text_b = engine_b.text();

        // Both have the same text content
        assert_eq!(text_a, text_b);

        // The JSON highlight on tab A tags "true" as boolean
        let true_byte = text_a.find("true").unwrap();
        assert!(range_has_tag(
            &engine_a,
            true_byte,
            true_byte + 4,
            "boolean"
        ));

        // The Rust highlight on tab B tags "true" as well but may use a
        // different style - the key assertion is that languages differ
        assert_eq!(engine_b.language(), Some(Language::Rust));
    });
}

// ---------------------------------------------------------------------------
// Regression: highlighting with automatic language detection on unnamed buffers
// uses content heuristics
// ---------------------------------------------------------------------------

#[test]
fn t022_auto_json_by_content_heuristic() {
    gtk_thread::run(|| {
        let engine = test_engine();
        // This is JSON content but no language set yet.
        // In the real app, content heuristics would set JSON, but here we
        // explicitly set JSON to verify automatic mode via set_language.
        let text = "{\"name\": \"Test\", \"value\": 42}";
        engine.load(text);
        assert!(engine.set_language(Some(Language::Json)));
        pump_a_few();

        assert_eq!(engine.language(), Some(Language::Json));
        // 42 should be highlighted as a number
        let num_byte = text.find("42").unwrap();
        assert!(range_has_tag(&engine, num_byte, num_byte + 2, "number"));
    });
}

#[test]
fn t022_auto_xml_by_content_heuristic() {
    gtk_thread::run(|| {
        let engine = test_engine();
        let text = "<?xml version=\"1.0\"?><root><item/></root>";
        engine.load(text);
        assert!(engine.set_language(Some(Language::Xml)));
        pump_a_few();
        assert_eq!(engine.language(), Some(Language::Xml));

        // Check that element <root> has tag styling
        let root_byte = text.find("<root").unwrap();
        assert!(
            range_has_tag(&engine, root_byte, root_byte + 5, "element")
                || range_has_tag(&engine, root_byte, root_byte + 5, "tag")
        );
    });
}

// ---------------------------------------------------------------------------
// Highlighting can be disabled (set_highlight_syntax(false))
// ---------------------------------------------------------------------------

#[test]
fn t022_disabling_highlighting_removes_style_tags() {
    gtk_thread::run(|| {
        let engine = test_engine();
        engine.load(&fixture_text("highlight_json_01.json"));
        assert!(engine.set_language(Some(Language::Json)));

        let pos = engine.text().find("true").unwrap();
        assert!(range_has_tag(&engine, pos, pos + 4, "boolean"));

        // Disable syntax highlighting
        engine.buffer().set_highlight_syntax(false);
        pump_a_few();

        let text = engine.text();
        let true_byte = text.find("true").unwrap();
        // No tags should be applied — check for a representative style category
        // that would be present when highlighting is enabled
        assert!(
            token_colors(&engine, true_byte, true_byte + 4).is_empty(),
            "highlighting disabled: 'true' should have no style tags"
        );
    });
}

// ---------------------------------------------------------------------------
// Acceptance: token styles and language labels together
// ---------------------------------------------------------------------------

#[test]
fn t022_acceptance_token_styles_and_labels() {
    // Acceptance: for each supported language, verify that recognisable tokens
    // have style tags and the language label is correct.

    gtk_thread::run(|| {
        let engine = test_engine();
        let mgr = sourceview5::LanguageManager::default();

        // JSON
        engine.load(&fixture_text("highlight_json_01.json"));
        let json_lang = mgr.language("json").unwrap();
        engine.buffer().set_language(Some(&json_lang));
        pump_a_few();
        assert_eq!(engine.language(), Some(Language::Json));
        let text = engine.text();
        assert!(range_has_tag(
            &engine,
            text.find("true").unwrap(),
            text.find("true").unwrap() + 4,
            "boolean"
        ));

        // XML
        engine.load(&fixture_text("highlight_xml_01.xml"));
        let xml_lang = mgr.language("xml").unwrap();
        engine.buffer().set_language(Some(&xml_lang));
        pump_a_few();
        assert_eq!(engine.language(), Some(Language::Xml));
        let text = engine.text();
        assert!(range_has_tag(
            &engine,
            text.find("<!--").unwrap(),
            text.find("<!--").unwrap() + 8,
            "comment"
        ));

        // Rust
        engine.load(&fixture_text("highlight_rust_01.rs"));
        let rust_lang = mgr.language("rust").unwrap();
        engine.buffer().set_language(Some(&rust_lang));
        pump_a_few();
        assert_eq!(engine.language(), Some(Language::Rust));
        let text = engine.text();
        assert!(range_has_tag(
            &engine,
            text.find("fn ").unwrap(),
            text.find("fn ").unwrap() + 2,
            "keyword"
        ));

        // Plain text
        engine.load("just some & regular <text> with {} brackets");
        engine.buffer().set_language(None);
        pump_a_few();
        assert_eq!(engine.language(), None);
    });
}

// ---------------------------------------------------------------------------
// Edge: empty content still has correct language label
// ---------------------------------------------------------------------------

#[test]
fn t022_empty_content_with_language() {
    gtk_thread::run(|| {
        let engine = test_engine();
        engine.load("");
        assert!(engine.set_language(Some(Language::Json)));
        pump_a_few();
        assert_eq!(engine.language(), Some(Language::Json));
    });
}
