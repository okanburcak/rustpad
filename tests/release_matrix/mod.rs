//! RustPad v1.0 release regression matrix (T102).
//!
//! These are black-box release checks that drive the real GTK shell, product
//! storage, session/journal recovery, settings store, editor engine, keymap
//! and macro replay. Each case names the user workflow it protects and is
//! designed to fail when the corresponding behavior regresses.
//!
//! Run under a virtual display, serialized like the rest of the GTK suites:
//! `xvfb-run -a cargo test --locked -p rustpad-app --test t102_regression_matrix
//! -- --test-threads=1`.
//!
//! The matching manual checklist for a fresh profile, an existing profile and
//! a clean Ubuntu desktop is `docs/qa/release-regression-checklist.md`.

use std::cell::Cell;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use gtk::gio;
use gtk::glib;
use gtk::prelude::*;
use sourceview5::prelude::BufferExt;

use rustpad_app::appearance::ThemeMode;
use rustpad_app::encoding::Encoding as TextEncoding;
use rustpad_app::find_dialog::{Field, FindAction, Key, Mods, ScopeKind};
use rustpad_app::keymap::{self, KeymapStore, KeymapUi, MemoryKeymapStore};
use rustpad_app::launch::{main_window_at, open_into};
use rustpad_app::shell::{normalize_accel, Shell, Tab};
use rustpad_app::wiring::core::install_wiring;
use rustpad_app::wiring::performance::{install_performance_with, PerformancePolicy};
use rustpad_contracts::{DocumentId, Formatter, Language};
use rustpad_editor::display;
use rustpad_editor::gtk_thread;
use rustpad_editor::macros::{
    AllowReplay, DocumentGuard, Macro, MacroCommand, MacroError, NoCancellation, ReplayControl,
    ReplayOptions,
};
use rustpad_editor::{EditorEngine, SourceEngine};
use rustpad_search::Cancellation;
use rustpad_session::journal::{JournalStatus, WriteFault};
use rustpad_settings::config::{
    load_from_path, LoadStatus, Settings, Theme, DEFAULT_FONT_SIZE, SETTINGS_VERSION,
};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn workspace_root() -> PathBuf {
    let mut dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    loop {
        let manifest = dir.join("Cargo.toml");
        if fs::read_to_string(&manifest).is_ok_and(|text| text.contains("[workspace]")) {
            return dir;
        }
        assert!(dir.pop(), "workspace root not found");
    }
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rustpad-t102-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self, relative: &str) -> PathBuf {
        let path = self.0.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn pump() {
    let context = glib::MainContext::default();
    for _ in 0..8 {
        while context.iteration(false) {}
        std::thread::sleep(Duration::from_millis(6));
    }
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let context = glib::MainContext::default();
    let deadline = Instant::now() + Duration::from_secs(25);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        while context.iteration(false) {}
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn shortcut_for(shell: &Shell, accel: &str) -> Option<gtk::Shortcut> {
    let wanted = normalize_accel(accel)?;
    let controller = shell.shortcuts();
    (0..controller.n_items())
        .filter_map(|index| controller.item(index)?.downcast::<gtk::Shortcut>().ok())
        .find(|shortcut| {
            shortcut
                .trigger()
                .and_then(|trigger| normalize_accel(&trigger.to_str()))
                .as_deref()
                == Some(wanted.as_str())
        })
}

fn has_shortcut(shell: &Shell, accel: &str) -> bool {
    shortcut_for(shell, accel).is_some()
}

/// Activate the shell shortcut registered for `accel`, as a key press would.
fn press(shell: &Shell, accel: &str) -> bool {
    let Some(shortcut) = shortcut_for(shell, accel) else {
        return false;
    };
    shortcut
        .action()
        .unwrap()
        .activate(gtk::ShortcutActionFlags::empty(), shell.window(), None)
}

fn collect_menu_actions(model: &gio::MenuModel, out: &mut Vec<String>) {
    for index in 0..model.n_items() {
        if let Some(action) = model
            .item_attribute_value(index, "action", None)
            .and_then(|value| value.str().map(str::to_owned))
        {
            out.push(action);
        }
        for link in ["submenu", "section"] {
            if let Some(child) = model.item_link(index, link) {
                collect_menu_actions(&child, out);
            }
        }
    }
}

fn toolbar_has_action(shell: &Shell, action: &str) -> bool {
    let wanted = format!("win.{action}");
    let mut child = shell.toolbar().first_child();
    while let Some(widget) = child {
        child = widget.next_sibling();
        if let Some(button) = widget.downcast_ref::<gtk::Button>() {
            if button.action_name().is_some_and(|name| name == wanted) {
                return true;
            }
        }
    }
    false
}

fn append_text(tab: &Tab, text: &str) {
    let buffer = tab.engine().buffer();
    buffer.begin_user_action();
    buffer.insert(&mut buffer.end_iter(), text);
    buffer.end_user_action();
}

fn type_text(tab: &Tab, text: &str) {
    let buffer = tab.engine().buffer();
    buffer.begin_user_action();
    buffer.insert_at_cursor(text);
    buffer.end_user_action();
}

fn tab_with_path(shell: &Shell, path: &Path) -> Option<Rc<Tab>> {
    shell
        .tabs()
        .tabs()
        .into_iter()
        .find(|tab| tab.path().as_deref() == Some(path))
}

fn new_shell() -> (gtk::Window, Rc<Shell>) {
    let window = gtk::Window::new();
    let shell = Shell::new(&window);
    install_wiring(&shell);
    shell.present();
    pump();
    (window, shell)
}

fn live_shell(profile: &Path) -> (gtk::Window, Rc<Shell>) {
    let window = gtk::Window::new();
    let shell = main_window_at(&window, Some(profile));
    shell.present();
    pump();
    (window, shell)
}

fn wait_for_live_session(shell: &Shell) {
    wait_until("deferred wiring and session restore", || {
        shell.session_controller().is_some() && shell.search().is_some()
    });
    pump();
}

fn respond_to_visible_prompt(response: gtk::ResponseType) -> bool {
    let dialog = gtk::Window::list_toplevels()
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::MessageDialog>().ok())
        .find(|dialog| dialog.is_visible());
    if let Some(dialog) = dialog {
        dialog.response(response);
        true
    } else {
        false
    }
}

fn assert_no_temporary_files(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().into_owned();
        assert!(
            !name.ends_with(".tmp") && !name.starts_with(".tmp-"),
            "temporary file left behind: {}",
            entry.path().display()
        );
        if entry.file_type().unwrap().is_dir() {
            assert_no_temporary_files(&entry.path());
        }
    }
}

struct CancelAfterFirstRun(Cell<bool>);

