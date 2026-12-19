// RustPad v1.0 live release suite (T103).
//
// These tests drive the real GTK shell, preferences wiring, extension host
// wiring, configured commands and the normal deferred startup path. Run under
// a virtual display with `--test-threads=1`, like the earlier release suites.

use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use gtk::gio;
use gtk::glib;
use gtk::glib::variant::ToVariant;
use gtk::prelude::*;
use sourceview5::prelude::{BufferExt, ViewExt};

use rustpad_app::appearance::ThemeMode;
use rustpad_app::extensions::{ExtensionInvocationOutcome, ExtensionWiring};
use rustpad_app::shell::{normalize_accel, Shell, Tab};
use rustpad_app::startup::start_window_at_with_settings;
use rustpad_app::wiring::core::install_wiring;
use rustpad_app::wiring::performance::{install_performance_with, PerformancePolicy};
use rustpad_app::wiring::preferences::{install_with_path, run_limits, PreferencesWiring};
use rustpad_editor::{gtk_thread, EditorEngine};
use rustpad_extensions::api::{ExtensionError, Timeout};
use rustpad_extensions::host::PluginHostConfig;
use rustpad_extensions::serde_json::Value;
use rustpad_search::Cancellation;
use rustpad_settings::config::{
    load_from_path, LoadStatus, Settings, Theme, UserCommand as SettingsUserCommand,
    SETTINGS_VERSION,
};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rustpad-t103-{tag}-{}-{}",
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
    for _ in 0..10 {
        while context.iteration(false) {}
        std::thread::sleep(Duration::from_millis(5));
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

fn press(shell: &Shell, accel: &str) -> bool {
    let Some(shortcut) = shortcut_for(shell, accel) else {
        return false;
    };
    shortcut
        .action()
        .unwrap()
        .activate(gtk::ShortcutActionFlags::empty(), shell.window(), None)
}

fn toolbar_actions(shell: &Shell) -> Vec<String> {
    let mut actions = Vec::new();
    let mut child = shell.toolbar().first_child();
    while let Some(widget) = child {
        child = widget.next_sibling();
        if let Some(button) = widget.downcast_ref::<gtk::Button>() {
            if let Some(action) = button.action_name() {
                if let Some(action) = action.to_string().strip_prefix("win.") {
                    actions.push(action.to_owned());
                }
            }
        }
    }
    actions
}

fn menu_has_action(model: &gio::MenuModel, wanted: &str) -> bool {
    find_menu_item(model, wanted, None).is_some()
}

fn find_menu_item(
    model: &gio::MenuModel,
    wanted: &str,
    target: Option<&str>,
) -> Option<(gio::MenuModel, i32)> {
    for index in 0..model.n_items() {
        if model
            .item_attribute_value(index, "action", None)
            .is_some_and(|value| value.str() == Some(wanted))
            && target.is_none_or(|wanted_target| {
                model
                    .item_attribute_value(index, "target", None)
                    .is_some_and(|value| value.str() == Some(wanted_target))
            })
        {
            return Some((model.clone(), index));
        }
        for link in ["submenu", "section"] {
            if let Some(item) = model
                .item_link(index, link)
                .and_then(|child| find_menu_item(&child, wanted, target))
            {
                return Some(item);
            }
        }
    }
    None
}

fn new_shell_with_settings(
    settings_path: &Path,
) -> (gtk::Window, Rc<Shell>, Rc<PreferencesWiring>) {
    let window = gtk::Window::new();
    let shell = Shell::new(&window);
    install_wiring(&shell);
    let wiring = install_with_path(&shell, settings_path);
    shell.present();
    pump();
    (window, shell, wiring)
}

fn append_text(tab: &Tab, text: &str) {
    let buffer = tab.engine().buffer();
    buffer.begin_user_action();
    buffer.insert(&mut buffer.end_iter(), text);
    buffer.end_user_action();
}

fn wait_for_user_report(
    wiring: &PreferencesWiring,
    id: &str,
) -> rustpad_app::wiring::preferences::UserCommandReport {
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        if !wiring.has_running_user_command() {
            if let Some(report) = wiring.last_user_command_report() {
                if report.id == id {
                    return report;
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for user command report {id}"
        );
        pump();
    }
}

fn wait_for_extension_report(
    wiring: &ExtensionWiring,
    command: &str,
) -> rustpad_app::extensions::ExtensionInvocationReport {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if !wiring.has_running_invocation() {
            if let Some(report) = wiring.last_invocation_report() {
                if report.command == command {
                    return report;
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for extension command {command}"
        );
        pump();
    }
}

fn existing_program(candidates: &[&str]) -> String {
    candidates
        .iter()
        .find(|candidate| Path::new(candidate).is_file())
        .copied()
        .unwrap_or(candidates[candidates.len() - 1])
        .to_owned()
}

fn empty_arguments() -> Value {
    Value::Object(Default::default())
}

// ---------------------------------------------------------------------------
// Preferences: live preview, cancel, apply, restart and invalid profiles
// ---------------------------------------------------------------------------

#[test]
fn t103_live_preferences_apply_cancel_and_restart() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("prefs");
        let path = scratch.path("config/rustpad/settings.toml");
        let source = r#"# keep this existing comment
version = 1
future_root = "stay"

[appearance]
theme = "light"
# keep the theme comment

[editor]
tab_size = 3
"#;
        fs::write(&path, source).unwrap();
        let (window, shell, wiring) = new_shell_with_settings(&path);
        assert_eq!(wiring.load_status(), LoadStatus::Loaded);
        assert_eq!(
            shell.theme_controller().expect("theme controller").mode(),
            ThemeMode::Light
        );

        let tab = shell.current().unwrap();
        let original = "{\"a\":1}";
        tab.engine().load(original);
        tab.engine().select(0..1).unwrap();
        let before_version = tab.engine().version();
        let before_text = tab.engine().text();
        let before_selection = tab.engine().selection();
        assert_eq!(tab.engine().view().tab_width(), 3);

        // Open through the real window action and preview theme, view,
        // shortcut and toolbar changes live.
        window
            .activate_action("win.preferences", None)
            .expect("preferences action");
        pump();
        let dialog = wiring.dialog().expect("preferences dialog opened");
        assert!(dialog.window().is_visible());
        dialog.select_theme(Theme::Dark);
        pump();
        assert_eq!(
            shell.theme_controller().expect("theme").mode(),
            ThemeMode::Dark
        );
        assert!(wiring.move_toolbar_action_up("save"));
        assert_eq!(toolbar_actions(&shell), wiring.toolbar_actions());
        wiring
            .rebind_shortcut("save", "Ctrl+Shift+K")
            .expect("preview shortcut");
        assert!(has_shortcut(&shell, "<Control><Shift>k"));
        assert!(!has_shortcut(&shell, "<Control>s"));
        wiring.update_editor(|editor| {
            editor.tab_size = 2;
            editor.word_wrap = true;
            editor.show_line_numbers = false;
        });
        assert_eq!(tab.engine().view().tab_width(), 2);
        assert!(rustpad_editor::display::wrap_enabled(tab.engine().view()));
        assert!(!tab.engine().view().shows_line_numbers());

        // Previews never touch disk or the document's text/revision/selection.
        assert_eq!(fs::read_to_string(&path).unwrap(), source);
        assert_eq!(tab.engine().text(), before_text);
        assert_eq!(tab.engine().version(), before_version);
        assert_eq!(tab.engine().selection(), before_selection);

        // Cancel through the real dialog button restores everything.
        dialog.cancel_button().emit_clicked();
        pump();
        assert!(dialog.window().transient_for().is_none());
        dialog.window().destroy();
        pump();
        assert!(wiring.dialog().is_none());
        assert_eq!(
            shell.theme_controller().expect("theme").mode(),
            ThemeMode::Light
        );
        assert_eq!(
            wiring.shortcut_binding("save").as_deref(),
            Some("<Control>s")
        );
        assert!(has_shortcut(&shell, "<Control>s"));
        assert!(!has_shortcut(&shell, "<Control><Shift>k"));
        assert_eq!(tab.engine().view().tab_width(), 3);
        assert!(!rustpad_editor::display::wrap_enabled(tab.engine().view()));
        assert!(tab.engine().view().shows_line_numbers());
        assert_eq!(
            toolbar_actions(&shell),
            Settings::default().appearance.toolbar_actions
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), source);
        assert_eq!(tab.engine().text(), before_text);
        assert_eq!(tab.engine().version(), before_version);
        assert_eq!(tab.engine().selection(), before_selection);

        // Apply the changes deliberately through the dialog.
        let dialog = wiring.open_dialog();
        pump();
        dialog.select_theme(Theme::Dark);
        wiring.update_editor(|editor| {
            editor.tab_size = 2;
            editor.word_wrap = true;
            editor.show_line_numbers = false;
        });
        wiring
            .rebind_shortcut("save", "Ctrl+Shift+K")
            .expect("rebind save");
        assert!(wiring.move_toolbar_action_up("save"));
        dialog.apply_button().emit_clicked();
        pump();
        dialog.window().close();
        pump();
        assert!(wiring.dialog().is_none());

        let saved = fs::read_to_string(&path).unwrap();
        for needle in [
            "# keep this existing comment",
            "future_root = \"stay\"",
            "version = 1",
            "theme = \"dark\"",
            "tab_size = 2",
            "word_wrap = true",
            "show_line_numbers = false",
            "toolbar_actions",
        ] {
            assert!(
                saved.contains(needle),
                "saved settings missing {needle}:\n{saved}"
            );
        }
        let loaded = load_from_path(&path);
        assert_eq!(loaded.status(), LoadStatus::Loaded);
        assert_eq!(loaded.settings.appearance.theme, Theme::Dark);
        assert_eq!(loaded.settings.editor.tab_size, 2);
        assert!(loaded.settings.editor.word_wrap);
        assert!(!loaded.settings.editor.show_line_numbers);
        assert_eq!(
            loaded.settings.keyboard.shortcut_override("save"),
            Some("<Control><Shift>k")
        );
        assert_eq!(
            loaded
                .settings
                .appearance
                .toolbar_actions
                .first()
                .map(String::as_str),
            Some("new-tab")
        );
        assert_eq!(tab.engine().text(), before_text);
        assert_eq!(tab.engine().version(), before_version);
        assert_eq!(tab.engine().selection(), before_selection);

        // Restart: only the applied values come back, and base shortcuts,
        // menus and toolbar remain usable.
        window.destroy();
        drop(wiring);
        drop(shell);
        drop(window);
        pump();
        let (window2, shell2, wiring2) = new_shell_with_settings(&path);
        assert_eq!(wiring2.load_status(), LoadStatus::Loaded);
        assert_eq!(
            shell2.theme_controller().expect("theme").mode(),
            ThemeMode::Dark
        );
        assert_eq!(
            wiring2.shortcut_binding("save").as_deref(),
            Some("<Control><Shift>k")
        );
        assert!(has_shortcut(&shell2, "<Control><Shift>k"));
        assert!(!has_shortcut(&shell2, "<Control>s"));
        assert!(has_shortcut(&shell2, "<Control>o"));
        assert!(has_shortcut(&shell2, "<Control><Alt>f"));
        assert!(toolbar_actions(&shell2).contains(&"open".to_owned()));
        let tab2 = shell2.current().unwrap();
        assert_eq!(tab2.engine().view().tab_width(), 2);
        assert!(!tab2.engine().view().shows_line_numbers());
        assert!(rustpad_editor::display::wrap_enabled(tab2.engine().view()));

        // The applied save shortcut works through the real shortcut path.
        let file = scratch.path("kayıt notları.txt");
        fs::write(&file, "başlangıç\n").unwrap();
        let file_tab = shell2.open_path(&file).unwrap();
        shell2.show_tab(&file_tab);
        pump();
        append_text(&file_tab, "ek satır\n");
        assert!(press(&shell2, "<Control><Shift>k"));
        pump();
        assert!(!file_tab.is_dirty());
        assert_eq!(fs::read_to_string(&file).unwrap(), "başlangıç\nek satır\n");
        window2.destroy();
        drop(wiring2);
        drop(shell2);
        drop(window2);
        pump();

        // Invalid TOML stays byte-identical through startup and Cancel; only a
        // deliberate Apply repairs it.
        let invalid_path = scratch.path("invalid/rustpad/settings.toml");
        let invalid = b"version = 1\n[appearance\ntheme = \"dark\"\n# broken profile\n";
        fs::write(&invalid_path, invalid).unwrap();
        let (window3, shell3, wiring3) = new_shell_with_settings(&invalid_path);
        assert_eq!(wiring3.load_status(), LoadStatus::InvalidSyntax);
        assert!(wiring3.needs_repair());
        assert_eq!(fs::read(&invalid_path).unwrap(), invalid);
        assert_eq!(
            shell3.theme_controller().expect("theme").mode(),
            ThemeMode::FollowSystem
        );
        wiring3.preview_theme(Theme::Dark);
        wiring3.cancel();
        assert_eq!(fs::read(&invalid_path).unwrap(), invalid);
        let dialog3 = wiring3.open_dialog();
        pump();
        dialog3.select_theme(Theme::Dark);
        dialog3.apply_button().emit_clicked();
        pump();
        dialog3.window().close();
        pump();
        let repaired = load_from_path(&invalid_path);
        assert_eq!(repaired.status(), LoadStatus::Loaded);
        assert_eq!(repaired.settings.appearance.theme, Theme::Dark);
        assert!(fs::read_to_string(&invalid_path)
            .unwrap()
            .contains("version = 1"));
        window3.destroy();
        drop(wiring3);
        drop(shell3);
        drop(window3);
        pump();

        // A partially migrated profile keeps the base shortcuts and toolbar.
        let partial_path = scratch.path("partial/rustpad/settings.toml");
        fs::write(
            &partial_path,
            "version = 1\n[appearance]\ntheme = \"light\"\n",
        )
        .unwrap();
        let (window4, shell4, wiring4) = new_shell_with_settings(&partial_path);
        assert_eq!(wiring4.load_status(), LoadStatus::Loaded);
        assert_eq!(wiring4.draft_settings().version, SETTINGS_VERSION);
        assert!(has_shortcut(&shell4, "<Control>s"));
        assert!(has_shortcut(&shell4, "<Control><Alt>f"));
        assert_eq!(
            toolbar_actions(&shell4),
            Settings::default().appearance.toolbar_actions
        );
        window4.destroy();
        drop(wiring4);
        drop(shell4);
        drop(window4);
    });
}

