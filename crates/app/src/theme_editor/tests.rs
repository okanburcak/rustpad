//! T094 focused tests for custom themes: schema validation, field-level
//! fallback, live two-view updates, preview, export/import round-trip, file
//! loading and reset.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use gtk::glib;
use gtk::prelude::*;
use sourceview5::prelude::BufferExt;

use super::*;
use crate::appearance::{style_scheme_for_mode, ThemeMode};
use crate::ports::gtk_thread;

const SEA_THEME: &str = r##"version = 1
id = "sea-glass"
name = "Sea Glass"
base = "dark"

[editor]
background = "#102030"
foreground = "#e0f0ff"
caret = "#00ffaa"
selection_background = "#204060"
selection_foreground = "#ffffff"
current_line = "#182838"
gutter_background = "#0b1620"
gutter_foreground = "#608090"
search_background = "#ffee55"
search_foreground = "#102030"
current_search_background = "#ff8800"
current_search_foreground = "#102030"
error = "#ff3355"
warning = "#ffcc00"
info = "#33cc88"

[syntax]
comment = "#506070"
string = "#88dd99"
keyword = "#ff66cc"
type = "#66aaff"
function = "#ffaa44"
builtin = "#ffaa44"
number = "#ffaa44"
constant = "#ff8888"
operator = "#99ddff"
preprocessor = "#ddaaff"
tag = "#ff8888"
attribute = "#66aaff"
variable = "#e0f0ff"
"##;

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rustpad-t094-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn pump() {
    let context = glib::MainContext::default();
    for _ in 0..10 {
        for _ in 0..1000 {
            if !context.iteration(false) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn t094_schema_validates_colors_and_reports_the_offending_field() {
    let parsed = ThemeDefinition::parse(SEA_THEME).unwrap();
    assert_eq!(parsed.version, SCHEMA_VERSION);
    assert_eq!(parsed.id, "sea-glass");
    assert_eq!(parsed.name, "Sea Glass");
    assert_eq!(parsed.base, ThemeBase::Dark);
    assert_eq!(parsed.editor.background, "#102030");
    assert_eq!(parsed.syntax.type_name, "#66aaff");
    let serialized = parsed.to_toml();
    assert!(serialized.starts_with("version = 1\n"));
    assert_eq!(ThemeDefinition::parse(&serialized).unwrap(), parsed);

    // Partial themes inherit the selected built-in base.
    let partial = ThemeDefinition::parse(
        "version = 1\nid = \"brief\"\nname = \"Brief\"\nbase = \"light\"\n\n[editor]\nbackground = \"#fafafa\"\n",
    )
    .unwrap();
    let light = ThemeDefinition::builtin(ThemeBase::Light);
    assert_eq!(partial.editor.background, "#fafafa");
    assert_eq!(partial.editor.foreground, light.editor.foreground);
    assert_eq!(partial.syntax.keyword, light.syntax.keyword);

    // Invalid editor colour: exact field reported.
    let bad_editor = SEA_THEME.replace("#102030", "#12zzzz");
    let error = ThemeDefinition::parse(&bad_editor).unwrap_err();
    assert_eq!(error.field, "editor.background");
    assert!(error.to_string().contains("editor.background"));

    // Invalid syntax colour: exact field reported.
    let bad_syntax = SEA_THEME.replace("keyword = \"#ff66cc\"", "keyword = \"#12345\"");
    let error = ThemeDefinition::parse(&bad_syntax).unwrap_err();
    assert_eq!(error.field, "syntax.keyword");

    // Non-hex and non-prefixed values are rejected.
    let error = ThemeDefinition::parse(&SEA_THEME.replace("#00ffaa", "chartreuse")).unwrap_err();
    assert_eq!(error.field, "editor.caret");

    // Schema identity fields report their own names.
    let error = ThemeDefinition::parse("id = \"x\"\nname = \"X\"\nbase = \"dark\"\n").unwrap_err();
    assert_eq!(error.field, "version");
    let error =
        ThemeDefinition::parse(&SEA_THEME.replace("version = 1", "version = 2")).unwrap_err();
    assert_eq!(error.field, "version");
    let error = ThemeDefinition::parse(&SEA_THEME.replace("base = \"dark\"", "base = \"sepia\""))
        .unwrap_err();
    assert_eq!(error.field, "base");
    let error = ThemeDefinition::parse(&SEA_THEME.replace("id = \"sea-glass\"", "id = \"../sea\""))
        .unwrap_err();
    assert_eq!(error.field, "id");
    let error = ThemeDefinition::parse(&format!("{SEA_THEME}\n[other]\n")).unwrap_err();
    assert_eq!(error.field, "section");
    let error = ThemeDefinition::parse(&format!("{SEA_THEME}\n[editor]\nunknown = \"#ffffff\"\n"))
        .unwrap_err();
    assert_eq!(error.field, "editor.unknown");
    let error = ThemeDefinition::parse(&format!("{SEA_THEME}\n[syntax]\nunknown = \"#ffffff\"\n"))
        .unwrap_err();
    assert_eq!(error.field, "syntax.unknown");
}

#[test]
fn t094_builtin_themes_validate_and_roundtrip_through_export() {
    for base in [ThemeBase::Light, ThemeBase::Dark] {
        let builtin = ThemeDefinition::builtin(base);
        builtin.validate().unwrap();
        let exported = builtin.to_toml();
        let reparsed = ThemeDefinition::parse(&exported).unwrap();
        assert_eq!(reparsed, builtin);
    }
    let light = ThemeDefinition::builtin(ThemeBase::Light);
    let dark = ThemeDefinition::builtin(ThemeBase::Dark);
    assert_eq!(light.editor.background, "#ffffff");
    assert_eq!(dark.editor.background, "#1e1e2e");
    assert_ne!(light.syntax.keyword, dark.syntax.keyword);
}

#[test]
fn t094_rendered_css_and_scheme_contain_editor_and_syntax_colors() {
    let theme = ThemeDefinition::parse(SEA_THEME).unwrap();
    let css = render_editor_css(&theme);
    assert!(css.contains("background-color: #102030;"));
    assert!(css.contains("color: #e0f0ff;"));
    assert!(css.contains("caret-color: #00ffaa;"));
    assert!(css.contains("background-color: #204060;"));
    assert!(css.contains("color: #ff66cc;"), "syntax keyword in CSS");
    assert!(css.contains("text-decoration-color: #ff3355;"));
    assert!(css.contains(".search-match.current-match"));

    let preview = render_preview_css(&theme, "rustpad-theme-preview-custom-7");
    assert!(preview.contains(".rustpad-theme-preview-custom-7 textview text"));
    assert!(preview.contains("background-color: #102030;"));
    assert!(preview.contains("color: #88dd99;"));

    let xml = render_scheme_xml(&theme, "rustpad-custom-sea-glass-1");
    assert!(xml.contains("<style-scheme id=\"rustpad-custom-sea-glass-1\""));
    assert!(xml.contains("name=\"Sea Glass\""));
    assert!(xml.contains("<style name=\"text\" foreground=\"#e0f0ff\" background=\"#102030\"/>"));
    assert!(xml.contains("<style name=\"def:keyword\" foreground=\"#ff66cc\""));
    assert!(xml.contains("<style name=\"def:string\" foreground=\"#88dd99\"/>"));
}

#[test]
fn t094_valid_custom_theme_updates_both_views_and_survives_export_import() {
    gtk_thread::run(|| {
        let window = gtk::Window::new();
        let display = WidgetExt::display(&window);
        let editor = ThemeEditor::new(&display);
        assert!(editor.active().is_none());
        assert!(editor.active_css().is_none());

        let buffer1 = sourceview5::Buffer::new(None);
        let view1 = sourceview5::View::with_buffer(&buffer1);
        buffer1.set_text("print(\"one\")");
        let buffer2 = sourceview5::Buffer::new(None);
        let view2 = sourceview5::View::with_buffer(&buffer2);
        buffer2.set_text("fn second() {}");

        let holder = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        holder.append(&view1);
        holder.append(&view2);
        let preview_window = gtk::Window::new();
        preview_window.set_child(Some(&holder));
        preview_window.present();
        pump();

        editor.register_buffer(&buffer1);
        editor.register_buffer(&buffer2);
        let applied = editor.import_text(SEA_THEME).unwrap();
        assert_eq!(applied.id, "sea-glass");
        assert_eq!(editor.active(), Some(applied.clone()));
        assert_eq!(editor.base(), ThemeBase::Dark);
        let css = editor.active_css().expect("custom CSS installed");
        assert!(css.contains("background-color: #102030;"));
        assert!(css.contains("color: #ff66cc;"));

        // Both real views share the newly generated style scheme and preserve
        // their content.
        let id1 = buffer1
            .style_scheme()
            .expect("view 1 styled")
            .id()
            .to_string();
        let id2 = buffer2
            .style_scheme()
            .expect("view 2 styled")
            .id()
            .to_string();
        assert!(id1.starts_with("rustpad-custom-sea-glass-"), "{id1}");
        assert_eq!(id1, id2);
        assert!(view1.is_mapped());
        assert!(view2.is_mapped());
        assert_eq!(
            buffer1
                .text(&buffer1.start_iter(), &buffer1.end_iter(), true)
                .to_string(),
            "print(\"one\")"
        );
        assert_eq!(
            buffer2
                .text(&buffer2.start_iter(), &buffer2.end_iter(), true)
                .to_string(),
            "fn second() {}"
        );

        // A buffer opened after the import is updated when registered.
        let buffer3 = sourceview5::Buffer::new(None);
        editor.register_buffer(&buffer3);
        assert_eq!(buffer3.style_scheme().unwrap().id().to_string(), id1);

        let exported = editor.export_text();
        assert_eq!(exported, applied.to_toml());

        // Reset removes custom CSS and restores the built-in fallback scheme.
        let reset = editor.reset();
        assert_eq!(reset, ThemeDefinition::builtin(ThemeBase::Dark));
        assert!(editor.active().is_none());
        assert!(editor.active_css().is_none());
        let fallback = style_scheme_for_mode(ThemeMode::Dark).expect("bundled dark scheme");
        for buffer in [&buffer1, &buffer2, &buffer3] {
            assert_eq!(
                buffer.style_scheme().unwrap().id().to_string(),
                fallback.id().to_string()
            );
        }

        // Import the exported text into a fresh controller on two views.
        let editor2 = ThemeEditor::new(&display);
        let left = sourceview5::Buffer::new(None);
        let right = sourceview5::Buffer::new(None);
        let left_view = sourceview5::View::with_buffer(&left);
        let right_view = sourceview5::View::with_buffer(&right);
        holder.append(&left_view);
        holder.append(&right_view);
        pump();
        editor2.register_buffer(&left);
        editor2.register_buffer(&right);
        let reimported = editor2.import_text(&exported).unwrap();
        assert_eq!(reimported, applied);
        let left_id = left.style_scheme().unwrap().id().to_string();
        let right_id = right.style_scheme().unwrap().id().to_string();
        assert!(left_id.starts_with("rustpad-custom-sea-glass-"));
        assert_eq!(left_id, right_id);

        // Re-applying after a built-in mode switch restores the custom scheme
        // on every tracked view.
        if let Some(light_scheme) = style_scheme_for_mode(ThemeMode::Light) {
            left.set_style_scheme(Some(&light_scheme));
            right.set_style_scheme(Some(&light_scheme));
        }
        editor2.reapply();
        assert_eq!(left.style_scheme().unwrap().id().to_string(), left_id);
        assert_eq!(right.style_scheme().unwrap().id().to_string(), right_id);

        preview_window.destroy();
        drop(editor2);
        drop(editor);
        window.destroy();
    });
}

#[test]
fn t094_invalid_color_falls_back_to_previous_theme_and_reports_field() {
    gtk_thread::run(|| {
        let window = gtk::Window::new();
        let display = WidgetExt::display(&window);
        let editor = ThemeEditor::new(&display);

        let buffer1 = sourceview5::Buffer::new(None);
        let buffer2 = sourceview5::Buffer::new(None);
        editor.register_buffer(&buffer1);
        editor.register_buffer(&buffer2);

        // With no previous custom theme, invalid input leaves the built-in
        // working scheme untouched.
        let bad_first = SEA_THEME.replace("background = \"#102030\"", "background = \"#12345\"");
        let error = editor.import_text(&bad_first).unwrap_err();
        assert_eq!(error.field, "editor.background");
        assert!(editor.active().is_none());
        assert!(editor.active_css().is_none());
        editor.current_definition().validate().unwrap();

        // Install a valid theme, then reject invalid colour data.
        let working = editor.import_text(SEA_THEME).unwrap();
        let working_export = editor.export_text();
        let scheme1 = buffer1.style_scheme().unwrap().id().to_string();
        let scheme2 = buffer2.style_scheme().unwrap().id().to_string();
        assert_eq!(scheme1, scheme2);

        let bad_caret = SEA_THEME.replace("caret = \"#00ffaa\"", "caret = \"#gggggg\"");
        let error = editor.import_text(&bad_caret).unwrap_err();
        assert_eq!(error.field, "editor.caret");
        assert_eq!(editor.active(), Some(working.clone()));
        assert_eq!(editor.export_text(), working_export);
        assert!(editor
            .active_css()
            .unwrap()
            .contains("caret-color: #00ffaa;"));
        assert_eq!(buffer1.style_scheme().unwrap().id().to_string(), scheme1);
        assert_eq!(buffer2.style_scheme().unwrap().id().to_string(), scheme2);

        // Editing through the public definition API follows the same
        // validation and fallback path.
        let mut edited = editor.active().unwrap();
        assert!(edited.set_editor_color("search_background", "#ffffff"));
        assert!(edited.set_syntax_color("keyword", "#abcdef"));
        let applied = editor.apply_definition(&edited).unwrap();
        assert_eq!(applied.editor.search_background, "#ffffff");
        assert_eq!(applied.syntax.keyword, "#abcdef");
        let edited_export = editor.export_text();
        let scheme_before_bad_edit = buffer1.style_scheme().unwrap().id().to_string();

        let mut invalid = editor.active().unwrap();
        assert!(invalid.set_editor_color("gutter_background", "not-a-color"));
        assert!(!invalid.set_editor_color("no_such_field", "#ffffff"));
        let error = editor.apply_definition(&invalid).unwrap_err();
        assert_eq!(error.field, "editor.gutter_background");
        assert_eq!(editor.active(), Some(applied.clone()));
        assert_eq!(editor.export_text(), edited_export);
        assert_eq!(
            buffer1.style_scheme().unwrap().id().to_string(),
            scheme_before_bad_edit
        );

        let mut invalid_syntax = editor.active().unwrap();
        assert!(invalid_syntax.set_syntax_color("type", "#00000"));
        let error = editor.apply_definition(&invalid_syntax).unwrap_err();
        assert_eq!(error.field, "syntax.type");
        assert_eq!(editor.active(), Some(applied));

        drop(editor);
        window.destroy();
    });
}

#[test]
fn t094_import_export_file_editing_and_invalid_file_preserved() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("files");
        let window = gtk::Window::new();
        let display = WidgetExt::display(&window);

        let editor1 = ThemeEditor::with_scheme_dir(&display, scratch.path("schemes-a")).unwrap();
        editor1.import_text(SEA_THEME).unwrap();
        let export_path = scratch.path("sea-glass.toml");
        editor1.export_to(&export_path).unwrap();
        let exported = fs::read_to_string(&export_path).unwrap();
        assert_eq!(exported, editor1.export_text());

        let editor2 = ThemeEditor::with_scheme_dir(&display, scratch.path("schemes-b")).unwrap();
        let loaded = editor2.import_file(&export_path).unwrap();
        assert_eq!(loaded, ThemeDefinition::parse(SEA_THEME).unwrap());
        assert_eq!(editor2.active(), Some(loaded.clone()));

        // Edit a loaded definition and re-apply it.
        let mut edited = loaded.clone();
        edited.name = "Sea Glass Edited".into();
        assert!(edited.set_editor_color("background", "#0a1a2a"));
        assert!(edited.set_syntax_color("keyword", "#00ccff"));
        let applied = editor2.apply_definition(&edited).unwrap();
        assert_eq!(applied.name, "Sea Glass Edited");
        assert!(editor2.export_text().contains("background = \"#0a1a2a\""));
        assert!(editor2.export_text().contains("keyword = \"#00ccff\""));

        // Invalid file: error reports the field, leaves the file on disk
        // untouched, and keeps the previous working theme active.
        let invalid_path = scratch.path("broken.toml");
        let invalid_text = SEA_THEME.replace("string = \"#88dd99\"", "string = \"nope\"");
        fs::write(&invalid_path, &invalid_text).unwrap();
        let error = editor2.import_file(&invalid_path).unwrap_err();
        assert_eq!(error.field, "syntax.string");
        assert_eq!(fs::read_to_string(&invalid_path).unwrap(), invalid_text);
        assert_eq!(editor2.active(), Some(applied.clone()));

        let missing = editor2
            .import_file(&scratch.path("missing.toml"))
            .unwrap_err();
        assert_eq!(missing.field, "file");

        // Failed export to a missing directory does not disturb active state.
        let error = editor2
            .export_to(&scratch.path("no-such-dir").join("theme.toml"))
            .unwrap_err();
        assert_eq!(error.field, "file");
        assert_eq!(editor2.active(), Some(applied));

        drop(editor2);
        drop(editor1);
        window.destroy();
    });
}