impl ReplayControl for CancelAfterFirstRun {
    fn is_cancelled(&self) -> bool {
        self.0.get()
    }

    fn after_run(&self, completed: usize, total: usize) {
        if completed >= 1 && completed < total {
            self.0.set(true);
        }
    }
}

// ---------------------------------------------------------------------------
// Installation, upgrades, fresh and existing profiles
// ---------------------------------------------------------------------------

#[test]
fn t102_install_upgrade_profile_and_desktop_assets() {
    // Install assets: the desktop launcher, icon and MIME types are present
    // and point at the installed `rustpad` binary with file arguments.
    let root = workspace_root();
    let desktop =
        fs::read_to_string(root.join("resources/desktop/io.github.rustpad.RustPad.desktop"))
            .expect("desktop entry is shipped");
    assert!(desktop.contains("[Desktop Entry]"));
    assert!(desktop.contains("Exec=rustpad %F"));
    assert!(desktop.contains("Icon=io.github.rustpad.RustPad"));
    assert!(desktop.contains("MimeType=text/plain;application/json;text/xml;"));
    assert!(root
        .join("resources/desktop/io.github.rustpad.RustPad.svg")
        .is_file());

    let scratch = Scratch::new("install-profile");
    let path = scratch.path("config/rustpad/settings.toml");

    // Fresh profile: defaults are active immediately, and simply launching
    // does not create or rewrite the user's settings file.
    let fresh = load_from_path(&path);
    assert_eq!(fresh.status(), LoadStatus::Fresh);
    assert!(!path.exists());
    assert_eq!(fresh.settings.version, SETTINGS_VERSION);
    assert!(fresh.settings.editor.syntax_highlighting);
    assert!(fresh.settings.tools.json_formatter);
    assert!(fresh.settings.tools.xml_formatter);
    assert_eq!(fresh.settings.appearance.theme, Theme::FollowSystem);
    assert_eq!(fresh.settings.appearance.font_size, DEFAULT_FONT_SIZE);
    assert_eq!(
        fresh.settings.appearance.toolbar_actions,
        Settings::default().appearance.toolbar_actions
    );
    assert!(fresh.settings.keyboard.shortcuts.is_empty());

    // A deliberate save writes the versioned file with all documented defaults.
    let mut fresh = load_from_path(&path);
    fresh.settings.appearance.theme = Theme::Dark;
    fresh.settings.appearance.font_size = 18;
    fresh.settings.editor.tab_size = 2;
    fresh
        .settings
        .keyboard
        .set_shortcut("save", "<Control><Shift><Alt>s");
    fresh.save().expect("fresh profile save");
    let saved_text = fs::read_to_string(&path).unwrap();
    assert!(saved_text.contains("version = 1"));
    let reloaded = load_from_path(&path);
    assert_eq!(reloaded.status(), LoadStatus::Loaded);
    assert_eq!(reloaded.settings, fresh.settings);
    assert_eq!(reloaded.settings.appearance.font_size, 18);
    assert_eq!(
        reloaded.settings.keyboard.shortcut_override("save"),
        Some("<Control><Shift><Alt>s")
    );

    // Existing profile from an older flat/unversioned layout: migrate in
    // memory without modifying the file, keep unknown fields on explicit save
    // and never downgrade a newer schema version.
    let legacy_path = scratch.path("legacy/rustpad/settings.toml");
    let legacy_source = r#"# existing v0.6 profile
theme = "dark"
tab_size = 2
highlight_syntax = false
json_formatter = false
xml_formatter = true
future_legacy_extension = ["a", "b"]

[keyboard.shortcuts]
save = "<Control><Shift>s"
"#;
    fs::write(&legacy_path, legacy_source).unwrap();
    let mut migrated = load_from_path(&legacy_path);
    assert_eq!(migrated.status(), LoadStatus::Migrated);
    assert!(migrated.diagnostics.iter().any(|diagnostic| {
        diagnostic.kind == rustpad_settings::config::DiagnosticKind::Migrated
    }));
    assert_eq!(fs::read_to_string(&legacy_path).unwrap(), legacy_source);
    assert_eq!(migrated.settings.version, SETTINGS_VERSION);
    assert_eq!(migrated.settings.editor.tab_size, 2);
    assert!(!migrated.settings.editor.syntax_highlighting);
    assert_eq!(migrated.settings.appearance.theme, Theme::Dark);
    assert!(!migrated.settings.tools.json_formatter);
    assert!(migrated.settings.tools.xml_formatter);
    migrated.save().expect("migrated profile save");
    let upgraded = fs::read_to_string(&legacy_path).unwrap();
    assert!(upgraded.contains("version = 1"));
    assert!(upgraded.contains("future_legacy_extension"));
    assert_eq!(load_from_path(&legacy_path).status(), LoadStatus::Loaded);
    assert_eq!(load_from_path(&legacy_path).settings, migrated.settings);

    let future_path = scratch.path("future/rustpad/settings.toml");
    let future_source = "version = 7\nfuture_root = \"keep\"\n[editor]\ntab_size = 3\n";
    fs::write(&future_path, future_source).unwrap();
    let mut future = load_from_path(&future_path);
    assert_eq!(future.status(), LoadStatus::NewerVersion);
    assert_eq!(future.settings.version, 7);
    future.save().expect("future-compatible save");
    let future_saved = fs::read_to_string(&future_path).unwrap();
    assert!(future_saved.contains("version = 7"));
    assert!(future_saved.contains("future_root = \"keep\""));
    assert!(future_saved.contains("tab_size = 3"));

    // A partially migrated profile keeps the base toolbar usable and leaves
    // unspecified shortcuts on their registry defaults.
    let partial = Settings::parse(
        "version = 1\n[appearance]\ntheme = \"light\"\n[keyboard.shortcuts]\nsave = \"\"\n",
    );
    assert_eq!(partial.status(), LoadStatus::Loaded);
    assert_eq!(
        partial.settings.appearance.toolbar_actions,
        Settings::default().appearance.toolbar_actions
    );
    assert_eq!(
        partial.settings.keyboard.shortcut_override("save"),
        Some("")
    );
    assert_eq!(partial.settings.keyboard.shortcut_override("open"), None);

    // An invalid value falls back to the documented default while keeping the
    // rest of the profile usable; an invalid file itself stays byte-identical
    // until the user deliberately saves a repair.
    let recovered =
        Settings::parse("version = 1\n[appearance]\ntheme = \"dark\"\nfont_size = 999\n");
    assert_eq!(recovered.status(), LoadStatus::Recovered);
    assert_eq!(recovered.settings.appearance.theme, Theme::Dark);
    assert_eq!(recovered.settings.appearance.font_size, DEFAULT_FONT_SIZE);
    assert!(recovered
        .diagnostics
        .iter()
        .any(|diagnostic| diagnostic.key.as_deref() == Some("appearance.font_size")));

    let broken_path = scratch.path("broken/rustpad/settings.toml");
    let broken = b"version = 1\n[appearance\ntheme = \"dark\"\n";
    fs::write(&broken_path, broken).unwrap();
    let mut repaired = load_from_path(&broken_path);
    assert_eq!(repaired.status(), LoadStatus::InvalidSyntax);
    assert!(repaired.needs_repair());
    assert_eq!(fs::read(&broken_path).unwrap(), broken);
    repaired.settings.appearance.theme = Theme::Dark;
    repaired.save().expect("deliberate repair save");
    let repaired_loaded = load_from_path(&broken_path);
    assert_eq!(repaired_loaded.status(), LoadStatus::Loaded);
    assert_eq!(repaired_loaded.settings.appearance.theme, Theme::Dark);
    assert_no_temporary_files(&scratch.0);
}

