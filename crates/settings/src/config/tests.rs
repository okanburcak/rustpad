//! Registered regression tests for T092 settings persistence.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::*;

#[test]
fn t092_saving_a_draft_repairs_invalid_values_and_keeps_future_fields() {
    let dir = TempDir::new("repair-draft");
    let path = dir.join("settings.toml");
    fs::write(&path, "[appearance]\nfuture_value = true\n").unwrap();
    let mut profile = load_from_path(&path);
    profile.settings.editor.tab_size = 0;
    profile.settings.appearance.font_family = "x".repeat(200);
    profile.settings.appearance.font_size = 999;
    profile.save().unwrap();

    let reloaded = load_from_path(&path);
    assert_eq!(profile.settings(), reloaded.settings());
    assert_eq!(reloaded.status(), LoadStatus::Loaded);
    assert_eq!(
        reloaded.settings().editor.tab_size,
        Settings::default().editor.tab_size
    );
    assert_eq!(
        reloaded.settings().appearance.font_family,
        DEFAULT_FONT_FAMILY
    );
    assert_eq!(
        reloaded.settings().appearance.font_size,
        Settings::default().appearance.font_size
    );
    assert!(read(&path).contains("future_value = true"));

    let mut settings = Settings::default();
    settings.appearance.font_size = 999;
    settings.save_to(&path).unwrap();
    assert_eq!(
        load_from_path(&path).settings().appearance.font_size,
        Settings::default().appearance.font_size
    );
    assert!(read(&path).contains("future_value = true"));
}

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(name: &str) -> Self {
        let sequence = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rustpad-t092-{name}-{}-{sequence}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).expect("read settings file")
}

#[test]
fn t092_fresh_profile_enables_highlighting_and_both_formatters() {
    let defaults = Settings::default();
    assert_eq!(defaults.version, SETTINGS_VERSION);
    assert!(defaults.editor.syntax_highlighting);
    assert!(defaults.highlighting_enabled());
    assert!(defaults.tools.json_formatter);
    assert!(defaults.tools.xml_formatter);
    assert!(defaults.formatter_enabled(FormatterKind::Json));
    assert!(defaults.formatter_enabled(FormatterKind::Xml));

    let dir = TempDir::new("fresh");
    let path = dir.join("settings.toml");
    let loaded = load_from_path(&path);
    assert_eq!(loaded.status, LoadStatus::Fresh);
    assert_eq!(loaded.settings, defaults);
    assert!(loaded.diagnostics.is_empty());
    assert!(
        !path.exists(),
        "loading a fresh profile must not create or modify a file"
    );

    let mut loaded = load_from_path(&path);
    loaded
        .save()
        .expect("deliberate save creates the documented file");
    assert!(path.exists());
    let text = read(&path);
    assert!(text.contains("version = 1"));
    assert!(text.contains("syntax_highlighting = true"));
    assert!(text.contains("json_formatter = true"));
    assert!(text.contains("xml_formatter = true"));

    let reloaded = load_from_path(&path);
    assert_eq!(reloaded.status, LoadStatus::Loaded);
    assert!(reloaded.diagnostics.is_empty());
    assert_eq!(reloaded.settings, defaults);
    assert!(reloaded.settings.highlighting_enabled());
    assert!(reloaded.settings.formatter_enabled(FormatterKind::Json));
    assert!(reloaded.settings.formatter_enabled(FormatterKind::Xml));
}

#[test]
fn t092_documented_defaults_cover_every_section_and_roundtrip() {
    let template = documented_default_toml();
    for section in [
        "[editor]",
        "[appearance]",
        "[tools]",
        "[keyboard.shortcuts]",
        "[performance]",
    ] {
        assert!(
            template.contains(section),
            "missing documented section {section}"
        );
    }
    assert!(template.contains("Default: true"));
    assert!(template.contains("[[tools.commands]]"));

    let loaded = load_from_str(template);
    assert_eq!(loaded.status, LoadStatus::Loaded);
    assert!(loaded.diagnostics.is_empty(), "{:?}", loaded.diagnostics);
    assert_eq!(loaded.settings, Settings::default());

    let rendered = Settings::default().to_toml();
    let reparsed = load_from_str(&rendered);
    assert_eq!(reparsed.status, LoadStatus::Loaded);
    assert_eq!(reparsed.settings, Settings::default());
}