#[test]
fn t094_preview_renders_isolated_sourceview_without_changing_active_theme() {
    gtk_thread::run(|| {
        let window = gtk::Window::new();
        let display = WidgetExt::display(&window);
        let editor = ThemeEditor::new(&display);
        let buffer = sourceview5::Buffer::new(None);
        editor.register_buffer(&buffer);
        let applied = editor.import_text(SEA_THEME).unwrap();
        let active_scheme = buffer.style_scheme().unwrap().id().to_string();
        let css_before = editor.active_css();
        let exported_before = editor.export_text();

        let preview = editor.preview(&applied).unwrap();
        assert!(preview.widget().is_visible());
        assert!(preview.widget().has_css_class("rustpad-theme-preview"));
        assert!(preview
            .widget()
            .has_css_class("rustpad-theme-preview-custom-2"));
        assert!(preview.view().is_visible());
        assert!(!preview.view().is_editable());
        assert_eq!(*preview.theme(), applied);
        assert_eq!(preview.base(), ThemeBase::Dark);
        let preview_text = preview
            .buffer()
            .text(
                &preview.buffer().start_iter(),
                &preview.buffer().end_iter(),
                true,
            )
            .to_string();
        assert!(preview_text.contains("fn main"));
        let preview_scheme = preview.style_scheme().expect("preview style scheme");
        assert!(preview_scheme
            .id()
            .starts_with("rustpad-preview-sea-glass-"));

        // Previewing never changes the active theme or tracked editor buffer.
        assert_eq!(editor.active(), Some(applied.clone()));
        assert_eq!(editor.active_css(), css_before);
        assert_eq!(editor.export_text(), exported_before);
        assert_eq!(
            buffer.style_scheme().unwrap().id().to_string(),
            active_scheme
        );

        let holder = gtk::Window::new();
        holder.set_child(Some(preview.widget()));
        holder.present();
        pump();
        assert!(preview.view().is_mapped());
        holder.set_child(None::<&gtk::Widget>);
        holder.destroy();

        // Invalid preview input reports the field and installs nothing.
        let error = editor
            .preview_text(&SEA_THEME.replace("tag = \"#ff8888\"", "tag = \"radiant\""))
            .unwrap_err();
        assert_eq!(error.field, "syntax.tag");
        assert_eq!(editor.active(), Some(applied));

        drop(preview);
        drop(editor);
        window.destroy();
    });
}