// ---------------------------------------------------------------------------
// Keyboard-only navigation and reversible shortcut previews
// ---------------------------------------------------------------------------

#[test]
fn t102_keyboard_only_navigation_shortcuts_and_reversible_preview() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("keyboard");
        let path = scratch.path("keyboard.txt");
        fs::write(&path, "birinci\nikinci\n").unwrap();

        let window = gtk::Window::new();
        let shell = Shell::new(&window);
        install_wiring(&shell);
        let store = Rc::new(MemoryKeymapStore::new());
        let store_port: Rc<dyn KeymapStore> = store.clone();
        let keymap_ui: Rc<KeymapUi> = keymap::install(&shell, Some(store_port));
        shell.present();
        pump();

        // Every registry action is reachable from a menu item, a toolbar
        // button and/or the shortcut controller; the default base bindings are
        // all present, unique, and the fresh profile has no overrides.
        let mut menu_actions = Vec::new();
        collect_menu_actions(
            shell.menu_model().upcast_ref::<gio::MenuModel>(),
            &mut menu_actions,
        );
        assert!(!menu_actions.is_empty());
        for action in &menu_actions {
            let Some(name) = action.strip_prefix("win.") else {
                panic!("unexpected non-window menu action: {action}");
            };
            assert!(
                shell.actions().lookup_action(name).is_some(),
                "menu action {action} has no registered GAction"
            );
        }
        let menu_set: HashSet<String> = menu_actions.into_iter().collect();
        let shell_accels = shell.registry().shell_accelerators();
        let mut triggers = HashSet::new();
        for (action, accel) in shell_accels {
            assert!(
                has_shortcut(&shell, accel),
                "default shortcut {accel} for {action} must be registered"
            );
            let shortcut = shortcut_for(&shell, accel).unwrap();
            let trigger = shortcut.trigger().unwrap().to_str().to_string();
            assert!(
                triggers.insert(trigger.clone()),
                "duplicate default shortcut trigger {trigger} for {action}"
            );
            assert!(
                shell.actions().lookup_action(action).is_some(),
                "shortcut action {action} has no GAction"
            );
        }
        for spec in shell.registry().specs() {
            assert!(shell.actions().lookup_action(spec.action).is_some());
            assert!(
                menu_set.contains(&spec.detailed_action()),
                "registry action {} is missing from the menu",
                spec.action
            );
        }
        for action in ["new-tab", "open", "save", "pretty-print", "validate"] {
            assert!(
                toolbar_has_action(&shell, action),
                "base toolbar action {action} must remain usable on a fresh profile"
            );
        }

        // Keyboard-only new tab, find, navigation and cancel: Ctrl+N -> Ctrl+F
        // -> type query -> Enter -> Escape returns to the editor. No pointer
        // interaction is used.
        assert!(press(&shell, "<Control>n"));
        pump();
        assert_eq!(shell.tabs().len(), 2);
        let tab = shell.current().unwrap();
        assert!(tab.engine().view().is_focus());
        type_text(&tab, "İstanbul ışık\nikinci satır\n");
        assert_eq!(tab.engine().text(), "İstanbul ışık\nikinci satır\n");

        let buffer = tab.engine().buffer();
        buffer.place_cursor(&buffer.start_iter());
        assert!(press(&shell, "<Control>f"));
        pump();
        let search = shell.search().expect("search wiring installed");
        let dialog = search.dialog().clone();
        assert!(dialog.widget().is_visible());
        assert_eq!(dialog.focused_field(), Field::Query);
        dialog
            .scope_dropdown()
            .set_selected(ScopeKind::Document.index() as u32);
        dialog.query_entry().set_text("ikinci");
        assert!(dialog.press(Key::Enter, Mods::NONE));
        pump();
        let text = tab.engine().text();
        let hit = text.find("ikinci").unwrap();
        assert_eq!(tab.engine().selection(), Some(hit..hit + "ikinci".len()));
        assert!(dialog.press(Key::Escape, Mods::NONE));
        pump();
        assert!(!dialog.widget().is_visible());
        assert!(tab.engine().view().is_focus());

        // Previewing a shortcut override is reversible and never writes the
        // committed model or settings store.
        let preview = keymap_ui
            .snapshot()
            .preview_rebind("save", "Ctrl+Shift+K")
            .expect("valid preview binding");
        keymap_ui.preview(&preview);
        assert!(has_shortcut(&shell, "<Control><Shift>k"));
        assert!(!has_shortcut(&shell, "<Control>s"));
        assert_eq!(keymap_ui.binding("save").as_deref(), Some("<Control>s"));
        assert!(store.entries().is_empty());
        keymap_ui.revert_preview();
        assert!(has_shortcut(&shell, "<Control>s"));
        assert!(!has_shortcut(&shell, "<Control><Shift>k"));

        // Commit a rebind, use it through the real shortcut path to save, then
        // clear it: the action stays reachable from the menu/toolbar.
        let open_tab = shell.open_path(&path).unwrap();
        shell.show_tab(&open_tab);
        pump();
        append_text(&open_tab, "klavyeden kayıt\n");
        let change = keymap_ui
            .rebind("save", "Ctrl+Shift+K")
            .expect("rebind save");
        assert!(change.changed);
        assert!(has_shortcut(&shell, "<Control><Shift>k"));
        assert!(!has_shortcut(&shell, "<Control>s"));
        assert_eq!(store.stored("save").as_deref(), Some("<Control><Shift>k"));
        assert!(press(&shell, "<Control><Shift>k"));
        pump();
        assert!(!open_tab.is_dirty());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "birinci\nikinci\nklavyeden kayıt\n"
        );

        // Desktop-reserved chords are rejected with a visible explanation and
        // leave the current binding untouched.
        let rejected = keymap_ui.rebind("open", "Ctrl+Alt+T").unwrap_err();
        assert!(rejected.to_string().contains("reserved by the desktop"));
        assert!(keymap_ui.binding("open").as_deref() == Some("<Control>o"));
        assert!(has_shortcut(&shell, "<Control>o"));

        keymap_ui.clear("save").expect("clear save shortcut");
        assert!(!has_shortcut(&shell, "<Control><Shift>k"));
        assert_eq!(store.stored("save").as_deref(), Some(""));
        assert!(menu_set.contains("win.save"));
        assert!(toolbar_has_action(&shell, "save"));
        assert!(shell.window().activate_action("win.save", None).is_ok());
        keymap_ui.reset("save").expect("restore default shortcut");
        assert!(has_shortcut(&shell, "<Control>s"));
        assert!(store.entries().is_empty());

        window.destroy();
    });
}