// ---------------------------------------------------------------------------
// Themes, shortcuts and toolbar previews/apply on the live shell
// ---------------------------------------------------------------------------

#[test]
fn t103_live_theme_shortcut_and_toolbar() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("theme-shortcut-toolbar");
        let path = scratch.path("rustpad/settings.toml");
        let (window, shell, wiring) = new_shell_with_settings(&path);
        assert!(!path.exists(), "fresh profile must not write settings");
        assert_eq!(
            shell.theme_controller().expect("theme").mode(),
            ThemeMode::FollowSystem
        );
        assert_eq!(
            toolbar_actions(&shell),
            Settings::default().appearance.toolbar_actions
        );
        for accel in [
            "<Control>n",
            "<Control>o",
            "<Control>s",
            "<Control>f",
            "<Control><Alt>f",
            "<Control><Alt>m",
            "<Control><Alt>v",
        ] {
            assert!(has_shortcut(&shell, accel), "missing base shortcut {accel}");
        }
        let entries = wiring.shortcut_entries();
        let display = |action: &str| {
            entries
                .iter()
                .find(|entry| entry.action == action)
                .and_then(|entry| entry.display_accelerator())
        };
        assert_eq!(display("indent").as_deref(), Some("Ctrl+]"));
        assert_eq!(display("outdent").as_deref(), Some("Ctrl+["));
        assert_eq!(display("toggle-comment").as_deref(), Some("Ctrl+/"));
        assert_eq!(display("fold-toggle").as_deref(), Some("Ctrl+."));
        assert_eq!(display("zoom-in").as_deref(), Some("Ctrl++"));
        assert_eq!(display("zoom-out").as_deref(), Some("Ctrl+-"));
        assert_eq!(display("preferences").as_deref(), Some("Ctrl+,"));
        let tab = shell.current().unwrap();
        assert!(tab.engine().buffer().is_highlight_syntax());
        tab.engine().load("[1,2]");
        assert!(press(&shell, "<Control><Alt>f"));
        assert_eq!(tab.engine().text(), "[\n  1,\n  2\n]");
        assert!(press(&shell, "<Control><Alt>m"));
        assert_eq!(tab.engine().text(), "[1,2]");
        assert!(press(&shell, "<Control><Alt>v"));
        assert!(shell.status_label().text().starts_with("Valid "));
        window.activate_action("win.undo", None).unwrap();
        assert_eq!(tab.engine().text(), "[\n  1,\n  2\n]");
        tab.engine().select(0..1).unwrap();
        let version = tab.engine().version();
        let selection = tab.engine().selection();

        // Theme actions and previews never edit documents or undo history.
        let controller = shell.theme_controller().expect("theme controller");
        window.activate_action("win.theme-light", None).unwrap();
        pump();
        assert_eq!(controller.mode(), ThemeMode::Light);
        let light_scheme = tab.engine().buffer().style_scheme();
        window.activate_action("win.theme-dark", None).unwrap();
        pump();
        assert_eq!(controller.mode(), ThemeMode::Dark);
        let dark_scheme = tab.engine().buffer().style_scheme();
        if let (Some(light), Some(dark)) = (light_scheme, dark_scheme) {
            assert_ne!(light.id(), dark.id());
        }
        let preview = controller.preview(ThemeMode::Light);
        assert!(preview.style_scheme().is_some());
        assert_eq!(controller.mode(), ThemeMode::Dark);
        assert_eq!(tab.engine().version(), version);
        assert_eq!(tab.engine().selection(), selection);

        // Shortcut preview is reversible and never persists.
        let keymap_ui = wiring.keymap_ui();
        let preview = keymap_ui
            .snapshot()
            .preview_rebind("save", "Ctrl+Shift+K")
            .expect("valid preview");
        keymap_ui.preview(&preview);
        assert!(has_shortcut(&shell, "<Control><Shift>k"));
        assert!(!has_shortcut(&shell, "<Control>s"));
        assert_eq!(
            wiring.shortcut_binding("save").as_deref(),
            Some("<Control>s")
        );
        assert!(!path.exists());
        keymap_ui.revert_preview();
        assert!(has_shortcut(&shell, "<Control>s"));
        assert!(!has_shortcut(&shell, "<Control><Shift>k"));

        // Conflict and desktop-reserved chords are rejected without changing
        // the active binding.
        let reserved = wiring
            .rebind_shortcut("open", "Ctrl+Alt+T")
            .expect_err("desktop-reserved chord");
        assert!(reserved.to_string().contains("reserved by the desktop"));
        let reserved_page = wiring
            .rebind_shortcut("open", "Ctrl+Alt+Page Up")
            .expect_err("documented desktop-reserved Page Up chord");
        assert!(reserved_page
            .to_string()
            .contains("reserved by the desktop"));
        assert!(reserved_page.to_string().contains("Ctrl+Alt+Page Up"));
        assert_eq!(
            wiring.shortcut_binding("open").as_deref(),
            Some("<Control>o")
        );
        wiring
            .rebind_shortcut("save", "Ctrl+Shift+K")
            .expect("rebind save");
        let conflict = wiring
            .rebind_shortcut("open", "Ctrl+Shift+K")
            .expect_err("conflicting shortcut");
        assert!(conflict.to_string().contains("already assigned"));
        assert_eq!(
            wiring.shortcut_binding("open").as_deref(),
            Some("<Control>o")
        );
        assert_eq!(
            wiring.shortcut_binding("save").as_deref(),
            Some("<Control><Shift>k")
        );
        let file = scratch.path("belge.txt");
        fs::write(&file, "eski\n").unwrap();
        let file_tab = shell.open_path(&file).unwrap();
        shell.show_tab(&file_tab);
        pump();
        append_text(&file_tab, "yeni\n");
        assert!(press(&shell, "<Control><Shift>k"));
        pump();
        assert!(!file_tab.is_dirty());

        // Clearing a shortcut removes the key but keeps the menu and toolbar
        // action usable.
        wiring.clear_shortcut("save").expect("clear save");
        assert!(!has_shortcut(&shell, "<Control>s"));
        append_text(&file_tab, "menüden\n");
        window.activate_action("win.save", None).unwrap();
        pump();
        assert!(!file_tab.is_dirty());
        assert_eq!(fs::read_to_string(&file).unwrap(), "eski\nyeni\nmenüden\n");
        assert!(menu_has_action(shell.menu_model().upcast_ref(), "win.save"));
        assert!(toolbar_actions(&shell).contains(&"save".to_owned()));
        wiring.reset_all_shortcuts().expect("reset shortcuts");
        assert!(has_shortcut(&shell, "<Control>s"));
        assert!(!has_shortcut(&shell, "<Control><Shift>k"));
        assert_eq!(wiring.keymap_snapshot().stored_overrides().len(), 0);

        // Preview toolbar order/visibility/theme, then Cancel through the real
        // dialog to restore every control and leave disk untouched.
        let dialog = wiring.open_dialog();
        pump();
        dialog.select_theme(Theme::Light);
        assert_eq!(controller.mode(), ThemeMode::Light);
        assert!(dialog.set_toolbar_action_visible("validate", false));
        assert!(!toolbar_actions(&shell).contains(&"validate".to_owned()));
        assert!(dialog.move_toolbar_action("save", -1));
        assert_eq!(
            toolbar_actions(&shell).first().map(String::as_str),
            Some("new-tab")
        );
        assert!(toolbar_actions(&shell).contains(&"save".to_owned()));
        wiring.set_show_toolbar(false);
        assert!(!shell.toolbar().is_visible());
        assert!(menu_has_action(
            shell.menu_model().upcast_ref(),
            "win.pretty-print"
        ));
        dialog.cancel_button().emit_clicked();
        pump();
        dialog.window().destroy();
        pump();
        assert_eq!(controller.mode(), ThemeMode::FollowSystem);
        assert!(shell.toolbar().is_visible());
        assert_eq!(
            toolbar_actions(&shell),
            Settings::default().appearance.toolbar_actions
        );
        assert!(!path.exists(), "Cancel must not create settings.toml");

        // Apply a toolbar edit through the dialog and confirm the restart
        // baseline was written.
        let dialog = wiring.open_dialog();
        pump();
        assert!(dialog.set_toolbar_action_visible("validate", false));
        assert!(dialog.move_toolbar_action("save", -1));
        dialog.apply_button().emit_clicked();
        pump();
        dialog.window().close();
        pump();
        assert!(path.exists());
        let saved = load_from_path(&path).settings;
        assert!(!saved
            .appearance
            .toolbar_actions
            .contains(&"validate".to_owned()));
        assert_eq!(toolbar_actions(&shell), saved.appearance.toolbar_actions);
        window.destroy();
        drop(wiring);
        drop(shell);
        drop(window);
    });
}