#[test]
fn t092_malformed_file_does_not_prevent_startup_or_destroy_settings() {
    let dir = TempDir::new("malformed");
    let path = dir.join("settings.toml");
    let original = b"# user comment and partial work\nversion = 1\n[editor]\nsyntax_highlighting = false\ntab_size = 2\n[future]\nkeep = \"unparsed\"\n[editor\nbroken = true\n";
    fs::write(&path, original).expect("write malformed settings");

    let loaded = load_from_path(&path);
    assert_eq!(loaded.status, LoadStatus::InvalidSyntax);
    assert!(loaded.recovered_from_invalid_file());
    assert!(loaded
        .diagnostics
        .iter()
        .any(|diagnostic| diagnostic.kind == DiagnosticKind::Syntax));
    // Startup still gets the enabled fresh-profile defaults.
    assert!(loaded.settings.highlighting_enabled());
    assert!(loaded.settings.formatter_enabled(FormatterKind::Json));
    assert!(loaded.settings.formatter_enabled(FormatterKind::Xml));

    // Loading did not touch the malformed file or leave a temp file behind.
    assert_eq!(fs::read(&path).unwrap(), original);
    let entries: Vec<_> = fs::read_dir(&dir.path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(entries.len(), 1, "unexpected files after load: {entries:?}");

    // Invalid UTF-8 is also non-fatal and stays untouched until an explicit save.
    let utf8_path = dir.join("invalid-utf8.toml");
    let invalid_utf8 = [0xff, 0xfe, b'[', b'e'];
    fs::write(&utf8_path, invalid_utf8).expect("write invalid utf8");
    let loaded_utf8 = load_from_path(&utf8_path);
    assert_eq!(loaded_utf8.status, LoadStatus::InvalidSyntax);
    assert_eq!(loaded_utf8.settings, Settings::default());
    assert_eq!(fs::read(&utf8_path).unwrap(), invalid_utf8);

    // A deliberate save is the only path that repairs the malformed file.
    let mut loaded = load_from_path(&path);
    loaded.save().expect("deliberate repair save");
    let repaired = read(&path);
    assert!(repaired.contains("version = 1"));
    let reloaded = load_from_path(&path);
    assert_eq!(reloaded.status, LoadStatus::Loaded);
    assert!(reloaded.diagnostics.is_empty());
    assert_eq!(reloaded.settings, Settings::default());
}

#[test]
fn t092_invalid_values_recover_individually_without_overwriting_file() {
    let dir = TempDir::new("recover");
    let path = dir.join("settings.toml");
    let original = r#"# valid TOML with several bad known values
version = 1
future_field = "keep me"

[editor]
syntax_highlighting = false
tab_size = 99
word_wrap = "yes"
editor_future = "keep nested"

[appearance]
theme = "neon"
font_size = 0
toolbar_actions = ["save", 7, "open"]

[tools]
json_formatter = false
xml_formatter = "enabled"

[performance]
max_workers = 0
window_bytes = 99999999

[keyboard.shortcuts]
save = 42
open = "<Control><Shift>o"
"#;
    fs::write(&path, original).expect("write settings with invalid values");

    let loaded = load_from_path(&path);
    assert_eq!(loaded.status, LoadStatus::Recovered);
    assert!(loaded.needs_repair());
    assert_eq!(fs::read_to_string(&path).unwrap(), original);

    let settings = &loaded.settings;
    // Valid fields are preserved while invalid fields fall back to defaults.
    assert!(!settings.editor.syntax_highlighting);
    assert_eq!(settings.editor.tab_size, DEFAULT_TAB_SIZE);
    assert!(!settings.editor.word_wrap);
    assert_eq!(settings.appearance.theme, Theme::FollowSystem);
    assert_eq!(settings.appearance.font_size, DEFAULT_FONT_SIZE);
    assert_eq!(settings.appearance.toolbar_actions, vec!["save", "open"]);
    assert!(!settings.tools.json_formatter);
    assert!(settings.tools.xml_formatter);
    assert_eq!(settings.performance.max_workers, DEFAULT_MAX_WORKERS);
    assert_eq!(settings.performance.window_bytes, DEFAULT_WINDOW_BYTES);
    assert_eq!(
        settings.keyboard.shortcut_override("open"),
        Some("<Control><Shift>o")
    );
    assert_eq!(settings.keyboard.shortcut_override("save"), None);

    let keys: Vec<_> = loaded
        .diagnostics
        .iter()
        .filter_map(|diagnostic| diagnostic.key.as_deref())
        .collect();
    for expected in [
        "editor.tab_size",
        "editor.word_wrap",
        "appearance.theme",
        "appearance.font_size",
        "appearance.toolbar_actions[1]",
        "tools.xml_formatter",
        "performance.max_workers",
        "performance.window_bytes",
        "keyboard.shortcuts.save",
    ] {
        assert!(
            keys.contains(&expected),
            "missing diagnostic for {expected}: {keys:?}"
        );
    }

    // Explicit save writes the repaired values and keeps unknown fields.
    let mut loaded = load_from_path(&path);
    loaded.settings.editor.tab_size = 2;
    loaded.save().expect("deliberate repair save");
    let repaired = read(&path);
    assert!(repaired.contains("future_field = \"keep me\""));
    assert!(repaired.contains("editor_future = \"keep nested\""));
    assert!(repaired.contains("tab_size = 2"));
    assert!(repaired.contains("theme = \"follow-system\""));

    let reloaded = load_from_path(&path);
    assert_eq!(reloaded.status, LoadStatus::Loaded);
    assert!(reloaded.diagnostics.is_empty());
    assert_eq!(reloaded.settings, loaded.settings);
}

#[test]
fn t092_missing_version_migrates_legacy_flat_keys() {
    let dir = TempDir::new("migrate");
    let path = dir.join("settings.toml");
    let legacy = r#"theme = "dark"
tab_size = 2
highlight_syntax = false
json_formatter = false
xml_formatter = true
future_legacy_extension = ["a", "b"]

[keyboard.shortcuts]
save = "<Control><Shift>s"
"#;
    fs::write(&path, legacy).expect("write legacy settings");

    let mut loaded = load_from_path(&path);
    assert_eq!(loaded.status, LoadStatus::Migrated);
    assert!(loaded
        .diagnostics
        .iter()
        .any(|diagnostic| diagnostic.kind == DiagnosticKind::Migrated));
    assert_eq!(loaded.settings.version, SETTINGS_VERSION);
    assert_eq!(loaded.settings.editor.tab_size, 2);
    assert!(!loaded.settings.editor.syntax_highlighting);
    assert_eq!(loaded.settings.appearance.theme, Theme::Dark);
    assert!(!loaded.settings.tools.json_formatter);
    assert!(loaded.settings.tools.xml_formatter);
    assert_eq!(
        loaded.settings.keyboard.shortcut_override("save"),
        Some("<Control><Shift>s")
    );
    // Migration happened in memory only.
    assert_eq!(read(&path), legacy);

    loaded.save().expect("save migrated settings");
    let migrated = read(&path);
    assert!(migrated.contains("version = 1"));
    assert!(migrated.contains("future_legacy_extension"));
    assert!(migrated.contains("\"a\""));
    let reloaded = load_from_path(&path);
    assert_eq!(reloaded.status, LoadStatus::Loaded);
    assert_eq!(reloaded.settings, loaded.settings);
    assert!(reloaded
        .diagnostics
        .iter()
        .all(|diagnostic| diagnostic.kind != DiagnosticKind::Migrated));
}

#[test]
fn t092_unknown_future_fields_survive_compatible_save() {
    let dir = TempDir::new("unknown");
    let path = dir.join("settings.toml");
    let source = r#"# keep this comment
version = 1
future_root = "stay"
future_number = 42

[editor]
syntax_highlighting = true
experimental_model = "v2"

[appearance]
theme = "light"
backdrop = "blur"

[tools]
json_formatter = true
future_tool = { enabled = true, depth = 3 }

[keyboard]
keyboard_future = 7

[keyboard.shortcuts]
save = "<Control>s"

[performance]
window_bytes = 65536
future_budget = "large"

[future_table]
nested = ["x", "y"]
"#;
    fs::write(&path, source).expect("write settings with future fields");

    let mut loaded = load_from_path(&path);
    assert_eq!(loaded.status, LoadStatus::Loaded);
    assert!(loaded.diagnostics.is_empty(), "{:?}", loaded.diagnostics);
    loaded.settings.editor.tab_size = 8;
    loaded.settings.editor.word_wrap = true;
    loaded.settings.appearance.theme = Theme::Dark;
    loaded
        .settings
        .appearance
        .toolbar_actions
        .push("pretty-print".to_owned());
    loaded.settings.tools.json_formatter = false;
    loaded
        .settings
        .keyboard
        .set_shortcut("open", "<Control><Shift>o");
    loaded.settings.performance.window_bytes = 131_072;
    loaded.settings.performance.max_workers = 5;

    loaded.save().expect("compatible save");
    let saved = read(&path);
    for preserved in [
        "# keep this comment",
        "future_root = \"stay\"",
        "future_number = 42",
        "experimental_model = \"v2\"",
        "backdrop = \"blur\"",
        "future_tool = { enabled = true, depth = 3 }",
        "keyboard_future = 7",
        "future_budget = \"large\"",
        "[future_table]",
        "nested = [\"x\", \"y\"]",
    ] {
        assert!(
            saved.contains(preserved),
            "lost future field {preserved} in:\n{saved}"
        );
    }
    assert!(saved.contains("version = 1"));
    assert!(saved.contains("tab_size = 8"));
    assert!(saved.contains("theme = \"dark\""));
    assert!(saved.contains("json_formatter = false"));
    assert!(saved.contains("window_bytes = 131072"));

    let reloaded = load_from_path(&path);
    assert_eq!(reloaded.status, LoadStatus::Loaded);
    assert_eq!(reloaded.settings, loaded.settings);
}

#[test]
fn t092_newer_schema_version_is_read_best_effort_and_not_downgraded() {
    let dir = TempDir::new("future-version");
    let path = dir.join("settings.toml");
    let source = r#"version = 2
future_root = "keep"

[editor]
tab_size = 2

[future_section]
answer = 42
"#;
    fs::write(&path, source).expect("write future version settings");
    let mut loaded = load_from_path(&path);
    assert_eq!(loaded.status, LoadStatus::NewerVersion);
    assert!(loaded
        .diagnostics
        .iter()
        .any(|diagnostic| diagnostic.kind == DiagnosticKind::NewerVersion));
    assert_eq!(loaded.settings.version, 2);
    assert_eq!(loaded.settings.editor.tab_size, 2);
    assert_eq!(read(&path), source);

    loaded.settings.editor.word_wrap = true;
    loaded.save().expect("save future-compatible settings");
    let saved = read(&path);
    assert!(saved.contains("version = 2"), "{saved}");
    assert!(saved.contains("future_root = \"keep\""));
    assert!(saved.contains("[future_section]"));
    assert!(saved.contains("answer = 42"));
    assert!(saved.contains("tab_size = 2"));
    assert!(saved.contains("word_wrap = true"));
}

#[test]
fn t092_alternate_inline_schema_keys_are_recovered_and_preserved() {
    let source = r#"version = 1
editor = { highlighting = false, tab_size = 2 }

[tools.formatters]
json = false
xml = true

[appearance]
theme = "system"
"#;
    let loaded = load_from_str(source);
    assert_eq!(
        loaded.status,
        LoadStatus::Loaded,
        "{:?}",
        loaded.diagnostics
    );
    assert!(!loaded.settings.editor.syntax_highlighting);
    assert_eq!(loaded.settings.editor.tab_size, 2);
    assert!(!loaded.settings.tools.json_formatter);
    assert!(loaded.settings.tools.xml_formatter);
    assert_eq!(loaded.settings.appearance.theme, Theme::FollowSystem);
}

#[test]
fn t092_partial_profile_keeps_base_shortcuts_and_toolbar_available() {
    let default_toolbar = Settings::default().appearance.toolbar_actions;
    assert!(default_toolbar.contains(&"new-tab".to_owned()));
    assert!(default_toolbar.contains(&"open".to_owned()));
    assert!(default_toolbar.contains(&"save".to_owned()));
    assert!(default_toolbar.contains(&"pretty-print".to_owned()));
    assert!(default_toolbar.contains(&"validate".to_owned()));

    // A partially migrated profile that only mentions the theme still gets the
    // base toolbar and no shortcut overrides (registry base keys stay usable).
    let partial = load_from_str("version = 1\n[appearance]\ntheme = \"light\"\n");
    assert_eq!(partial.status, LoadStatus::Loaded);
    assert!(partial.settings.keyboard.shortcuts.is_empty());
    assert_eq!(partial.settings.keyboard.shortcut_override("save"), None);
    assert_eq!(partial.settings.appearance.toolbar_actions, default_toolbar);

    let custom = load_from_str(
        r#"version = 1
[appearance]
toolbar_actions = ["save", "open"]

[keyboard.shortcuts]
save = ""
"#,
    );
    assert_eq!(custom.status, LoadStatus::Loaded);
    assert_eq!(
        custom.settings.appearance.toolbar_actions,
        vec!["save", "open"]
    );
    assert_eq!(custom.settings.keyboard.shortcut_override("save"), Some(""));
    assert_eq!(custom.settings.keyboard.shortcut_override("open"), None);
}

#[test]
fn t092_user_commands_roundtrip_direct_arguments_and_bounds() {
    let dir = TempDir::new("commands");
    let path = dir.join("settings.toml");
    let source = r#"version = 1

[performance]
command_timeout_ms = 3000
max_output_bytes = 4096

[editor]
word_wrap = false

[[tools.commands]]
id = "say"
label = "Say Hello"
program = "/usr/bin/printf"
args = ["hello world", "quote\"and'quote", "$HOME; rm -rf /", "Türkçe"]
timeout_ms = 2500
max_output_bytes = 2048
command_future = "keep"

[[tools.commands]]
id = "defaults"
program = "/bin/echo"
args = ["--", "one"]
"#;
    fs::write(&path, source).expect("write commands settings");

    let mut loaded = load_from_path(&path);
    assert_eq!(loaded.status, LoadStatus::Loaded);
    assert_eq!(loaded.settings.tools.user_commands.len(), 2);
    let say = &loaded.settings.tools.user_commands[0];
    assert_eq!(say.id, "say");
    assert_eq!(say.label, "Say Hello");
    assert_eq!(say.program, "/usr/bin/printf");
    let say_args = vec![
        "hello world".to_owned(),
        "quote\"and'quote".to_owned(),
        "$HOME; rm -rf /".to_owned(),
        "Türkçe".to_owned(),
    ];
    assert_eq!(say.args, say_args);
    assert_eq!(say.timeout_ms, 2500);
    assert_eq!(say.max_output_bytes, 2048);
    let defaults = &loaded.settings.tools.user_commands[1];
    assert_eq!(defaults.label, "defaults");
    assert_eq!(defaults.timeout_ms, 3000);
    assert_eq!(defaults.max_output_bytes, 4096);

    // Saving an unrelated field keeps an unchanged command's forward-compatible
    // nested field intact because the command array is not rewritten.
    loaded.settings.editor.word_wrap = true;
    loaded.save().expect("save with commands");
    let saved = read(&path);
    assert!(saved.contains("command_future = \"keep\""));
    assert!(saved.contains("Türkçe"));
    assert!(saved.contains("$HOME; rm -rf /"));

    let reloaded = load_from_path(&path);
    assert_eq!(reloaded.settings.tools.user_commands.len(), 2);
    assert_eq!(reloaded.settings.tools.user_commands[0].args, say_args);
    assert!(reloaded.settings.editor.word_wrap);
}

#[test]
fn t092_editing_and_reordering_commands_keeps_future_fields_with_their_ids() {
    let dir = TempDir::new("command-future-fields");
    let path = dir.join("settings.toml");
    fs::write(
        &path,
        r#"version = 1

[[tools.commands]]
id = "one"
label = "One" # first label
program = "/bin/echo"
future_field = "first"

[tools.commands.details]
source = "one"

[[tools.commands]]
id = "two"
program = "/bin/echo"
future_field = "second"
"#,
    )
    .unwrap();
    let mut loaded = load_from_path(&path);
    assert!(loaded.diagnostics.is_empty(), "{:?}", loaded.diagnostics);
    loaded.settings.tools.user_commands[0].label = "First".into();
    loaded.settings.tools.user_commands.swap(0, 1);
    loaded.save().expect("save reordered commands");
    let persisted = read(&path);
    assert!(persisted.contains("label = \"First\" # first label"));
    let parsed = persisted.parse::<toml_edit::DocumentMut>().unwrap();
    let rows = parsed["tools"]["commands"].as_array_of_tables().unwrap();
    let second = rows.get(0).unwrap();
    let first = rows.get(1).unwrap();
    assert_eq!(second["id"].as_str(), Some("two"));
    assert_eq!(second["future_field"].as_str(), Some("second"));
    assert_eq!(first["id"].as_str(), Some("one"));
    assert_eq!(first["future_field"].as_str(), Some("first"));
    assert_eq!(first["details"]["source"].as_str(), Some("one"));
    assert_eq!(load_from_path(&path).settings, loaded.settings);
}

#[test]
fn t092_invalid_user_command_is_reported_without_breaking_other_settings() {
    let source = r#"version = 1

[[tools.commands]]
id = "broken"
args = ["missing program"]

[[tools.commands]]
id = "ok"
program = "/bin/true"
args = ["one", 2]
"#;
    let loaded = load_from_str(source);
    assert_eq!(loaded.status, LoadStatus::Recovered);
    assert!(loaded.settings.tools.user_commands.is_empty());
    let keys: Vec<_> = loaded
        .diagnostics
        .iter()
        .filter_map(|diagnostic| diagnostic.key.as_deref())
        .collect();
    assert!(keys.iter().any(|key| key.starts_with("tools.commands[0]")));
    assert!(keys.iter().any(|key| key.starts_with("tools.commands[1]")));
    // Other defaults remain usable even though all commands were rejected.
    assert!(loaded.settings.highlighting_enabled());
    assert!(loaded.settings.formatter_enabled(FormatterKind::Json));
    assert!(loaded.settings.formatter_enabled(FormatterKind::Xml));
}

#[test]
fn t092_default_path_resolution_and_atomic_save() {
    assert_eq!(
        config_path_for(
            Some(OsString::from("/tmp/rustpad-xdg")),
            Some(OsString::from("/home/tester")),
        ),
        Some(PathBuf::from("/tmp/rustpad-xdg/rustpad/settings.toml"))
    );
    // Relative or empty XDG_CONFIG_HOME falls back to HOME.
    assert_eq!(
        config_path_for(
            Some(OsString::from("relative/config")),
            Some(OsString::from("/home/tester")),
        ),
        Some(PathBuf::from("/home/tester/.config/rustpad/settings.toml"))
    );
    assert_eq!(
        config_path_for(
            Some(OsString::from("")),
            Some(OsString::from("/home/tester")),
        ),
        Some(PathBuf::from("/home/tester/.config/rustpad/settings.toml"))
    );
    assert_eq!(
        config_path_for(None, Some(OsString::from("relative"))),
        None
    );
    assert_eq!(config_path_for(None, None), None);

    let dir = TempDir::new("atomic");
    let path = dir.join("nested/config/rustpad/settings.toml");
    let mut settings = Settings::default();
    settings.appearance.theme = Theme::Light;
    settings.save_to(&path).expect("save creates parent dirs");
    assert!(path.exists());
    assert_eq!(
        load_from_path(&path).settings.appearance.theme,
        Theme::Light
    );

    // No temporary files are left after an atomic rename.
    let names: Vec<_> = fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(names.len(), 1);
    assert_eq!(names[0].to_str(), Some("settings.toml"));

    // Settings::save_to also preserves unknown fields in an existing valid file.
    fs::write(
        &path,
        "version = 1\nfuture = \"kept\"\n[appearance]\ntheme = \"dark\"\n",
    )
    .unwrap();
    let mut changed = Settings::default();
    changed.appearance.theme = Theme::Light;
    changed
        .save_to(&path)
        .expect("overwrite preserving unknown");
    let saved = read(&path);
    assert!(saved.contains("future = \"kept\""), "{saved}");
    assert!(saved.contains("theme = \"light\""));

    // An explicit Settings::save_to over malformed bytes is a deliberate repair.
    fs::write(&path, "[appearance\ntheme = \"dark\"\n").unwrap();
    changed.save_to(&path).expect("explicit repair save");
    let repaired = load_from_path(&path);
    assert_eq!(repaired.status, LoadStatus::Loaded);
    assert_eq!(repaired.settings.appearance.theme, Theme::Light);
}

#[test]
fn t092_inline_comments_survive_changed_string_values() {
    let dir = TempDir::new("inline-comments");
    let path = dir.join("settings.toml");
    let source = r#"version = 1

[editor]
default_language = "auto" # keep language comment

[appearance]
theme = "dark" # keep theme comment
font_family = "Monospace" # keep font comment

[keyboard.shortcuts]
save = "<Control>s" # keep shortcut comment
"#;
    fs::write(&path, source).expect("write settings with inline comments");

    let mut loaded = load_from_path(&path);
    assert_eq!(loaded.status, LoadStatus::Loaded);
    loaded.settings.editor.default_language = "rust".to_owned();
    loaded.settings.appearance.theme = Theme::Light;
    loaded.settings.appearance.font_family = "DejaVu Sans Mono".to_owned();
    loaded
        .settings
        .keyboard
        .set_shortcut("save", "<Control><Shift>s");

    loaded.save().expect("save changed string values");
    let saved = read(&path);
    assert!(
        saved.contains("default_language = \"rust\" # keep language comment"),
        "{saved}"
    );
    assert!(
        saved.contains("theme = \"light\" # keep theme comment"),
        "{saved}"
    );
    assert!(
        saved.contains("font_family = \"DejaVu Sans Mono\" # keep font comment"),
        "{saved}"
    );
    assert!(
        saved.contains("save = \"<Control><Shift>s\" # keep shortcut comment"),
        "{saved}"
    );

    let reloaded = load_from_path(&path);
    assert_eq!(reloaded.status, LoadStatus::Loaded);
    assert_eq!(reloaded.settings, loaded.settings);
}

#[test]
fn t092_inline_sections_preserve_unknown_fields_on_compatible_save() {
    let dir = TempDir::new("inline-sections");
    let path = dir.join("settings.toml");
    let source = r#"version = 1
editor = { tab_size = 2, future_editor = "keep" }
appearance = { theme = "system", font_size = 13, toolbar_actions = ["save"], future_appearance = "keep" }
tools = { json_formatter = false, formatters = { future_formatter = "keep" }, future_tool = { enabled = true } }
keyboard = { shortcuts = { save = "<Control>s" }, future_keyboard = 7 }
"#;
    fs::write(&path, source).expect("write inline sections");

    let mut loaded = load_from_path(&path);
    assert_eq!(
        loaded.status,
        LoadStatus::Loaded,
        "{:?}",
        loaded.diagnostics
    );
    assert!(loaded.diagnostics.is_empty(), "{:?}", loaded.diagnostics);
    assert_eq!(loaded.settings.editor.tab_size, 2);
    assert_eq!(loaded.settings.appearance.theme, Theme::FollowSystem);
    assert_eq!(loaded.settings.appearance.toolbar_actions, vec!["save"]);
    assert!(!loaded.settings.tools.json_formatter);
    assert_eq!(
        loaded.settings.keyboard.shortcut_override("save"),
        Some("<Control>s")
    );

    loaded.settings.editor.tab_size = 8;
    loaded.settings.appearance.theme = Theme::Light;
    loaded.settings.appearance.font_size = 15;
    loaded.settings.appearance.toolbar_actions = vec!["save".to_owned(), "open".to_owned()];
    loaded.settings.tools.json_formatter = true;
    loaded
        .settings
        .keyboard
        .set_shortcut("save", "<Control><Shift>s");
    loaded.settings.keyboard.set_shortcut("open", "<Control>o");
    loaded.save().expect("save inline sections");

    let saved = read(&path);
    for preserved in [
        "editor = {",
        "future_editor = \"keep\"",
        "future_appearance = \"keep\"",
        "future_formatter = \"keep\"",
        "future_tool = { enabled = true }",
        "future_keyboard = 7",
    ] {
        assert!(
            saved.contains(preserved),
            "lost inline field {preserved} in:\n{saved}"
        );
    }
    assert!(saved.contains("tab_size = 8"), "{saved}");
    assert!(saved.contains("theme = \"light\""), "{saved}");
    assert!(saved.contains("font_size = 15"), "{saved}");
    assert!(saved.contains("json_formatter = true"), "{saved}");
    assert!(saved.contains("\"open\""), "{saved}");

    let reloaded = load_from_path(&path);
    assert_eq!(
        reloaded.status,
        LoadStatus::Loaded,
        "{:?}",
        reloaded.diagnostics
    );
    assert!(
        reloaded.diagnostics.is_empty(),
        "{:?}",
        reloaded.diagnostics
    );
    assert_eq!(reloaded.settings, loaded.settings);
}

#[test]
fn t092_inline_legacy_aliases_and_dotted_sections_preserve_unknown_fields() {
    let dir = TempDir::new("inline-legacy");
    let path = dir.join("settings.toml");
    let source = r#"version = 1
appearance = { theme = "system", future_appearance = "keep" }
tools = { formatters = { json = false, future_formatter = "keep" }, future_tool = "keep" }
keyboard = { bindings = { save = "<Control>s" }, future_keyboard = 7 }
editor.tab_size = 2
editor.future_editor = "keep"
performance.window_bytes = 65536
performance.future_performance = "keep"
"#;
    fs::write(&path, source).expect("write inline legacy sections");

    let mut loaded = load_from_path(&path);
    assert_eq!(
        loaded.status,
        LoadStatus::Loaded,
        "{:?}",
        loaded.diagnostics
    );
    assert!(loaded.diagnostics.is_empty(), "{:?}", loaded.diagnostics);
    assert_eq!(loaded.settings.appearance.theme, Theme::FollowSystem);
    assert!(!loaded.settings.tools.json_formatter);
    assert_eq!(
        loaded.settings.keyboard.shortcut_override("save"),
        Some("<Control>s")
    );

    loaded.settings.appearance.theme = Theme::Dark;
    loaded.settings.tools.json_formatter = true;
    loaded
        .settings
        .keyboard
        .set_shortcut("save", "<Control><Shift>s");
    loaded.settings.editor.tab_size = 6;
    loaded.settings.performance.window_bytes = 131_072;
    loaded.save().expect("save inline legacy sections");

    let saved = read(&path);
    for preserved in [
        "appearance = {",
        "future_appearance = \"keep\"",
        "formatters = { json = false, future_formatter = \"keep\" }",
        "future_tool = \"keep\"",
        "bindings = { save = \"<Control>s\" }",
        "future_keyboard = 7",
        "future_editor = \"keep\"",
        "future_performance = \"keep\"",
    ] {
        assert!(
            saved.contains(preserved),
            "lost legacy field {preserved} in:\n{saved}"
        );
    }
    assert!(saved.contains("theme = \"dark\""), "{saved}");
    assert!(saved.contains("json_formatter = true"), "{saved}");
    assert!(saved.contains("<Control><Shift>s"), "{saved}");
    assert!(saved.contains("tab_size = 6"), "{saved}");
    assert!(saved.contains("window_bytes = 131072"), "{saved}");

    let reloaded = load_from_path(&path);
    assert_eq!(
        reloaded.status,
        LoadStatus::Loaded,
        "{:?}",
        reloaded.diagnostics
    );
    assert!(
        reloaded.diagnostics.is_empty(),
        "{:?}",
        reloaded.diagnostics
    );
    assert_eq!(reloaded.settings, loaded.settings);
}

#[test]
fn t092_changed_values_preserve_decor_and_trailing_comments() {
    let dir = TempDir::new("value-decor");
    let path = dir.join("settings.toml");
    let source = r#"version = 1

[editor]
syntax_highlighting   = false # keep bool comment
tab_size = 2 # keep int comment
default_language = "auto" # keep language comment

[appearance]
theme = "dark" # keep theme comment
font_size = 13 # keep font size comment
toolbar_actions = ["save", "open"] # keep array comment

[performance]
window_bytes = 65536 # keep performance comment

[[tools.commands]]
id = "say"
label = "Say" # keep command label comment
program = "/bin/echo"
args = ["one"] # keep command args comment
timeout_ms = 1000 # keep timeout comment
command_future = "keep"
"#;
    fs::write(&path, source).expect("write decorated settings");

    let mut loaded = load_from_path(&path);
    assert_eq!(
        loaded.status,
        LoadStatus::Loaded,
        "{:?}",
        loaded.diagnostics
    );
    loaded.settings.editor.syntax_highlighting = true;
    loaded.settings.editor.tab_size = 8;
    loaded.settings.editor.default_language = "rust".to_owned();
    loaded.settings.appearance.theme = Theme::Light;
    loaded.settings.appearance.font_size = 16;
    loaded.settings.appearance.toolbar_actions = vec!["save".to_owned()];
    loaded.settings.performance.window_bytes = 131_072;
    loaded.settings.tools.user_commands[0].label = "Saying".to_owned();
    loaded.settings.tools.user_commands[0].args = vec!["one".to_owned(), "two".to_owned()];
    loaded.settings.tools.user_commands[0].timeout_ms = 2000;
    loaded.save().expect("save decorated values");

    let saved = read(&path);
    for expected in [
        "syntax_highlighting   = true # keep bool comment",
        "tab_size = 8 # keep int comment",
        "default_language = \"rust\" # keep language comment",
        "theme = \"light\" # keep theme comment",
        "font_size = 16 # keep font size comment",
        "toolbar_actions = [\"save\"] # keep array comment",
        "window_bytes = 131072 # keep performance comment",
        "label = \"Saying\" # keep command label comment",
        "args = [\"one\", \"two\"] # keep command args comment",
        "timeout_ms = 2000 # keep timeout comment",
        "command_future = \"keep\"",
    ] {
        assert!(
            saved.contains(expected),
            "lost decoration {expected} in:\n{saved}"
        );
    }

    let reloaded = load_from_path(&path);
    assert_eq!(
        reloaded.status,
        LoadStatus::Loaded,
        "{:?}",
        reloaded.diagnostics
    );
    assert_eq!(reloaded.settings, loaded.settings);
}

#[test]
fn t092_toolbar_actions_falls_back_only_when_nonempty_has_no_valid_actions() {
    let default_toolbar = Settings::default().appearance.toolbar_actions;
    let dir = TempDir::new("toolbar-fallback");
    let path = dir.join("settings.toml");
    let source =
        "version = 1\n[appearance]\ntoolbar_actions = [7, \"\", \"   \"] # keep toolbar comment\n";
    fs::write(&path, source).expect("write invalid toolbar settings");

    let mut loaded = load_from_path(&path);
    assert_eq!(loaded.status, LoadStatus::Recovered);
    assert!(loaded.needs_repair());
    assert_eq!(loaded.settings.appearance.toolbar_actions, default_toolbar);
    let keys: Vec<_> = loaded
        .diagnostics
        .iter()
        .filter_map(|diagnostic| diagnostic.key.as_deref())
        .collect();
    for expected in [
        "appearance.toolbar_actions[0]",
        "appearance.toolbar_actions[1]",
        "appearance.toolbar_actions[2]",
        "appearance.toolbar_actions",
    ] {
        assert!(
            keys.contains(&expected),
            "missing diagnostic for {expected}: {keys:?}"
        );
    }
    assert_eq!(
        read(&path),
        source,
        "invalid source must stay untouched until an explicit repair"
    );

    loaded.save().expect("explicit toolbar repair save");
    let repaired = read(&path);
    assert!(
        repaired.contains("# keep toolbar comment"),
        "repair lost the value comment:\n{repaired}"
    );
    let reloaded = load_from_path(&path);
    assert_eq!(reloaded.status, LoadStatus::Loaded);
    assert!(reloaded.diagnostics.is_empty());
    assert_eq!(
        reloaded.settings.appearance.toolbar_actions,
        default_toolbar
    );

    // An explicitly empty valid array is a deliberate choice to show no
    // toolbar buttons, not an invalid list to replace with defaults.
    let empty_path = dir.join("empty-toolbar.toml");
    fs::write(
        &empty_path,
        "version = 1\n[appearance]\ntoolbar_actions = []\n",
    )
    .expect("write empty toolbar settings");
    let mut empty = load_from_path(&empty_path);
    assert_eq!(empty.status, LoadStatus::Loaded);
    assert!(empty.diagnostics.is_empty(), "{:?}", empty.diagnostics);
    assert!(empty.settings.appearance.toolbar_actions.is_empty());
    empty.save().expect("save explicit empty toolbar");
    let empty_reloaded = load_from_path(&empty_path);
    assert_eq!(empty_reloaded.status, LoadStatus::Loaded);
    assert!(empty_reloaded.diagnostics.is_empty());
    assert!(empty_reloaded
        .settings
        .appearance
        .toolbar_actions
        .is_empty());

    // Mixed valid/invalid entries still keep the valid subset.
    let mixed =
        load_from_str("version = 1\n[appearance]\ntoolbar_actions = [\"save\", 7, \"open\"]\n");
    assert_eq!(mixed.status, LoadStatus::Recovered);
    assert_eq!(
        mixed.settings.appearance.toolbar_actions,
        vec!["save", "open"]
    );
}

#[test]
fn t103_font_family_counts_trimmed_characters_not_raw_bytes() {
    // 128 Unicode scalar values are valid even when their UTF-8 encoding is
    // longer than 128 bytes; surrounding whitespace does not count.
    let multibyte = "İ".repeat(128);
    assert_eq!(multibyte.len(), 256);
    assert_eq!(normalize_font_family(&multibyte), Some(multibyte.as_str()));
    assert_eq!(
        normalize_font_family(&format!("  {multibyte}  ")),
        Some(multibyte.as_str())
    );
    let ascii_128 = "x".repeat(128);
    assert_eq!(
        normalize_font_family(&format!("  {ascii_128}  ")),
        Some(ascii_128.as_str())
    );
    assert_eq!(normalize_font_family(&"İ".repeat(129)), None);
    assert_eq!(normalize_font_family(&"x".repeat(129)), None);
    assert_eq!(normalize_font_family("   "), None);
    assert_eq!(normalize_font_family("Font\u{0007}Name"), None);
    assert_eq!(normalize_font_family("Font Name\t"), None);

    // Load keeps a valid multibyte family instead of silently replacing it
    // with the default or reporting a spurious diagnostic.
    let multilingual = load_from_str(&format!(
        "version = 1\n[appearance]\nfont_family = \"{multibyte}\"\n"
    ));
    assert_eq!(multilingual.status(), LoadStatus::Loaded);
    assert!(multilingual.diagnostics.is_empty());
    assert_eq!(multilingual.settings.appearance.font_family, multibyte);

    let padded = load_from_str(&format!(
        "version = 1\n[appearance]\nfont_family = \"  {ascii_128}  \"\n"
    ));
    assert_eq!(padded.status(), LoadStatus::Loaded);
    assert!(padded.diagnostics.is_empty());
    assert_eq!(padded.settings.appearance.font_family, ascii_128);

    let too_long = load_from_str(&format!(
        "version = 1\n[appearance]\nfont_family = \"{}\"\n",
        "İ".repeat(129)
    ));
    assert_eq!(too_long.status(), LoadStatus::Recovered);
    assert_eq!(
        too_long.settings.appearance.font_family,
        DEFAULT_FONT_FAMILY
    );
    assert!(too_long
        .diagnostics
        .iter()
        .any(|diagnostic| diagnostic.key.as_deref() == Some("appearance.font_family")));

    // A deliberate save keeps the same valid multibyte family instead of
    // repairing it to the default during its parse-and-validate pass.
    let dir = TempDir::new("font-family-roundtrip");
    let path = dir.join("settings.toml");
    let mut settings = Settings::default();
    settings.appearance.font_family = multibyte.clone();
    settings.save_to(&path).expect("save multibyte font family");
    let reloaded = load_from_path(&path);
    assert_eq!(reloaded.status(), LoadStatus::Loaded);
    assert_eq!(reloaded.settings.appearance.font_family, multibyte);
}

#[test]
fn t103_shortcut_overrides_roundtrip_display_labels() {
    let source = r#"version = 1
[keyboard.shortcuts]
find = "Ctrl+Page Up"
replace = "Ctrl+Page Down"
open = "Ctrl+KP Page Up"
"new-tab" = "Ctrl+Alt+Page Down"
save = ""
future_action = "Super+Future Special Key"
"#;
    let dir = TempDir::new("shortcut-page-keys");
    let path = dir.join("settings.toml");
    fs::write(&path, source).expect("write page-key overrides");

    let mut loaded = load_from_path(&path);
    let assert_shortcuts = |profile: &LoadedSettings| {
        assert_eq!(
            profile.status(),
            LoadStatus::Loaded,
            "{:?}",
            profile.diagnostics
        );
        assert!(profile.diagnostics.is_empty());
        for (action, shortcut) in [
            ("find", "Ctrl+Page Up"),
            ("replace", "Ctrl+Page Down"),
            ("open", "Ctrl+KP Page Up"),
            ("new-tab", "Ctrl+Alt+Page Down"),
            ("save", ""),
            ("future_action", "Super+Future Special Key"),
        ] {
            assert_eq!(
                profile.settings.keyboard.shortcut_override(action),
                Some(shortcut)
            );
        }
    };
    assert_shortcuts(&loaded);
    loaded.settings.editor.tab_size = 2;
    loaded.save().expect("save page-key overrides");
    assert_shortcuts(&load_from_path(&path));

    let mixed = load_from_str(
        r#"version = 1
[keyboard.shortcuts]
open = "Ctrl+\u0007o"
find = "Ctrl+Page Up"
"#,
    );
    assert_eq!(
        mixed.status(),
        LoadStatus::Recovered,
        "{:?}",
        mixed.diagnostics
    );
    assert_eq!(mixed.settings.keyboard.shortcut_override("open"), None);
    assert_eq!(
        mixed.settings.keyboard.shortcut_override("find"),
        Some("Ctrl+Page Up")
    );
    let diagnostic = mixed
        .diagnostics
        .iter()
        .find(|diagnostic| diagnostic.key.as_deref() == Some("keyboard.shortcuts.open"))
        .expect("invalid accelerator diagnostic");
    assert!(
        diagnostic.message.contains("invalid accelerator string"),
        "{diagnostic:?}"
    );
}