// ---------------------------------------------------------------------------
// Scaling: zoom, wrap, theme contrast and font preferences
// ---------------------------------------------------------------------------

#[test]
fn t102_scaling_zoom_wrap_theme_and_font_preferences() {
    gtk_thread::run(|| {
        let window = gtk::Window::new();
        let shell = Shell::new(&window);
        install_wiring(&shell);
        shell.present();
        pump();

        let first = shell.current().unwrap();
        first.engine().load("birinci sekme\nikinci satır\n");
        first.engine().select(0.."birinci".len()).unwrap();
        let first_text = first.engine().text();
        let first_version = first.engine().version();
        let first_selection = first.engine().selection();

        let second = shell.new_tab();
        second.engine().load("ikinci sekme içeriği\n");
        second.engine().select(0.."ikinci".len()).unwrap();
        shell.show_tab(&second);
        pump();
        let second_text = second.engine().text();
        let second_version = second.engine().version();
        let second_selection = second.engine().selection();

        // Ctrl++ / Ctrl+- / Ctrl+0 scale only the active view, snap to the
        // supported levels, clamp at both ends, and never edit or dirty text.
        assert_eq!(display::zoom_level(first.engine().view()), 100);
        assert_eq!(display::zoom_level(second.engine().view()), 100);
        assert!(press(&shell, "<Control>plus"));
        pump();
        assert_eq!(display::zoom_level(second.engine().view()), 110);
        assert_eq!(display::zoom_level(first.engine().view()), 100);
        assert!(press(&shell, "<Control>minus"));
        assert_eq!(display::zoom_level(second.engine().view()), 100);
        assert!(press(&shell, "<Control>minus"));
        assert_eq!(display::zoom_level(second.engine().view()), 90);
        assert!(press(&shell, "<Control>0"));
        assert_eq!(display::zoom_level(second.engine().view()), 100);
        for _ in 0..20 {
            window.activate_action("win.zoom-in", None).unwrap();
        }
        assert_eq!(display::zoom_level(second.engine().view()), 300);
        for _ in 0..20 {
            window.activate_action("win.zoom-out", None).unwrap();
        }
        assert_eq!(display::zoom_level(second.engine().view()), 50);
        assert!(press(&shell, "<Control>0"));
        assert_eq!(display::zoom_level(second.engine().view()), 100);

        // Word wrap is per view and visual-only.
        assert!(!display::wrap_enabled(second.engine().view()));
        assert!(!display::wrap_enabled(first.engine().view()));
        window.activate_action("win.wrap", None).unwrap();
        pump();
        assert!(display::wrap_enabled(second.engine().view()));
        assert!(!display::wrap_enabled(first.engine().view()));
        window.activate_action("win.wrap", None).unwrap();
        assert!(!display::wrap_enabled(second.engine().view()));

        // Theme switching applies to every open tab and preserves text,
        // selection and revision (no accidental edit or undo boundary).
        let ctrl = shell
            .theme_controller()
            .expect("theme controller installed");
        window.activate_action("win.theme-light", None).unwrap();
        pump();
        assert_eq!(ctrl.mode(), ThemeMode::Light);
        let light_scheme = second.engine().buffer().style_scheme();
        window.activate_action("win.theme-dark", None).unwrap();
        pump();
        assert_eq!(ctrl.mode(), ThemeMode::Dark);
        let dark_scheme = second.engine().buffer().style_scheme();
        if let (Some(light), Some(dark)) = (light_scheme, dark_scheme) {
            assert_ne!(light.id(), dark.id(), "light and dark schemes must differ");
        }
        let preview = ctrl.preview(ThemeMode::Light);
        assert!(
            preview.style_scheme().is_some(),
            "theme preview must render with a real style scheme"
        );
        assert_eq!(ctrl.mode(), ThemeMode::Dark, "preview is not applied");
        assert_eq!(first.engine().text(), first_text);
        assert_eq!(first.engine().selection(), first_selection);
        assert_eq!(first.engine().version(), first_version);
        assert_eq!(second.engine().text(), second_text);
        assert_eq!(second.engine().selection(), second_selection);
        assert_eq!(second.engine().version(), second_version);
        assert!(!first.engine().buffer().is_modified());
        assert!(!second.engine().buffer().is_modified());

        // Font scaling preference bounds: valid sizes persist; out-of-range
        // values fall back to the documented default without losing the theme.
        let scratch = Scratch::new("scaling-settings");
        let settings_path = scratch.path("rustpad/settings.toml");
        let settings = Settings {
            appearance: rustpad_settings::config::AppearanceSettings {
                theme: Theme::Dark,
                font_size: 20,
                ..Default::default()
            },
            ..Settings::default()
        };
        settings.save_to(&settings_path).unwrap();
        assert_eq!(
            load_from_path(&settings_path).settings.appearance.font_size,
            20
        );
        let recovered =
            Settings::parse("version = 1\n[appearance]\ntheme = \"dark\"\nfont_size = 200\n");
        assert_eq!(recovered.status(), LoadStatus::Recovered);
        assert_eq!(recovered.settings.appearance.theme, Theme::Dark);
        assert_eq!(recovered.settings.appearance.font_size, DEFAULT_FONT_SIZE);

        window.destroy();
    });
}

// ---------------------------------------------------------------------------
// Turkish input, Unicode-aware search and mixed encodings
// ---------------------------------------------------------------------------