#[test]
fn t103_saved_page_key_settings_reach_the_live_keymap() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("saved-page-key-settings");
        let path = scratch.path("rustpad/settings.toml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"version = 1
[keyboard.shortcuts]
find = "Ctrl+Page Up"
replace = "Ctrl+Page Down"
open = "Ctrl+Alt+Page Up"
save = "Ctrl+Banana"
"future-action" = "Super+Future Special Key"
"#,
        )
        .unwrap();

        let (window, shell, wiring) = new_shell_with_settings(&path);
        let snapshot = wiring.keymap_snapshot();
        for (action, normalized, gtk, label) in [
            (
                "find",
                "<Control>page_up",
                "<Control>Page_Up",
                "Ctrl+Page Up",
            ),
            (
                "replace",
                "<Control>page_down",
                "<Control>Page_Down",
                "Ctrl+Page Down",
            ),
        ] {
            assert_eq!(wiring.shortcut_binding(action).as_deref(), Some(normalized));
            assert!(has_shortcut(&shell, gtk));
            assert_eq!(
                snapshot
                    .entry(action)
                    .unwrap()
                    .display_accelerator()
                    .as_deref(),
                Some(label)
            );
        }
        assert_eq!(
            wiring.shortcut_binding("open").as_deref(),
            Some("<Control>o")
        );
        assert_eq!(
            wiring.shortcut_binding("save").as_deref(),
            Some("<Control>s")
        );
        let notices = wiring.shortcut_notices();
        assert!(
            notices.iter().any(|notice| notice.action == "open"
                && notice.message.contains("Ctrl+Alt+Page Up")
                && notice.message.contains("reserved by the desktop")),
            "{notices:?}"
        );
        assert!(
            notices.iter().any(|notice| notice.action == "save"
                && notice.message.contains("not a valid keyboard shortcut")),
            "{notices:?}"
        );
        assert_eq!(
            snapshot
                .preserved_entries()
                .get("future-action")
                .map(String::as_str),
            Some("Super+Future Special Key")
        );
        window.destroy();
    });
}