#[test]
fn t102_turkish_input_search_and_mixed_encodings() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("turkish-mixed");
        let turkish_path = scratch.path("İstanbul notları.txt");
        let utf8_text = "İstanbul ışık\r\nğüşıöç\r\n";
        let utf8_bytes = TextEncoding::Utf8Bom.encode_checked(utf8_text).unwrap();
        fs::write(&turkish_path, &utf8_bytes).unwrap();
        let second_path = scratch.path("ikinci dosya.txt");
        fs::write(&second_path, "ikinci satır\n").unwrap();
        let missing_path = scratch.path("eksik dosya.txt");

        let (window, shell) = new_shell();

        // Normal multi-file launch entry with spaces, Turkish file names and
        // one missing file: the good files open and the failure is reported.
        let failures = open_into(
            &shell,
            &[
                gio::File::for_path(&turkish_path),
                gio::File::for_path(&second_path),
                gio::File::for_path(&missing_path),
            ],
        );
        pump();
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert!(failures[0].contains("eksik dosya.txt"));
        assert_eq!(shell.tabs().len(), 2);
        assert!(shell.status_label().text().contains("eksik dosya.txt"));
        let turkish_tab = tab_with_path(&shell, &turkish_path).expect("Turkish file opened");
        assert_eq!(turkish_tab.engine().text(), utf8_text);
        let second_tab = tab_with_path(&shell, &second_path).expect("second file opened");
        assert_eq!(second_tab.engine().text(), "ikinci satır\n");

        // UTF-8 BOM + CRLF survives an edit and save byte for byte.
        append_text(&turkish_tab, "yeni satır\r\n");
        let edited_utf8 = format!("{utf8_text}yeni satır\r\n");
        assert!(shell.save_tab(&turkish_tab, None));
        let saved_utf8 = fs::read(&turkish_path).unwrap();
        assert_eq!(
            saved_utf8,
            TextEncoding::Utf8Bom.encode_checked(&edited_utf8).unwrap()
        );
        assert!(saved_utf8.starts_with(&[0xEF, 0xBB, 0xBF]));
        assert!(saved_utf8.windows(2).any(|pair| pair == b"\r\n"));

        // Explicit Windows-1254 open, edit and save stay byte-exact; opening
        // the same BOM-less bytes with auto-detection is refused.
        let cp_text = "Türkçe İzmir ışık\nğüşıöç\n";
        let cp_path = scratch.path("türkçe cp1254.txt");
        let cp_bytes = TextEncoding::Windows1254.encode_checked(cp_text).unwrap();
        fs::write(&cp_path, &cp_bytes).unwrap();
        assert!(
            shell.open_path(&cp_path).is_err(),
            "BOM-less Windows-1254 must not silently open as UTF-8"
        );
        let cp_tab = shell
            .open_path_with_encoding(&cp_path, Some(TextEncoding::Windows1254))
            .expect("explicit Windows-1254 open");
        assert_eq!(cp_tab.engine().text(), cp_text);
        append_text(&cp_tab, "yeni satır\n");
        let cp_edited = format!("{cp_text}yeni satır\n");
        assert!(shell.save_tab(&cp_tab, None));
        assert_eq!(
            fs::read(&cp_path).unwrap(),
            TextEncoding::Windows1254
                .encode_checked(&cp_edited)
                .unwrap()
        );

        // UTF-16 LE BOM auto-detects and preserves raw zero bytes on save.
        let utf16_text = "Merhaba İstanbul\r\n";
        let utf16_path = scratch.path("utf16le.txt");
        fs::write(
            &utf16_path,
            TextEncoding::Utf16LeBom.encode_checked(utf16_text).unwrap(),
        )
        .unwrap();
        let utf16_tab = shell.open_path(&utf16_path).unwrap();
        assert_eq!(utf16_tab.engine().text(), utf16_text);
        append_text(&utf16_tab, "ek satır\r\n");
        let utf16_edited = format!("{utf16_text}ek satır\r\n");
        assert!(shell.save_tab(&utf16_tab, None));
        assert_eq!(
            fs::read(&utf16_path).unwrap(),
            TextEncoding::Utf16LeBom
                .encode_checked(&utf16_edited)
                .unwrap()
        );

        // Mixed line endings remain untouched as data while editing.
        let mixed_text = "a\r\nb\nc\rd";
        let mixed_path = scratch.path("mixed endings.txt");
        fs::write(&mixed_path, mixed_text).unwrap();
        let mixed_tab = shell.open_path(&mixed_path).unwrap();
        assert_eq!(mixed_tab.engine().text(), mixed_text);
        append_text(&mixed_tab, "e\r\n");
        assert!(shell.save_tab(&mixed_tab, None));
        assert_eq!(
            fs::read(&mixed_path).unwrap(),
            format!("{mixed_text}e\r\n").as_bytes()
        );

        // Unrepresentable characters refuse the conversion without writing,
        // editing, or changing the save encoding.
        let emoji_path = scratch.path("emoji.txt");
        let emoji_text = "Türkçe 😀\n";
        fs::write(&emoji_path, emoji_text).unwrap();
        let emoji_before = fs::read(&emoji_path).unwrap();
        let emoji_tab = shell.open_path(&emoji_path).unwrap();
        shell.show_tab(&emoji_tab);
        pump();
        let encoding_before = emoji_tab.document_encoding();
        window
            .activate_action("win.convert-encoding", Some(&"windows-1254".to_variant()))
            .unwrap();
        pump();
        assert!(shell.status_label().has_css_class("error"));
        assert_eq!(emoji_tab.engine().text(), emoji_text);
        assert_eq!(emoji_tab.document_encoding(), encoding_before);
        assert!(!emoji_tab.is_dirty());
        assert_eq!(fs::read(&emoji_path).unwrap(), emoji_before);

        // Turkish keyboard input commit plus Unicode-aware search: dotted İ
        // and dotless ı match only themselves, I/i fold together, and Replace
        // All is one undo step.
        let search_tab = shell.new_tab();
        shell.show_tab(&search_tab);
        pump();
        let search_text = "İstanbul'da ışık\nIŞIK\nİzmir\nizmir\n";
        type_text(&search_tab, search_text);
        assert_eq!(search_tab.engine().text(), search_text);
        assert!(search_tab.engine().view().is_focus());
        let search_buffer = search_tab.engine().buffer();
        search_buffer.place_cursor(&search_buffer.start_iter());

        assert!(press(&shell, "<Control>f"));
        pump();
        let search = shell.search().expect("search wiring installed");
        let dialog = search.dialog().clone();
        assert!(dialog.widget().is_visible());
        assert_eq!(dialog.focused_field(), Field::Query);
        dialog
            .scope_dropdown()
            .set_selected(ScopeKind::Document.index() as u32);

        let istanbul = search_text.find("İstanbul").unwrap();
        dialog.query_entry().set_text("İstanbul");
        dialog.action_button(FindAction::FindNext).emit_clicked();
        pump();
        assert_eq!(
            search_tab.engine().selection(),
            Some(istanbul..istanbul + "İstanbul".len())
        );

        dialog.query_entry().set_text("istanbul");
        dialog.action_button(FindAction::FindNext).emit_clicked();
        pump();
        assert_eq!(dialog.status_label().text().to_string(), "No matches");

        let isik = search_text.find("ışık").unwrap();
        dialog.query_entry().set_text("ışık");
        dialog.action_button(FindAction::FindNext).emit_clicked();
        pump();
        assert_eq!(
            search_tab.engine().selection(),
            Some(isik..isik + "ışık".len())
        );
        assert_eq!(
            &search_tab.engine().text()[isik..isik + "ışık".len()],
            "ışık"
        );

        dialog.replace_entry().set_text("güneş");
        dialog.action_button(FindAction::ReplaceAll).emit_clicked();
        pump();
        let replaced = search_text.replacen("ışık", "güneş", 1);
        assert_eq!(search_tab.engine().text(), replaced);

        assert!(dialog.press(Key::Escape, Mods::NONE));
        pump();
        assert!(!dialog.widget().is_visible());
        assert!(search_tab.engine().view().is_focus());

        window.activate_action("win.undo", None).unwrap();
        assert_eq!(search_tab.engine().text(), search_text);

        window.destroy();
    });
}