// ---------------------------------------------------------------------------
// Macro replay and explicit configured user commands
// ---------------------------------------------------------------------------

#[test]
fn t103_live_macros_and_user_commands() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("macros-commands");
        let settings_path = scratch.path("rustpad/settings.toml");
        let marker = scratch.path("must-not-exist");
        let sh = existing_program(&["/bin/sh", "/usr/bin/sh", "sh"]);
        let printf = existing_program(&["/usr/bin/printf", "/bin/printf", "printf"]);
        let mut settings = Settings::default();
        settings.tools.user_commands = vec![
            SettingsUserCommand {
                id: "echo".into(),
                label: "Echo".into(),
                program: printf.clone(),
                args: vec![
                    "%s".into(),
                    format!("$HOME; touch {} Türkçe şehir", marker.display()),
                ],
                timeout_ms: 2_000,
                max_output_bytes: 4096,
            },
            SettingsUserCommand {
                id: "path".into(),
                label: "Path".into(),
                program: printf.clone(),
                args: vec!["%s".into(), "{file}".into()],
                timeout_ms: 2_000,
                max_output_bytes: 4096,
            },
            SettingsUserCommand {
                id: "fail".into(),
                label: "Fail".into(),
                program: sh.clone(),
                args: vec!["-c".into(), "printf err >&2; exit 7".into(), "sh".into()],
                timeout_ms: 2_000,
                max_output_bytes: 1024,
            },
            SettingsUserCommand {
                id: "timeout".into(),
                label: "Timeout".into(),
                program: sh.clone(),
                args: vec!["-c".into(), "sleep 5".into(), "sh".into()],
                timeout_ms: 120,
                max_output_bytes: 1024,
            },
            SettingsUserCommand {
                id: "cancel".into(),
                label: "Cancel".into(),
                program: sh.clone(),
                args: vec!["-c".into(), "sleep 5".into(), "sh".into()],
                timeout_ms: 5_000,
                max_output_bytes: 1024,
            },
            SettingsUserCommand {
                id: "bounded".into(),
                label: "Bounded".into(),
                program: sh,
                args: vec![
                    "-c".into(),
                    "i=0; while [ $i -lt 1000 ]; do printf x; i=$((i+1)); done".into(),
                    "sh".into(),
                ],
                timeout_ms: 2_000,
                max_output_bytes: 32,
            },
        ];
        settings.save_to(&settings_path).unwrap();

        let window = gtk::Window::new();
        let shell = Shell::new(&window);
        install_wiring(&shell);
        let wiring = install_with_path(&shell, &settings_path);
        shell.present();
        pump();

        // Installing/opening documents never launches a configured command.
        let turkish_path = scratch.path("İstanbul notları.txt");
        fs::write(&turkish_path, "Merhaba İstanbul\n").unwrap();
        let file_tab = shell.open_path(&turkish_path).unwrap();
        shell.show_tab(&file_tab);
        pump();
        assert!(!marker.exists());
        assert!(wiring.last_user_command_report().is_none());

        // Record a macro through the real action, then replay it by name.
        let tab = shell.new_tab();
        shell.show_tab(&tab);
        pump();
        assert!(tab
            .engine()
            .set_language(Some(rustpad_app::ports::Language::Json)));
        let original = "{\n  \"a\": 1\n}";
        tab.engine().load(original);
        window.activate_action("win.macro-record", None).unwrap();
        pump();
        assert!(wiring.macro_is_recording());
        window.activate_action("win.pretty-print", None).unwrap();
        window.activate_action("win.minify", None).unwrap();
        let macro_ = wiring
            .stop_macro_recording("Türkçe temizlik")
            .expect("save recorded macro");
        assert_eq!(macro_.action_names(), vec!["pretty-print", "minify"]);
        assert!(wiring.macro_names().contains(&"Türkçe temizlik".to_owned()));

        tab.engine().load(original);
        window
            .activate_action(
                "win.macro-run",
                Some(&"Türkçe temizlik".to_string().to_variant()),
            )
            .unwrap();
        pump();
        let replayed = tab.engine().text();
        assert_ne!(replayed, original);
        assert!(matches!(wiring.last_macro_outcome(), Some(Ok(_))));
        window.activate_action("win.undo", None).unwrap();
        assert_eq!(
            tab.engine().text(),
            original,
            "one undo reverses a replay run"
        );
        assert!(
            !tab.engine().undo(),
            "a replay run is exactly one undo unit"
        );
        assert!(wiring.last_macro_outcome().is_some());

        // Replay always targets the active document and refuses read-only tabs
        // without touching their text.
        let other = shell.new_tab();
        shell.show_tab(&other);
        pump();
        assert!(other
            .engine()
            .set_language(Some(rustpad_app::ports::Language::Json)));
        other.engine().load("{\n  \"z\": 2\n}");
        window.activate_action("win.macro-replay", None).unwrap();
        pump();
        assert_eq!(tab.engine().text(), original);
        assert_eq!(other.engine().text(), "{\"z\":2}");
        tab.engine().load(original);
        shell.show_tab(&tab);
        pump();
        let before_read_only = tab.engine().text();
        tab.set_read_only(true);
        window.activate_action("win.macro-replay", None).unwrap();
        let read_only_outcome = wiring.last_macro_outcome().unwrap();
        assert!(matches!(
            read_only_outcome,
            Err(rustpad_editor::macros::MacroError::ReadOnly)
        ));
        assert_eq!(tab.engine().text(), before_read_only);
        assert!(shell.status_label().has_css_class("error"));
        tab.set_read_only(false);

        // Cancellation before start changes nothing.
        tab.engine().load(original);
        let cancelled = Cancellation::default();
        cancelled.cancel();
        let error = wiring
            .replay_macro_with_cancellation("Türkçe temizlik", 3, cancelled)
            .unwrap_err();
        assert!(matches!(
            error,
            rustpad_editor::macros::MacroError::Cancelled {
                completed_runs: 0,
                repetitions: 3
            }
        ));
        assert_eq!(tab.engine().text(), original);

        // The macro library persists across restart when preferences Apply/save
        // commits it.
        wiring
            .apply()
            .expect("apply saves settings and macro library");
        assert!(settings_path.with_file_name("macros.txt").is_file());
        window.destroy();
        drop(wiring);
        drop(shell);
        drop(window);
        pump();
        let window2 = gtk::Window::new();
        let shell2 = Shell::new(&window2);
        install_wiring(&shell2);
        let wiring2 = install_with_path(&shell2, &settings_path);
        shell2.present();
        pump();
        assert!(wiring2
            .macro_names()
            .contains(&"Türkçe temizlik".to_owned()));

        // Explicit configured user commands: direct argv, placeholder path,
        // status/failure/output/timeout bounds and cancellation.
        window2
            .activate_action("win.user-command", Some(&"echo".to_string().to_variant()))
            .unwrap();
        let report = wait_for_user_report(&wiring2, "echo");
        assert!(report.is_success(), "{:?}", report.result);
        let expected_echo = format!("$HOME; touch {} Türkçe şehir", marker.display());
        assert_eq!(report.stdout_text(), Some(expected_echo.as_str()));
        assert!(!marker.exists(), "arguments must never invoke a shell");
        assert!(shell2.status_label().text().contains("Command Echo"));

        let turkish_tab = shell2.open_path(&turkish_path).unwrap();
        shell2.show_tab(&turkish_tab);
        pump();
        window2
            .activate_action("win.user-command", Some(&"path".to_string().to_variant()))
            .unwrap();
        let report = wait_for_user_report(&wiring2, "path");
        assert!(report.is_success());
        let expected_path = turkish_path.to_string_lossy().into_owned();
        assert_eq!(report.stdout_text(), Some(expected_path.as_str()));

        window2
            .activate_action("win.user-command", Some(&"fail".to_string().to_variant()))
            .unwrap();
        let report = wait_for_user_report(&wiring2, "fail");
        assert!(!report.is_success());
        assert!(report.status_message().contains("status 7"));
        assert_eq!(report.stderr_text().map(str::trim), Some("err"));
        assert!(shell2.status_label().text().contains("status 7"));
        assert!(shell2.status_label().has_css_class("error"));

        window2
            .activate_action(
                "win.user-command",
                Some(&"timeout".to_string().to_variant()),
            )
            .unwrap();
        let report = wait_for_user_report(&wiring2, "timeout");
        assert!(report.is_timed_out(), "{:?}", report.result);
        assert!(report.status_message().contains("timed out"));

        window2
            .activate_action(
                "win.user-command",
                Some(&"bounded".to_string().to_variant()),
            )
            .unwrap();
        let report = wait_for_user_report(&wiring2, "bounded");
        assert!(report.is_success());
        let result = report.result.as_ref().unwrap();
        assert!(result.stdout.truncated);
        assert!(result.stdout.text.len() <= 32);
        assert!(shell2.status_label().text().contains("truncated"));

        window2
            .activate_action("win.user-command", Some(&"cancel".to_string().to_variant()))
            .unwrap();
        wait_until("cancel command running", || {
            wiring2.has_running_user_command()
        });
        assert!(wiring2.cancel_user_commands() >= 1);
        let report = wait_for_user_report(&wiring2, "cancel");
        assert!(report.is_cancelled(), "{:?}", report.result);
        assert!(shell2.status_label().text().contains("cancelled"));
        assert_eq!(wiring2.user_commands().len(), 6);
        assert_eq!(
            run_limits(&wiring2.user_commands()[0]).timeout,
            Duration::from_millis(2_000)
        );

        window2.destroy();
        drop(wiring2);
        drop(shell2);
        drop(window2);
    });
}

// ---------------------------------------------------------------------------
// Optional extension host: opt-in, capabilities, revisions, cancellation and
// disable on the real shell
// ---------------------------------------------------------------------------

fn write_probe_extension(root: &Path, marker: &Path) {
    let directory = root.join("probe");
    fs::create_dir_all(&directory).unwrap();
    let manifest = r#"{
  "id": "probe.ext",
  "name": "Probe Extension",
  "version": "1.0.0",
  "protocol": {"major": 1, "minor": 0},
  "description": "T103 live probe extension",
  "capabilities": ["document.read", "document.edit", "selection.read"],
  "commands": [
    {"name": "probe.ping", "version": 1, "title": "Probe Ping", "requires": [], "mutates_document": false},
    {"name": "probe.inspect", "version": 1, "title": "Probe Inspect", "requires": ["document.read"], "mutates_document": false},
    {"name": "probe.selection", "version": 1, "title": "Probe Selection", "requires": ["selection.read"], "mutates_document": false},
    {"name": "probe.upper", "version": 1, "title": "Probe Upper", "requires": ["document.read", "document.edit"], "mutates_document": true},
    {"name": "probe.slow-upper", "version": 1, "title": "Slow Upper", "requires": ["document.read", "document.edit"], "mutates_document": true},
    {"name": "probe.sleep", "version": 1, "title": "Probe Sleep", "requires": [], "mutates_document": false},
    {"name": "probe.crash", "version": 1, "title": "Probe Crash", "requires": [], "mutates_document": false}
  ]
}"#;
    let launch = format!(
        r#"{{"program":"python3","args":["-u","extension.py"],"env":{{"RUSTPAD_T103_MARKER":"{}"}}}}"#,
        marker.to_string_lossy()
    );
    let script = r#"import json