// ---------------------------------------------------------------------------
// Recovery, conflicts and restart
// ---------------------------------------------------------------------------

#[test]
fn t102_recovery_restart_restores_drafts_and_discard_removes_them() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("recovery");
        let profile = scratch.path("profile");
        let named_path = scratch.path("notlar.json");
        let base = "{\"durum\":\"başlangıç\"}\n";
        fs::write(&named_path, base).unwrap();
        let expected_named = "{\"durum\":\"başlangıç\"}\n{\"durum\":\"kaydedilmemiş ğüşıöç\"}\n";
        let expected_untitled = "Scratch İzmir 🦀\n";
        let cursor = expected_named.find("ğüşıöç").unwrap();

        {
            let (window, shell) = live_shell(&profile);
            wait_for_live_session(&shell);
            let runtime = shell.session().expect("session runtime attached");
            let named = shell.open_path(&named_path).unwrap();
            append_text(&named, "{\"durum\":\"kaydedilmemiş ğüşıöç\"}\n");
            assert_eq!(named.engine().text(), expected_named);
            named.set_cursor_byte(cursor);
            assert!(named.set_language_override(Some(Language::Json)));

            let untitled = shell.new_tab();
            append_text(&untitled, expected_untitled);
            assert_eq!(untitled.path(), None);
            assert!(untitled.is_dirty());

            runtime.submit_journal(&named);
            runtime.submit_journal(&untitled);
            runtime.flush(shell.tabs()).unwrap();
            let recovery = runtime.journal().recover().unwrap();
            assert_eq!(recovery.drafts.len(), 2);
            assert_eq!(fs::read_to_string(&named_path).unwrap(), base);

            drop(runtime);
            drop(untitled);
            drop(named);
            window.destroy();
            drop(shell);
            drop(window);
            pump();
        }

        // Restart with the same existing profile: both dirty drafts return,
        // the file on disk is still untouched, and the journal keeps both
        // records until a deliberate save or discard.
        let (window, shell) = live_shell(&profile);
        wait_for_live_session(&shell);
        wait_until("restored dirty drafts", || {
            shell.tabs().tabs().iter().any(|tab| {
                tab.path().as_deref() == Some(named_path.as_path())
                    && tab.engine().text() == expected_named
            }) && shell
                .tabs()
                .tabs()
                .iter()
                .any(|tab| tab.path().is_none() && tab.engine().text() == expected_untitled)
        });
        pump();
        let runtime = shell.session().expect("session runtime reattached");
        let named = tab_with_path(&shell, &named_path).expect("named draft restored");
        assert!(named.is_dirty());
        assert_eq!(named.engine().text(), expected_named);
        assert_eq!(named.cursor_byte(), cursor);
        assert_eq!(named.engine().language(), Some(Language::Json));
        let untitled = shell
            .tabs()
            .tabs()
            .into_iter()
            .find(|tab| tab.path().is_none() && tab.engine().text() == expected_untitled)
            .expect("untitled draft restored");
        assert!(untitled.is_dirty());
        assert_eq!(
            runtime.journal().recover().unwrap().drafts.len(),
            2,
            "restoring keeps recovery records until save/discard"
        );
        assert_eq!(fs::read_to_string(&named_path).unwrap(), base);

        // Saving the named draft writes exactly the recovered text and retires
        // its journal record, leaving only the untitled draft.
        assert!(shell.save_tab(&named, None));
        assert!(!named.is_dirty());
        assert_eq!(fs::read_to_string(&named_path).unwrap(), expected_named);
        runtime.flush(shell.tabs()).unwrap();
        let remaining = runtime.journal().recover().unwrap();
        assert_eq!(remaining.drafts.len(), 1);
        assert_eq!(remaining.drafts[0].snapshot.text, expected_untitled);

        // Closing the recovered dirty untitled tab asks; choosing Discard is
        // the deliberate action that removes its journal record.
        shell.show_tab(&untitled);
        pump();
        shell.close_current();
        pump();
        assert!(shell.has_save_prompt());
        assert!(
            respond_to_visible_prompt(gtk::ResponseType::Reject),
            "Discard button in the save prompt"
        );
        pump();
        assert!(shell.tabs().tab(untitled.id()).is_none());
        runtime.flush(shell.tabs()).unwrap();
        let final_recovery = runtime.journal().recover().unwrap();
        assert!(final_recovery.drafts.is_empty());
        assert_eq!(fs::read_to_string(&named_path).unwrap(), expected_named);
        assert_no_temporary_files(&scratch.0);

        window.destroy();
    });
}

// ---------------------------------------------------------------------------
// Disk failures, visible errors and retry paths
// ---------------------------------------------------------------------------