import os
import pathlib
import sys
import time


def send(message):
    sys.stdout.write(json.dumps(message, ensure_ascii=False) + "\n")
    sys.stdout.flush()


def failed(request_id, code, **fields):
    error = {"code": code}
    error.update(fields)
    send({"type": "failed", "id": request_id, "error": error})


marker = os.environ.get("RUSTPAD_T103_MARKER")
if marker:
    pathlib.Path(marker).write_text("started")

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    message = json.loads(line)
    kind = message.get("type")
    if kind == "handshake":
        granted = message.get("handshake", {}).get("granted", [])
        send({"type": "ready", "handshake": {"protocol": {"major": 1, "minor": 0}, "capabilities": granted}})
    elif kind == "invoke":
        request = message.get("request", {})
        request_id = request.get("id")
        command = request.get("command", {})
        name = command.get("name")
        if name == "probe.ping":
            send({"type": "result", "id": request_id, "outcome": {"kind": "completed", "message": "pong"}})
        elif name == "probe.inspect":
            document = request.get("document") or {}
            text = document.get("text", "")
            send({"type": "result", "id": request_id, "outcome": {"kind": "completed", "message": f"{len(text.split())} words"}})
        elif name == "probe.selection":
            assert request.get("document") is None, "selection.read exposed the full document"
            picked = request["selection"]
            send({"type": "result", "id": request_id, "outcome": {"kind": "completed", "message": f"{picked['start']}..{picked['end']}"}})
        elif name in ("probe.upper", "probe.slow-upper"):
            if name == "probe.slow-upper":
                time.sleep(0.25)
            document = request.get("document") or {}
            text = document.get("text", "")
            encoded = text.encode("utf-8")
            include_nul = (request.get("arguments") or {}).get("include_nul", False)
            replacement = "invalid\x00text" if include_nul else text.upper()
            send({"type": "result", "id": request_id, "outcome": {"kind": "edit", "proposal": {"base": {"document": document.get("document"), "revision": document.get("revision")}, "edit": {"range": {"start": 0, "end": len(encoded)}, "replacement": replacement}}}})
        elif name == "probe.sleep":
            time.sleep(10)
            send({"type": "result", "id": request_id, "outcome": {"kind": "completed", "message": "awake"}})
        elif name == "probe.crash":
            sys.exit(7)
        else:
            failed(request_id, "unknown_command", command=str(name))
    elif kind == "shutdown":
        break
"#;
    fs::write(directory.join("manifest.json"), manifest).unwrap();
    fs::write(directory.join("launch.json"), launch).unwrap();
    fs::write(directory.join("extension.py"), script).unwrap();
}

#[test]
fn t103_live_extension_enable_invoke_and_disable() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("extensions");
        let extensions_root = scratch.path("extensions");
        let marker = scratch.path("probe-started");
        write_probe_extension(&extensions_root, &marker);

        let window = gtk::Window::new();
        let shell = Shell::new(&window);
        let policy = PerformancePolicy {
            large_view_bytes: 32,
            large_file_bytes: 32,
            async_open: rustpad_storage::async_open::AsyncOpenLimits {
                large_view_bytes: 32,
                ..rustpad_storage::async_open::AsyncOpenLimits::default()
            },
            ..PerformancePolicy::default()
        };
        install_performance_with(&shell, policy);
        install_wiring(&shell);
        let settings_path = scratch.path("rustpad/settings.toml");
        let prefs = install_with_path(&shell, &settings_path);
        let wiring = rustpad_app::extensions::install_with_config(
            &shell,
            PluginHostConfig::new().with_extensions_dir(&extensions_root),
        );
        shell.present();
        pump();

        // Discovery is opt-in: nothing is enabled, granted or spawned.
        assert!(!marker.exists());
        let status = wiring.extension_status("probe.ext").expect("discovered");
        assert!(!status.enabled);
        assert!(!status.running);
        assert_eq!(wiring.commands().len(), 7);
        assert!(wiring.running_commands().is_empty());
        for action in [
            "win.extension-enable",
            "win.extension-disable",
            "win.extension-invoke",
            "win.extension-cancel",
            "win.preferences",
            "win.pretty-print",
        ] {
            assert!(
                shell
                    .actions()
                    .lookup_action(action.trim_start_matches("win."))
                    .is_some(),
                "missing action {action}"
            );
        }
        assert!(menu_has_action(
            shell.menu_model().upcast_ref(),
            "win.extension-enable"
        ));

        // Take the selection-only grant from the real menu and dispatch it.
        let (menu, position) = find_menu_item(
            shell.menu_model().upcast_ref(),
            "win.extension-enable",
            Some("probe.ext|selection.read"),
        )
        .expect("selection-only grant in the Extensions menu");
        let target = menu.item_attribute_value(position, "target", None).unwrap();
        window
            .activate_action("win.extension-enable", Some(&target))
            .unwrap();
        wait_until("probe extension with selection-only grant", || {
            wiring
                .extension_status("probe.ext")
                .is_some_and(|status| status.enabled && status.running)
        });
        assert!(
            marker.exists(),
            "selection-only enable starts the extension process"
        );
        let tab = shell.current().unwrap();
        tab.engine().load("xİzmir");
        tab.engine().select(1..3).unwrap();
        window
            .activate_action(
                "win.extension-invoke",
                Some(&"probe.ext|probe.selection".to_variant()),
            )
            .unwrap();
        let report = wait_for_extension_report(&wiring, "probe.selection");
        assert_eq!(report.message(), Some("1..3"), "{report:?}");
        assert_eq!(tab.engine().text(), "xİzmir");
        window
            .activate_action("win.extension-disable", Some(&"probe.ext".to_variant()))
            .unwrap();
        wait_until("selection-only extension disabled", || {
            wiring
                .extension_status("probe.ext")
                .is_some_and(|status| !status.enabled && !status.running)
        });
        fs::remove_file(&marker).unwrap();

        // Enable through the real window action with only document.read.
        window
            .activate_action(
                "win.extension-enable",
                Some(&"probe.ext|document.read".to_string().to_variant()),
            )
            .unwrap();
        wait_until("probe extension running", || {
            wiring
                .extension_status("probe.ext")
                .is_some_and(|status| status.enabled && status.running)
        });
        pump();
        assert!(marker.exists(), "enabling spawns the extension process");
        assert_eq!(wiring.running_commands().len(), 7);

        let tab = shell.current().unwrap();
        tab.engine().load("merhaba dünya");
        window
            .activate_action(
                "win.extension-invoke",
                Some(&"probe.ext|probe.ping".to_string().to_variant()),
            )
            .unwrap();
        let report = wait_for_extension_report(&wiring, "probe.ping");
        assert!(report.is_success());
        assert_eq!(report.message(), Some("pong"));
        assert!(shell.status_label().text().contains("pong"));

        window
            .activate_action(
                "win.extension-invoke",
                Some(&"probe.ext|probe.inspect".to_string().to_variant()),
            )
            .unwrap();
        let report = wait_for_extension_report(&wiring, "probe.inspect");
        assert_eq!(report.message(), Some("2 words"));

        // Without document.edit the mutating command is denied.
        let before_text = tab.engine().text();
        let before_version = tab.engine().version();
        window
            .activate_action(
                "win.extension-invoke",
                Some(&"probe.ext|probe.upper".to_string().to_variant()),
            )
            .unwrap();
        let report = wait_for_extension_report(&wiring, "probe.upper");
        assert!(matches!(
            report.error(),
            Some(ExtensionError::CapabilityDenied { .. })
        ));
        assert_eq!(tab.engine().text(), before_text);
        assert_eq!(tab.engine().version(), before_version);

        // Disable through the action, then invoke while disabled.
        window
            .activate_action(
                "win.extension-disable",
                Some(&"probe.ext".to_string().to_variant()),
            )
            .unwrap();
        wait_until("probe extension disabled", || {
            wiring
                .extension_status("probe.ext")
                .is_some_and(|status| !status.enabled && !status.running)
        });
        window
            .activate_action(
                "win.extension-invoke",
                Some(&"probe.ext|probe.ping".to_string().to_variant()),
            )
            .unwrap();
        let report = wait_for_extension_report(&wiring, "probe.ping");
        assert!(matches!(
            report.error(),
            Some(ExtensionError::NotEnabled { .. })
        ));

        // Enable with explicit read+edit grants; an accepted edit is one undo.
        window
            .activate_action(
                "win.extension-enable",
                Some(
                    &"probe.ext|document.read,document.edit"
                        .to_string()
                        .to_variant(),
                ),
            )
            .unwrap();
        wait_until("probe extension granted edit", || {
            wiring
                .extension_status("probe.ext")
                .is_some_and(|status| status.enabled && status.running)
        });
        pump();
        tab.engine().load("türkçe");
        window
            .activate_action(
                "win.extension-invoke",
                Some(&"probe.ext|probe.upper".to_string().to_variant()),
            )
            .unwrap();
        let report = wait_for_extension_report(&wiring, "probe.upper");
        assert!(report.is_success(), "{report:?}");
        assert!(matches!(
            report.result,
            Ok(ExtensionInvocationOutcome::EditCommitted { .. })
        ));
        assert_eq!(tab.engine().text(), "TÜRKÇE");
        window.activate_action("win.undo", None).unwrap();
        assert_eq!(tab.engine().text(), "türkçe");
        assert!(!tab.engine().undo(), "one extension edit is one undo step");
        window.activate_action("win.redo", None).unwrap();
        assert_eq!(tab.engine().text(), "TÜRKÇE");

        let before_invalid_edit = tab.engine().version();
        let arguments = rustpad_extensions::serde_json::json!({"include_nul": true});
        wiring
            .invoke_extension("probe.ext", "probe.upper", arguments)
            .unwrap();
        let report = wait_for_extension_report(&wiring, "probe.upper");
        assert!(matches!(
            report.error(),
            Some(ExtensionError::InvalidEdit { .. })
        ));
        assert_eq!(tab.engine().text(), "TÜRKÇE");
        assert_eq!(tab.engine().version(), before_invalid_edit);

        // A stale proposal is discarded when the live revision changed while
        // the extension was working.
        tab.engine().load("abc");
        window
            .activate_action(
                "win.extension-invoke",
                Some(&"probe.ext|probe.slow-upper".to_string().to_variant()),
            )
            .unwrap();
        append_text(&tab, "!");
        assert_eq!(tab.engine().text(), "abc!");
        let report = wait_for_extension_report(&wiring, "probe.slow-upper");
        assert!(matches!(
            report.error(),
            Some(ExtensionError::StaleDocument { .. })
        ));
        assert_eq!(tab.engine().text(), "abc!");

        // Read-only documents refuse extension edits.
        tab.set_read_only(true);
        let read_only_before = tab.engine().text();
        window
            .activate_action(
                "win.extension-invoke",
                Some(&"probe.ext|probe.upper".to_string().to_variant()),
            )
            .unwrap();
        let report = wait_for_extension_report(&wiring, "probe.upper");
        assert!(matches!(
            report.error(),
            Some(ExtensionError::ReadOnlyDocument { .. })
        ));
        assert_eq!(tab.engine().text(), read_only_before);
        tab.set_read_only(false);

        // The read-only large-file viewer placeholder is refused for document
        // commands while window-wide preferences and extension controls stay
        // reachable.
        let large = scratch.path("large.txt");
        fs::write(&large, "large line\n".repeat(10)).unwrap();
        let viewer = shell.open_path(&large).unwrap();
        assert!(viewer.is_large_view());
        shell.show_tab(&viewer);
        pump();
        let placeholder_before = viewer.engine().text();
        window
            .activate_action(
                "win.extension-invoke",
                Some(&"probe.ext|probe.upper".to_string().to_variant()),
            )
            .unwrap();
        let report = wiring.last_invocation_report().unwrap();
        assert!(matches!(
            report.error(),
            Some(ExtensionError::ReadOnlyDocument { .. })
        ));
        assert!(shell
            .status_label()
            .text()
            .contains("not available in the read-only large-file viewer"));
        assert_eq!(viewer.engine().text(), placeholder_before);
        window
            .activate_action("win.preferences", None)
            .expect("preferences reachable on viewer");
        pump();
        assert!(prefs.dialog().is_some());
        let dialog = prefs.dialog().unwrap();
        dialog.cancel_button().emit_clicked();
        pump();
        dialog.window().destroy();
        pump();
        window
            .activate_action(
                "win.extension-disable",
                Some(&"probe.ext".to_string().to_variant()),
            )
            .unwrap();
        wait_until("disable while viewer active", || {
            wiring
                .extension_status("probe.ext")
                .is_some_and(|status| !status.enabled && !status.running)
        });
        window
            .activate_action(
                "win.extension-enable",
                Some(
                    &"probe.ext|document.read,document.edit"
                        .to_string()
                        .to_variant(),
                ),
            )
            .unwrap();
        wait_until("enable while viewer active", || {
            wiring
                .extension_status("probe.ext")
                .is_some_and(|status| status.enabled && status.running)
        });
        pump();

        // Timeouts and cancellation are bounded off the GTK thread; the
        // Preferences action still works while a slow extension call is pending.
        shell.show_tab(&tab);
        pump();
        assert!(wiring
            .invoke_extension_with_timeout(
                "probe.ext",
                "probe.sleep",
                empty_arguments(),
                Some(Timeout::from_millis(120).unwrap()),
            )
            .is_some());
        let report = wait_for_extension_report(&wiring, "probe.sleep");
        assert!(matches!(
            report.error(),
            Some(ExtensionError::Timeout { .. })
        ));
        assert!(shell.status_label().text().contains("timed out"));

        window
            .activate_action(
                "win.extension-enable",
                Some(
                    &"probe.ext|document.read,document.edit"
                        .to_string()
                        .to_variant(),
                ),
            )
            .unwrap();
        wait_until("restart after timeout", || {
            !wiring.is_busy()
                && wiring
                    .extension_status("probe.ext")
                    .is_some_and(|status| status.enabled && status.running)
        });
        let started = Instant::now();
        assert!(wiring
            .invoke_extension("probe.ext", "probe.sleep", empty_arguments())
            .is_some());
        pump();
        assert!(wiring.has_running_invocation());
        window
            .activate_action("win.preferences", None)
            .expect("preferences reachable during slow extension");
        pump();
        assert!(prefs.dialog().is_some());
        let dialog = prefs.dialog().unwrap();
        assert!(dialog.window().is_visible());
        window
            .activate_action("win.extension-cancel", None)
            .expect("cancel extension action");
        wait_until("cancelled extension call", || {
            !wiring.has_running_invocation()
                && wiring.last_invocation_report().is_some_and(|report| {
                    report.command == "probe.sleep"
                        && matches!(
                            report.error(),
                            Some(ExtensionError::Cancelled { .. })
                                | Some(ExtensionError::ExtensionFailure { .. })
                        )
                })
        });
        assert!(started.elapsed() < Duration::from_secs(2));
        dialog.cancel_button().emit_clicked();
        pump();
        dialog.window().destroy();
        pump();

        // A crashing extension surfaces its failure without taking down
        // intrinsic editor functions.
        window
            .activate_action(
                "win.extension-enable",
                Some(
                    &"probe.ext|document.read,document.edit"
                        .to_string()
                        .to_variant(),
                ),
            )
            .unwrap();
        wait_until("restart after cancel", || {
            !wiring.is_busy()
                && wiring
                    .extension_status("probe.ext")
                    .is_some_and(|status| status.enabled && status.running)
        });
        window
            .activate_action(
                "win.extension-invoke",
                Some(&"probe.ext|probe.crash".to_string().to_variant()),
            )
            .unwrap();
        let report = wait_for_extension_report(&wiring, "probe.crash");
        assert!(matches!(
            report.error(),
            Some(ExtensionError::ExtensionFailure { .. })
        ));
        wait_until("crashed extension status refreshed", || {
            wiring
                .extension_status("probe.ext")
                .is_some_and(|status| !status.running)
        });
        let json_tab = shell.new_tab();
        shell.show_tab(&json_tab);
        pump();
        json_tab.engine().load("[1,2]");
        window.activate_action("win.pretty-print", None).unwrap();
        assert_eq!(json_tab.engine().text(), "[\n  1,\n  2\n]");

        window
            .activate_action(
                "win.extension-disable",
                Some(&"probe.ext".to_string().to_variant()),
            )
            .unwrap();
        wait_until("extension disabled after crash", || {
            wiring
                .extension_status("probe.ext")
                .is_some_and(|status| !status.enabled)
        });
        assert!(wiring.running_commands().is_empty());

        window.destroy();
        drop(wiring);
        drop(prefs);
        drop(shell);
        drop(window);
    });
}