#[test]
fn t102_disk_failures_preserve_documents_and_surface_errors() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("disk-failure");
        let profile = scratch.path("profile");
        let (window, shell) = live_shell(&profile);
        wait_for_live_session(&shell);
        let runtime = shell.session().expect("session runtime attached");

        let path = scratch.path("protected.txt");
        fs::write(&path, "base\n").unwrap();
        let tab = shell.open_path(&path).unwrap();
        append_text(&tab, "confirmed edit\n");
        runtime.submit_journal(&tab);
        runtime.flush(shell.tabs()).unwrap();
        let durable = "base\nconfirmed edit\n";
        let recovery = runtime.journal().recover().unwrap();
        assert_eq!(recovery.drafts.len(), 1);
        assert_eq!(recovery.drafts[0].snapshot.text, durable);

        // Simulated disk-full journal write: the last confirmed snapshot
        // survives, the new revision is reported as unprotected, and the
        // user's file is never modified by journal failures.
        runtime.journal().set_write_fault(Some(WriteFault {
            after_bytes: 4,
            disk_full: true,
            times: 1,
        }));
        append_text(&tab, "newer not durable\n");
        let live_text = tab.engine().text();
        runtime.submit_journal(&tab);
        runtime.flush(shell.tabs()).unwrap();
        assert!(
            runtime.last_error().is_some_and(|message| {
                message.contains("protect") || message.contains("disk is full")
            }),
            "last_error: {:?}",
            runtime.last_error()
        );
        assert!(matches!(
            runtime.journal_status(),
            JournalStatus::DiskFull { .. }
        ));
        let recovery = runtime.journal().recover().unwrap();
        assert_eq!(recovery.drafts.len(), 1);
        assert_eq!(recovery.drafts[0].snapshot.text, durable);
        assert_eq!(fs::read_to_string(&path).unwrap(), "base\n");
        assert_no_temporary_files(&scratch.0);
        assert_eq!(
            runtime.unprotected_tabs(shell.tabs()).len(),
            1,
            "the newer edit must be known to be unprotected"
        );

        // Closing while edits cannot be protected shows the save prompt
        // instead of silently losing the buffer.
        runtime.journal().set_write_fault(Some(WriteFault {
            after_bytes: 0,
            disk_full: false,
            times: 1_000,
        }));
        window.close();
        pump();
        assert!(shell.has_save_prompt());
        assert!(window.is_visible());
        assert_eq!(tab.engine().text(), live_text);
        assert!(respond_to_visible_prompt(gtk::ResponseType::Cancel));
        pump();
        assert!(window.is_visible());
        assert_eq!(tab.engine().text(), live_text);
        assert_eq!(fs::read_to_string(&path).unwrap(), "base\n");

        // Clearing the fault and retrying records the newest revision again.
        runtime.journal().set_write_fault(None);
        runtime.flush(shell.tabs()).unwrap();
        assert!(runtime.unprotected_tabs(shell.tabs()).is_empty());
        let recovery = runtime.journal().recover().unwrap();
        assert_eq!(recovery.drafts[0].snapshot.text, live_text);
        assert!(runtime.journal_status().user_message().is_none());

        // A save failure caused by the target becoming a directory leaves the
        // buffer dirty and the path unchanged; once the directory is removed
        // the same Save retry recreates the file with the buffered text.
        let write_failure = scratch.path("write-failure.txt");
        fs::write(&write_failure, "disk original\n").unwrap();
        let save_tab = shell.open_path(&write_failure).unwrap();
        append_text(&save_tab, "buffer update\n");
        assert!(save_tab.is_dirty());
        fs::remove_file(&write_failure).unwrap();
        fs::create_dir(&write_failure).unwrap();
        assert!(!shell.save_tab(&save_tab, None));
        assert!(shell.status_label().has_css_class("error"));
        let status = shell.status_label().text().to_string();
        assert!(status.contains("Could not save"), "status: {status}");
        assert!(save_tab.is_dirty());
        assert_eq!(save_tab.engine().text(), "disk original\nbuffer update\n");
        assert!(write_failure.is_dir(), "failed save left target untouched");
        // Opening the tab schedules an independent atomic workspace write.
        // Check for abandoned files after that writer has finished.
        runtime.flush_state(shell.tabs()).unwrap();
        assert_no_temporary_files(&scratch.0);

        fs::remove_dir(&write_failure).unwrap();
        assert!(
            shell.save_tab(&save_tab, None),
            "retry after failure: {}",
            shell.status_label().text()
        );
        assert!(!save_tab.is_dirty());
        assert_eq!(
            fs::read_to_string(&write_failure).unwrap(),
            "disk original\nbuffer update\n"
        );
        runtime.flush_state(shell.tabs()).unwrap();
        assert_no_temporary_files(&scratch.0);

        window.destroy();
    });
}

// ---------------------------------------------------------------------------
// Cancellation: background open and macro replay
// ---------------------------------------------------------------------------