// ---------------------------------------------------------------------------
// Normal deferred startup integrates preferences and extension controls with no
// side effects on load
// ---------------------------------------------------------------------------

#[test]
fn t103_startup_installs_preferences_and_extension_controls() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("startup");
        let profile = scratch.path("state/rustpad");
        let settings_path = scratch.path("config/rustpad/settings.toml");
        let source = r#"version = 1
future_root = "kept"

[appearance]
theme = "dark"
toolbar_actions = ["save", "open"]

[editor]
tab_size = 2
word_wrap = true

[keyboard.shortcuts]
save = "Ctrl+Shift+K"
"#;
        fs::write(&settings_path, source).unwrap();

        let window = gtk::Window::new();
        let (shell, handle) =
            start_window_at_with_settings(&window, Some(&profile), Some(settings_path.clone()));
        shell.present();
        wait_until("deferred startup complete", || handle.is_complete());
        pump();

        let wiring = rustpad_app::wiring::preferences::installed(&shell)
            .expect("preferences installed by normal startup");
        assert_eq!(wiring.load_status(), LoadStatus::Loaded);
        assert_eq!(
            shell.theme_controller().expect("theme").mode(),
            ThemeMode::Dark
        );
        assert_eq!(wiring.draft_settings().editor.tab_size, 2);
        assert!(wiring.draft_settings().editor.word_wrap);
        assert_eq!(
            wiring.shortcut_binding("save").as_deref(),
            Some("<Control><Shift>k")
        );
        assert_eq!(
            toolbar_actions(&shell),
            ["save", "open"].map(String::from).to_vec()
        );
        assert_eq!(
            fs::read_to_string(&settings_path).unwrap(),
            source,
            "startup loading must never rewrite settings"
        );

        // Extension wiring is installed with no opt-ins or capability grants.
        let extensions = shell.extensions().expect("extension wiring installed");
        assert!(extensions
            .statuses()
            .iter()
            .all(|status| !status.enabled && !status.running));
        for action in [
            "extension-enable",
            "extension-disable",
            "extension-invoke",
            "extension-cancel",
            "preferences",
            "user-command",
            "macro-run",
        ] {
            assert!(
                shell.actions().lookup_action(action).is_some(),
                "missing startup action {action}"
            );
        }
        assert!(menu_has_action(
            shell.menu_model().upcast_ref(),
            "win.extension-cancel"
        ));
        assert!(menu_has_action(
            shell.menu_model().upcast_ref(),
            "win.macro-replay"
        ));

        let tab = shell.current().unwrap();
        tab.engine().load("[1,2]");
        window.activate_action("win.pretty-print", None).unwrap();
        assert_eq!(tab.engine().text(), "[\n  1,\n  2\n]");

        window.destroy();
        drop(wiring);
        drop(extensions);
        drop(shell);
        drop(window);
    });
}

#[test]
fn t103_isolated_startup_uses_in_memory_preferences() {
    gtk_thread::run(|| {
        let window = gtk::Window::new();
        let (shell, handle) = rustpad_app::startup::start_window_at(&window, None);
        shell.present();
        wait_until("isolated startup complete", || handle.is_complete());

        let wiring = rustpad_app::wiring::preferences::installed(&shell).unwrap();
        assert_eq!(wiring.settings_path(), None);
        assert!(shell.extensions().unwrap().statuses().is_empty());

        let dialog = wiring.open_dialog();
        pump();
        assert!(dialog.window().is_visible());
        window.close();
        pump();
        assert!(!window.is_visible());
        assert!(!dialog.window().is_visible());
        assert!(dialog.window().transient_for().is_none());
        assert!(wiring.dialog().is_none());
    });
}