#[test]
fn t102_cancellation_async_open_and_macro_replay() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("cancellation");
        let slow = scratch.path("slow-zero.bin");
        {
            let file = fs::File::create(&slow).unwrap();
            file.set_len(4 * 1024 * 1024).unwrap();
        }
        let good = scratch.path("after-cancel.txt");
        fs::write(&good, b"after cancel\r\n\xC4\xB0zmir").unwrap();

        let policy = PerformancePolicy {
            async_open: rustpad_storage::async_open::AsyncOpenLimits {
                chunk_bytes: 1,
                progress_step_bytes: 1,
                progress_capacity: 8,
                ..rustpad_storage::async_open::AsyncOpenLimits::default()
            },
            large_file_bytes: 8 * 1024 * 1024,
            large_view_bytes: 8 * 1024 * 1024,
            search_max_file_bytes: 1024 * 1024,
            ..PerformancePolicy::default()
        };
        let window = gtk::Window::new();
        let shell = Shell::new(&window);
        let performance = install_performance_with(&shell, policy);
        install_wiring(&shell);
        shell.present();
        pump();

        let sentinel = shell.current().unwrap();
        sentinel.engine().load("keep me");
        pump();
        let cancelled = shell.open_path_async(&slow).unwrap();
        let cancelled_id = cancelled.id();
        assert_ne!(cancelled_id, sentinel.id());
        wait_until("cancel button enabled for background open", || {
            performance.jobs_ui().cancel_button().is_sensitive()
        });
        performance.jobs_ui().cancel_button().emit_clicked();
        wait_until("cancelled async open drained", || {
            !performance.jobs_ui().is_active()
                && performance.async_open_service().stats().workers == 0
                && performance.async_open_service().stats().ready_results == 0
                && shell.tabs().tab(cancelled_id).is_none()
        });
        pump();
        assert!(
            performance.async_open_service().stats().counters.cancelled >= 1,
            "cancellation must be counted"
        );
        assert!(!performance.jobs_ui().progress_bar().is_visible());
        assert_eq!(performance.jobs_ui().progress_bar().fraction(), 0.0);
        assert_eq!(
            shell.tabs().tab(sentinel.id()).unwrap().engine().text(),
            "keep me"
        );
        assert!(shell
            .status_label()
            .text()
            .contains("Cancelled background work"));

        // Work continues normally after a cancellation: a subsequent open
        // installs its exact decoded text.
        let good_tab = shell.open_path(&good).unwrap();
        pump();
        assert_eq!(good_tab.engine().text(), "after cancel\r\nİzmir");
        assert!(!good_tab.is_dirty());
        assert!(!good_tab.is_large_file_mode());
        assert!(good_tab.engine().view().is_editable());

        // Macro replay: two commands produce one undo unit; read-only and
        // wrong-document guards refuse without editing; cancellation before
        // start changes nothing and cancellation after one run keeps exactly
        // that run undoable.
        let engine = SourceEngine::new();
        assert!(engine.set_language(Some(Language::Json)));
        let original = "{ \"a\" :  [1,2] }";
        engine.load(original);
        let macro_ = Macro::new(
            "minify-and-format",
            vec![MacroCommand::Minify, MacroCommand::PrettyPrint],
        )
        .unwrap();
        let mut resolver = |language: Option<Language>| -> Option<&'static dyn Formatter> {
            language.and_then(rustpad_tools::formatter_for)
        };
        let outcome = macro_.replay_simple(&engine, &mut resolver, 1).unwrap();
        assert!(outcome.text_changed);
        let formatted = engine.text();
        assert_ne!(formatted, original);
        assert!(engine.undo(), "one undo reverses both macro steps");
        assert_eq!(engine.text(), original);
        assert!(!engine.undo(), "macro replay is exactly one undo unit");

        engine.load(original);
        let read_only = DocumentGuard::read_only(engine.version().document);
        assert_eq!(
            macro_.replay(
                &engine,
                &mut resolver,
                &read_only,
                &NoCancellation,
                ReplayOptions::new(1),
            ),
            Err(MacroError::ReadOnly)
        );
        assert_eq!(engine.text(), original);
        assert!(!engine.buffer().can_undo());

        engine.load(original);
        let wrong_document = DocumentGuard::writable(DocumentId::fresh());
        assert!(matches!(
            macro_.replay(
                &engine,
                &mut resolver,
                &wrong_document,
                &NoCancellation,
                ReplayOptions::new(1),
            ),
            Err(MacroError::WrongDocument { .. })
        ));
        assert_eq!(engine.text(), original);
        assert!(!engine.buffer().can_undo());

        let cancelled_flag = Cancellation::default();
        cancelled_flag.cancel();
        assert_eq!(
            macro_.replay(
                &engine,
                &mut resolver,
                &AllowReplay,
                &cancelled_flag,
                ReplayOptions::new(1),
            ),
            Err(MacroError::Cancelled {
                completed_runs: 0,
                repetitions: 1,
            })
        );
        assert_eq!(engine.text(), original);
        assert!(!engine.buffer().can_undo());

        let control = CancelAfterFirstRun(Cell::new(false));
        assert_eq!(
            macro_.replay(
                &engine,
                &mut resolver,
                &AllowReplay,
                &control,
                ReplayOptions::new(3),
            ),
            Err(MacroError::Cancelled {
                completed_runs: 1,
                repetitions: 3,
            })
        );
        assert_eq!(engine.text(), formatted);
        assert!(engine.undo());
        assert_eq!(engine.text(), original);
        assert!(!engine.undo());

        window.destroy();
    });
}

// ---------------------------------------------------------------------------
// Prolonged use: repeated edits, save/undo/redo, tabs and restart
// ---------------------------------------------------------------------------

#[test]
fn t102_prolonged_use_keeps_state_durable_and_bounded() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("prolonged");
        let profile = scratch.path("profile");
        let file = scratch.path("uzun.json");
        fs::write(&file, "{\"başlangıç\":true}").unwrap();
        let mut expected = String::from("{\"başlangıç\":true}");

        let (window, shell) = live_shell(&profile);
        wait_for_live_session(&shell);
        let runtime = shell.session().expect("session runtime attached");
        let tab = shell.open_path(&file).unwrap();

        for index in 0..40 {
            let addition = format!("\n{{\"satır\":{index},\"tr\":\"ğüşıöç İstanbul\"}}");
            append_text(&tab, &addition);
            expected.push_str(&addition);
            assert!(tab.is_dirty(), "edit {index} should dirty the tab");
            shell.save_current();
            assert!(!tab.is_dirty(), "save {index} should make the tab clean");
            assert_eq!(
                fs::read_to_string(&file).unwrap(),
                expected,
                "save {index} must write exact bytes"
            );

            // Undo/redo around each saved revision must not corrupt the next
            // save or leave partial bytes on disk.
            window.activate_action("win.undo", None).unwrap();
            assert_ne!(tab.engine().text(), expected);
            window.activate_action("win.redo", None).unwrap();
            assert_eq!(tab.engine().text(), expected);
            shell.save_current();
            assert_eq!(fs::read_to_string(&file).unwrap(), expected);
            if index % 8 == 0 {
                pump();
            }
        }

        // Repeated format/undo tab cycles release their tabs and leave no
        // stale recovery drafts or temporary files behind.
        for _ in 0..20 {
            let temp_tab = shell.new_tab();
            shell.show_tab(&temp_tab);
            pump();
            temp_tab.engine().load("[1,2]");
            window.activate_action("win.pretty-print", None).unwrap();
            assert_eq!(temp_tab.engine().text(), "[\n  1,\n  2\n]");
            window.activate_action("win.undo", None).unwrap();
            assert_eq!(temp_tab.engine().text(), "[1,2]");
            shell.tabs().close(temp_tab.id());
            pump();
        }
        assert_eq!(shell.tabs().len(), 1);

        let cursor = expected.find("İstanbul").unwrap() + "İstanbul".len();
        shell.show_tab(&tab);
        tab.set_cursor_byte(cursor);
        pump();
        runtime.flush(shell.tabs()).unwrap();
        runtime.flush_state(shell.tabs()).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), expected);
        assert!(
            runtime.journal().recover().unwrap().drafts.is_empty(),
            "saved prolonged-use work must not leave recovery drafts"
        );
        assert_no_temporary_files(&scratch.0);

        drop(runtime);
        drop(tab);
        window.destroy();
        drop(shell);
        drop(window);
        pump();

        // Restarting from the same profile restores the clean saved file with
        // its cursor and confirms there is no leftover dirty recovery draft.
        let (window2, shell2) = live_shell(&profile);
        wait_for_live_session(&shell2);
        wait_until("clean file restored after prolonged use", || {
            tab_with_path(&shell2, &file).is_some()
        });
        pump();
        let restored = tab_with_path(&shell2, &file).expect("saved tab restored");
        assert_eq!(restored.engine().text(), expected);
        assert!(!restored.is_dirty());
        assert_eq!(restored.cursor_byte(), cursor);
        let runtime2 = shell2.session().unwrap();
        runtime2.flush_state(shell2.tabs()).unwrap();
        let restored_drafts = runtime2.journal().recover().unwrap();
        assert!(restored_drafts.drafts.is_empty());
        assert_no_temporary_files(&scratch.0);

        window2.destroy();
    });
}
