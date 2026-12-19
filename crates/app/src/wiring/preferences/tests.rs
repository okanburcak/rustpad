//! Registered regression tests for T098 preferences, toolbar editor, themes,
//! shortcuts, macros and configured user commands.

use super::*;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use gtk::gio;
use gtk::glib;
use gtk::glib::variant::ToVariant;
use gtk::prelude::*;
use rustpad_editor::macros::MacroError;
use rustpad_search::Cancellation;
use rustpad_settings::config::{
    load_from_path, load_from_str, FormatterKind, Settings, Theme as SettingsTheme,
    UserCommand as SettingsUserCommand,
};
use sourceview5::prelude::{BufferExt, ViewExt};

use crate::appearance::ThemeMode;
use crate::ports::{gtk_thread, EditorEngine, Language};
use crate::shell::{CommandRegistry, Shell};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let sequence = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rustpad-t098-{tag}-{}-{sequence}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temporary test directory");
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

fn pump() {
    let context = glib::MainContext::default();
    for _ in 0..10 {
        while context.iteration(false) {}
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let context = glib::MainContext::default();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        while context.iteration(false) {}
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn toolbar_action_names(shell: &Shell) -> Vec<String> {
    let mut names = Vec::new();
    let mut child = shell.toolbar().first_child();
    while let Some(widget) = child {
        child = widget.next_sibling();
        if let Some(button) = widget.downcast_ref::<gtk::Button>() {
            if let Some(action) = button.action_name() {
                let action = action.to_string();
                if let Some(action) = action.strip_prefix("win.") {
                    names.push(action.to_owned());
                }
            }
        }
    }
    names
}

fn menu_has_action(model: &gio::MenuModel, wanted: &str) -> bool {
    for index in 0..model.n_items() {
        if model
            .item_attribute_value(index, "action", None)
            .and_then(|value| value.str().map(str::to_owned))
            .is_some_and(|action| action == wanted)
        {
            return true;
        }
        for link in ["submenu", "section"] {
            if model
                .item_link(index, link)
                .is_some_and(|child| menu_has_action(&child, wanted))
            {
                return true;
            }
        }
    }
    false
}

fn wait_for_report(wiring: &PreferencesWiring, id: &str) -> UserCommandReport {
    let deadline = Instant::now() + Duration::from_secs(10);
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

fn existing_program(candidates: &[&str]) -> String {
    candidates
        .iter()
        .find(|candidate| Path::new(candidate).is_file())
        .copied()
        .unwrap_or(candidates[candidates.len() - 1])
        .to_owned()
}

#[test]
fn t098_session_draft_apply_cancel_defaults_and_unknown_fields() {
    let dir = TempDir::new("session");
    let path = dir.join("settings.toml");
    let source = r#"version = 1
future_root = "keep me"

[appearance]
theme = "light"

[editor]
tab_size = 2
future_editor = "also keep"
"#;
    fs::write(&path, source).unwrap();
    let mut session = PreferencesSession::from_path(&path);
    assert_eq!(session.status(), LoadStatus::Loaded);
    assert!(!session.is_dirty());
    assert_eq!(session.committed().appearance.theme, SettingsTheme::Light);
    assert_eq!(session.draft().editor.tab_size, 2);

    // Draft edits and preview reset never touch the file.
    session.draft_mut().appearance.theme = SettingsTheme::Dark;
    session.draft_mut().appearance.toolbar_actions.swap(0, 2);
    assert!(session.is_dirty());
    assert_eq!(fs::read_to_string(&path).unwrap(), source);

    session.cancel();
    assert!(!session.is_dirty());
    assert_eq!(session.draft().appearance.theme, SettingsTheme::Light);
    assert_eq!(fs::read_to_string(&path).unwrap(), source);

    // Defaults reset the draft only.
    session.reset_to_defaults();
    assert_eq!(
        session.draft().appearance.theme,
        SettingsTheme::FollowSystem
    );
    assert_eq!(session.draft().editor.tab_size, 4);
    assert_eq!(
        session.draft().appearance.toolbar_actions,
        Settings::default().appearance.toolbar_actions
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), source);

    // Deliberate Apply writes the draft and preserves compatible unknown fields.
    session.draft_mut().appearance.theme = SettingsTheme::Dark;
    session.apply().expect("apply writes the settings file");
    let saved = fs::read_to_string(&path).unwrap();
    assert!(saved.contains("future_root = \"keep me\""), "{saved}");
    assert!(saved.contains("future_editor = \"also keep\""), "{saved}");
    assert!(saved.contains("theme = \"dark\""), "{saved}");
    assert_eq!(session.status(), LoadStatus::Loaded);
    assert!(!session.needs_repair());
    let reloaded = load_from_path(&path);
    assert_eq!(reloaded.settings.appearance.theme, SettingsTheme::Dark);

    // A malformed file stays byte-for-byte untouched on load/cancel and is only
    // repaired by a deliberate Apply.
    let invalid_path = dir.join("invalid.toml");
    let invalid = b"version = 1\n[appearance\ntheme = \"dark\"\n";
    fs::write(&invalid_path, invalid).unwrap();
    let mut invalid_session = PreferencesSession::from_path(&invalid_path);
    assert_eq!(invalid_session.status(), LoadStatus::InvalidSyntax);
    assert!(invalid_session.recovered_from_invalid_file());
    assert_eq!(fs::read(&invalid_path).unwrap(), invalid);
    invalid_session.draft_mut().appearance.theme = SettingsTheme::Light;
    invalid_session.cancel();
    assert_eq!(fs::read(&invalid_path).unwrap(), invalid);
    invalid_session.draft_mut().appearance.theme = SettingsTheme::Light;
    invalid_session.apply().expect("explicit repair save");
    let repaired = load_from_path(&invalid_path);
    assert_eq!(repaired.status(), LoadStatus::Loaded);
    assert_eq!(repaired.settings.appearance.theme, SettingsTheme::Light);
}

#[test]
fn t098_toolbar_model_visibility_ordering_and_reset() {
    let registry = CommandRegistry::with_builtin();
    let mut settings = Settings::default();
    let mut model = ToolbarModel::from_settings(&settings, &registry);
    assert_eq!(
        model.visible_actions(),
        Settings::default().appearance.toolbar_actions
    );

    // Reorder and hide.
    assert!(model.move_up("save"));
    assert!(model.move_up("save"));
    let actions = model.visible_actions();
    assert_eq!(&actions[..3], ["save", "new-tab", "open"]);
    assert!(model.set_visible("validate", false));
    assert!(!model.visible_actions().contains(&"validate".to_owned()));
    model.show_toolbar = false;
    model.apply_to_settings(&mut settings);
    assert_eq!(settings.appearance.toolbar_actions, model.visible_actions());
    assert!(!settings.appearance.show_toolbar);

    // Reset restores order, visibility and the companion show flag.
    model.reset();
    assert!(model.show_toolbar);
    assert_eq!(
        model.visible_actions(),
        Settings::default().appearance.toolbar_actions
    );

    // A partially migrated profile with no toolbar key gets the built-in
    // toolbar, and an explicit empty list intentionally hides all buttons.
    let partial = load_from_str("version = 1\n[appearance]\ntheme = \"light\"\n");
    let partial_model = ToolbarModel::from_settings(&partial.settings, &registry);
    assert_eq!(
        partial_model.visible_actions(),
        Settings::default().appearance.toolbar_actions
    );
    let empty = load_from_str("version = 1\n[appearance]\ntoolbar_actions = []\n");
    let empty_model = ToolbarModel::from_settings(&empty.settings, &registry);
    assert!(empty_model.visible_actions().is_empty());
    assert!(!empty_model.entries().is_empty());
}

#[test]
fn t098_live_apply_cancel_restart_shortcuts_theme_toolbar_and_core_commands() {
    gtk_thread::run(|| {
        let dir = TempDir::new("live-apply");
        let path = dir.join("settings.toml");
        let source = r#"# keep this comment
version = 1
future_root = "kept"

[editor]
default_language = "xml"

[appearance]
theme = "light"
"#;
        fs::write(&path, source).unwrap();

        let window = gtk::Window::new();
        let shell = Shell::new(&window);
        crate::wiring::core::install_wiring(&shell);
        let wiring = install_with_path(&shell, &path);
        shell.present();
        pump();

        assert_eq!(
            shell.current().unwrap().engine().language(),
            Some(Language::Xml)
        );
        assert_eq!(
            shell
                .actions()
                .action_state("set-language")
                .and_then(|state| state.get::<String>()),
            Some("xml".to_owned())
        );

        assert_eq!(
            wiring.draft_settings().appearance.theme,
            SettingsTheme::Light
        );
        let controller = shell.theme_controller().expect("theme controller");
        assert_eq!(controller.mode(), ThemeMode::Light);
        assert_eq!(
            wiring.toolbar_actions(),
            Settings::default().appearance.toolbar_actions
        );
        assert_eq!(
            wiring.shortcut_binding("pretty-print").as_deref(),
            Some("<Control><Alt>f")
        );

        // Preview toolbar order, formatting shortcut and theme in the dialog.
        let dialog = wiring.open_dialog();
        pump();
        assert!(dialog.theme_dropdown().selected() == 1);
        assert!(wiring.move_toolbar_action_up("save"));
        assert!(wiring.move_toolbar_action_up("save"));
        let change = wiring
            .rebind_shortcut("pretty-print", "Ctrl+Shift+K")
            .unwrap();
        assert_eq!(change.current.as_deref(), Some("<Control><Shift>k"));
        dialog.select_theme(SettingsTheme::Dark);
        pump();
        assert_eq!(controller.mode(), ThemeMode::Dark);
        assert_eq!(
            wiring.shortcut_binding("pretty-print").as_deref(),
            Some("<Control><Shift>k")
        );
        assert_eq!(
            toolbar_action_names(&shell),
            wiring.toolbar_actions(),
            "toolbar preview matches the draft order"
        );
        assert!(dialog
            .diagnostics_text()
            .contains(&path.display().to_string()));

        // Cancel via the real dialog button: previews revert, disk untouched.
        dialog.cancel_button().emit_clicked();
        pump();
        dialog.window().destroy();
        pump();
        assert!(wiring.dialog().is_none());
        assert_eq!(
            wiring.toolbar_actions(),
            Settings::default().appearance.toolbar_actions
        );
        assert_eq!(
            wiring.shortcut_binding("pretty-print").as_deref(),
            Some("<Control><Alt>f")
        );
        assert_eq!(controller.mode(), ThemeMode::Light);
        assert_eq!(fs::read_to_string(&path).unwrap(), source);
        assert_eq!(toolbar_action_names(&shell), wiring.toolbar_actions());

        // Make the changes again and Apply.
        assert!(wiring.move_toolbar_action_up("save"));
        assert!(wiring.move_toolbar_action_up("save"));
        wiring
            .rebind_shortcut("pretty-print", "Ctrl+Shift+K")
            .unwrap();
        wiring.preview_theme(SettingsTheme::Dark);
        wiring.apply().expect("apply preferences");
        let saved = fs::read_to_string(&path).unwrap();
        assert!(saved.contains("# keep this comment"), "{saved}");
        assert!(saved.contains("future_root = \"kept\""), "{saved}");
        assert!(saved.contains("theme = \"dark\""), "{saved}");
        assert!(saved.contains("toolbar_actions"), "{saved}");
        assert!(saved.contains("pretty-print"), "{saved}");
        let saved_settings = load_from_path(&path).settings;
        assert_eq!(
            saved_settings.appearance.toolbar_actions,
            [
                "save",
                "new-tab",
                "open",
                "undo",
                "redo",
                "pretty-print",
                "validate"
            ]
            .map(String::from)
            .to_vec()
        );
        assert_eq!(
            saved_settings.keyboard.shortcut_override("pretty-print"),
            Some("<Control><Shift>k")
        );

        // Restart: a fresh shell reads only the applied values.
        window.destroy();
        drop(controller);
        drop(shell);
        let window2 = gtk::Window::new();
        let shell2 = Shell::new(&window2);
        crate::wiring::core::install_wiring(&shell2);
        let wiring2 = install_with_path(&shell2, &path);
        shell2.present();
        pump();
        assert_eq!(
            wiring2.draft_settings().appearance.theme,
            SettingsTheme::Dark
        );
        assert_eq!(shell2.theme_controller().unwrap().mode(), ThemeMode::Dark);
        assert_eq!(
            wiring2.shortcut_binding("pretty-print").as_deref(),
            Some("<Control><Shift>k")
        );
        assert_eq!(
            wiring2.toolbar_actions(),
            [
                "save",
                "new-tab",
                "open",
                "undo",
                "redo",
                "pretty-print",
                "validate"
            ]
            .map(String::from)
            .to_vec()
        );
        assert_eq!(toolbar_action_names(&shell2), wiring2.toolbar_actions());
        assert!(wiring2.shortcut_binding("save").as_deref() == Some("<Control>s"));
        // Core commands remain reachable in menus and through the registry.
        for action in [
            "win.preferences",
            "win.save",
            "win.pretty-print",
            "win.minify",
            "win.validate",
        ] {
            assert!(
                menu_has_action(shell2.menu_model().upcast_ref(), action),
                "missing menu action {action}"
            );
        }
        let tab = shell2.current().unwrap();
        assert!(tab.engine().set_language(Some(Language::Json)));
        tab.engine().load("{\"a\":1}");
        window2
            .activate_action("win.pretty-print", None)
            .expect("pretty-print action");
        pump();
        assert_eq!(tab.engine().text(), "{\n  \"a\": 1\n}");
        assert!(shell2.actions().lookup_action("preferences").is_some());

        window2.destroy();
        drop(shell2);
    });
}

#[test]
fn t098_live_dialog_defaults_apply_cancel_buttons() {
    gtk_thread::run(|| {
        let dir = TempDir::new("dialog-buttons");
        let path = dir.join("settings.toml");
        let window = gtk::Window::new();
        let shell = Shell::new(&window);
        crate::wiring::core::install_wiring(&shell);
        let wiring = install_with_path(&shell, &path);
        shell.present();
        pump();

        let dialog = wiring.open_dialog();
        pump();
        dialog.select_theme(SettingsTheme::Dark);
        dialog.default_language_dropdown().set_selected(3);
        assert_eq!(wiring.draft_settings().editor.default_language, "xml");
        assert_eq!(shell.theme_controller().unwrap().mode(), ThemeMode::Dark);
        wiring.move_toolbar_action_up("save");
        dialog.reset_toolbar_button().emit_clicked();
        pump();
        assert_eq!(
            wiring.toolbar_actions(),
            Settings::default().appearance.toolbar_actions
        );
        wiring.move_toolbar_action_up("save");
        dialog.cancel_button().emit_clicked();
        pump();
        dialog.window().destroy();
        pump();
        assert!(wiring.dialog().is_none());
        assert_eq!(
            shell.theme_controller().unwrap().mode(),
            ThemeMode::FollowSystem
        );
        assert_eq!(
            wiring.toolbar_actions(),
            Settings::default().appearance.toolbar_actions
        );
        assert!(!path.exists(), "Cancel must not create or write settings");
        assert_eq!(wiring.draft_settings().editor.default_language, "auto");

        let dialog = wiring.open_dialog();
        pump();
        wiring.move_toolbar_action_up("save");
        dialog.defaults_control().emit_clicked();
        pump();
        assert_eq!(
            wiring.toolbar_actions(),
            Settings::default().appearance.toolbar_actions
        );
        assert_eq!(
            wiring.draft_settings().appearance.theme,
            SettingsTheme::FollowSystem
        );
        assert!(!path.exists(), "Defaults alone must not write settings");
        dialog.default_language_dropdown().set_selected(4);
        assert_eq!(shell.new_tab().engine().language(), None);
        dialog.apply_button().emit_clicked();
        pump();
        assert!(path.exists(), "Apply writes the settings file");
        assert!(
            load_from_path(&path).settings.appearance.toolbar_actions
                == Settings::default().appearance.toolbar_actions
        );
        assert_eq!(
            load_from_path(&path).settings.appearance.theme,
            SettingsTheme::FollowSystem
        );
        assert!(dialog.status_text().contains("applied"));
        assert_eq!(
            load_from_path(&path).settings.editor.default_language,
            "rust"
        );
        assert_eq!(shell.new_tab().engine().language(), Some(Language::Rust));
        assert_eq!(
            shell
                .actions()
                .action_state("set-language")
                .and_then(|state| state.get::<String>()),
            Some("rust".to_owned())
        );

        // A subsequent close after Apply keeps the applied baseline.
        dialog.window().close();
        pump();
        assert!(wiring.dialog().is_none());
        assert!(path.exists());
        window.destroy();
        drop(shell);
    });
}

#[test]
fn t098_live_macros_record_replay_undo_guard_readonly_and_cancel() {
    gtk_thread::run(|| {
        let dir = TempDir::new("macros");
        let path = dir.join("settings.toml");
        let window = gtk::Window::new();
        let shell = Shell::new(&window);
        crate::wiring::core::install_wiring(&shell);
        let wiring = install_with_path(&shell, &path);
        shell.present();
        pump();

        let tab = shell.current().unwrap();
        assert!(tab.engine().set_language(Some(Language::Json)));
        let original = "{\n  \"a\": 1,\n\n  \"b\": 2\n}\n";
        tab.engine().load(original);

        wiring.start_macro_recording().unwrap();
        window
            .activate_action("win.pretty-print", None)
            .expect("pretty-print action");
        window
            .activate_action("win.minify", None)
            .expect("minify action");
        let macro_ = wiring.stop_macro_recording("cleanup").unwrap();
        assert_eq!(macro_.action_names(), vec!["pretty-print", "minify"]);
        assert_eq!(wiring.macro_names(), vec!["cleanup".to_string()]);

        tab.engine().load(original);
        let outcome = wiring.replay_macro_now("cleanup", 1).unwrap();
        assert_eq!(outcome.edits, 1, "whole replay run is committed once");
        assert!(outcome.text_changed);
        let replayed = tab.engine().text();
        assert_ne!(replayed, original);
        assert!(tab.engine().undo());
        assert_eq!(tab.engine().text(), original, "one undo reverses the run");
        assert!(!tab.engine().undo());

        // Replay always targets the active document, never an inactive tab.
        let before_tab = tab.engine().text();
        let other = shell.new_tab();
        assert!(other.engine().set_language(Some(Language::Json)));
        other.engine().load("{\n  \"z\": 2\n}\n");
        shell.show_tab(&other);
        pump();
        wiring.replay_macro_now("cleanup", 1).unwrap();
        assert_eq!(tab.engine().text(), before_tab);
        assert_eq!(other.engine().text(), "{\"z\":2}");

        // Switching the active document during a repeated replay refuses the
        // next step before touching the target document.
        shell.show_tab(&tab);
        pump();
        let before_switch = tab.engine().text();
        wiring.start_macro_replay("cleanup", 3).unwrap();
        shell.show_tab(&other);
        pump();
        let outcome = wiring.last_macro_outcome().unwrap();
        assert!(
            matches!(outcome, Err(MacroError::WrongDocument { .. })),
            "{outcome:?}"
        );
        assert_eq!(tab.engine().text(), before_switch);
        shell.show_tab(&tab);
        pump();

        // Read-only guard.
        let before = tab.engine().text();
        tab.set_read_only(true);
        let error = wiring.replay_macro_now("cleanup", 1).unwrap_err();
        assert_eq!(error, MacroError::ReadOnly);
        assert_eq!(tab.engine().text(), before);
        tab.set_read_only(false);

        // Cancellation before a run leaves the document unchanged.
        let cancel = Cancellation::default();
        cancel.cancel();
        let error = wiring
            .replay_macro_with_cancellation("cleanup", 3, cancel)
            .unwrap_err();
        assert!(
            matches!(
                error,
                MacroError::Cancelled {
                    completed_runs: 0,
                    repetitions: 3
                }
            ),
            "{error:?}"
        );
        assert_eq!(tab.engine().text(), before);

        // Explicit library save + restart persistence for the saved macro.
        wiring.save_macro_library_now().unwrap();
        window.destroy();
        drop(shell);
        let window2 = gtk::Window::new();
        let shell2 = Shell::new(&window2);
        let wiring2 = install_with_path(&shell2, &path);
        assert_eq!(wiring2.macro_names(), vec!["cleanup".to_string()]);
        window2.destroy();
        drop(shell2);
    });
}

#[test]
fn t098_live_user_commands_explicit_direct_args_output_bounds_failure_timeout_cancel() {
    gtk_thread::run(|| {
        let dir = TempDir::new("commands");
        let path = dir.join("settings.toml");
        let marker = dir.join("launched.txt");
        let sh = existing_program(&["/bin/sh", "/usr/bin/sh", "sh"]);
        let mut settings = Settings::default();
        settings.tools.user_commands = vec![
            SettingsUserCommand {
                id: "echo".into(),
                label: "Echo".into(),
                program: sh.clone(),
                args: vec![
                    "-c".into(),
                    "printf '%s' \"$1\"".into(),
                    "sh".into(),
                    "Türkçe şehir".into(),
                ],
                timeout_ms: 2_000,
                max_output_bytes: 1024,
            },
            SettingsUserCommand {
                id: "trigger".into(),
                label: "Trigger".into(),
                program: sh.clone(),
                args: vec![
                    "-c".into(),
                    "printf ran > \"$1\"".into(),
                    "sh".into(),
                    marker.to_string_lossy().into_owned(),
                ],
                timeout_ms: 2_000,
                max_output_bytes: 1024,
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
                max_output_bytes: 64,
            },
        ];
        settings.save_to(&path).unwrap();

        let window = gtk::Window::new();
        let shell = Shell::new(&window);
        crate::wiring::core::install_wiring(&shell);
        let wiring = install_with_path(&shell, &path);
        shell.present();
        pump();

        // Installing/opening documents never launches a configured command.
        let tab = shell.current().unwrap();
        tab.engine().load("document body\n");
        pump();
        assert!(!marker.exists());
        assert!(wiring.last_user_command_report().is_none());

        // Menu entries exist and explicitly launch the selected command.
        assert!(menu_has_action(
            shell.menu_model().upcast_ref(),
            "win.user-command"
        ));
        window
            .activate_action("win.user-command", Some(&"echo".to_string().to_variant()))
            .expect("user-command action");
        let report = wait_for_report(&wiring, "echo");
        assert!(report.is_success(), "{:?}", report.result);
        assert_eq!(report.stdout_text(), Some("Türkçe şehir"));
        assert!(shell.status_label().text().contains("Command Echo"));

        window
            .activate_action(
                "win.user-command",
                Some(&"trigger".to_string().to_variant()),
            )
            .unwrap();
        let report = wait_for_report(&wiring, "trigger");
        assert!(report.is_success());
        assert!(marker.exists(), "explicit action launched the command");
        assert_eq!(fs::read_to_string(&marker).unwrap().trim(), "ran");

        // Failure surfaces status and bounded stderr.
        window
            .activate_action("win.user-command", Some(&"fail".to_string().to_variant()))
            .unwrap();
        let report = wait_for_report(&wiring, "fail");
        assert!(!report.is_success());
        assert!(report.status_message().contains("status 7"));
        assert_eq!(report.stderr_text().map(str::trim), Some("err"));
        assert!(shell.status_label().text().contains("status 7"));
        assert!(shell.status_label().has_css_class("error"));

        // Runtime is bounded and reported.
        window
            .activate_action(
                "win.user-command",
                Some(&"timeout".to_string().to_variant()),
            )
            .unwrap();
        let report = wait_for_report(&wiring, "timeout");
        assert!(report.is_timed_out(), "{:?}", report.result);
        assert!(report.status_message().contains("timed out"));
        assert!(shell.status_label().text().contains("timed out"));

        // Output retention is bounded by max_output_bytes.
        window
            .activate_action(
                "win.user-command",
                Some(&"bounded".to_string().to_variant()),
            )
            .unwrap();
        let report = wait_for_report(&wiring, "bounded");
        assert!(report.is_success());
        let result = report.result.as_ref().unwrap();
        assert!(result.stdout.truncated);
        assert!(result.stdout.text.len() <= 64);
        assert!(shell.status_label().text().contains("truncated"));

        // Cancellation reaches the running worker and surfaces as cancelled.
        window
            .activate_action("win.user-command", Some(&"cancel".to_string().to_variant()))
            .unwrap();
        wait_until("cancel command running", || {
            wiring.has_running_user_command()
        });
        assert!(wiring.cancel_user_commands() >= 1);
        let report = wait_for_report(&wiring, "cancel");
        assert!(report.is_cancelled(), "{:?}", report.result);
        assert!(shell.status_label().text().contains("cancelled"));

        // The legacy helper still runs the same direct invocation path.
        let blocking = wiring.run_user_command_blocking("echo").unwrap();
        assert_eq!(blocking.stdout_text(), Some("Türkçe şehir"));

        window.destroy();
        drop(shell);
    });
}

#[test]
fn t098_live_preferences_reachable_on_large_viewer_and_macro_refuses_placeholder() {
    gtk_thread::run(|| {
        let dir = TempDir::new("large-view");
        let settings_path = dir.join("settings.toml");
        let large_path = dir.join("large.txt");
        fs::write(&large_path, "large line\n".repeat(40)).unwrap();

        let window = gtk::Window::new();
        let shell = Shell::new(&window);
        let policy = crate::wiring::performance::PerformancePolicy {
            large_view_bytes: 32,
            large_file_bytes: 32,
            async_open: rustpad_storage::async_open::AsyncOpenLimits {
                large_view_bytes: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        crate::wiring::performance::install_performance_with(&shell, policy);
        crate::wiring::core::install_wiring(&shell);
        let wiring = install_with_path(&shell, &settings_path);
        shell.present();
        pump();

        let tab = shell.open_path(&large_path).unwrap();
        assert!(tab.is_large_view(), "file opens in the read-only viewer");
        shell.show_tab(&tab);
        pump();
        assert!(!tab.has_editor_document());

        // Window-wide preferences remain reachable while the viewer tab is active.
        window
            .activate_action("win.preferences", None)
            .expect("preferences action");
        pump();
        assert!(wiring.dialog().is_some());
        let dialog = wiring.dialog().unwrap();
        dialog.select_theme(SettingsTheme::Dark);
        assert_eq!(shell.theme_controller().unwrap().mode(), ThemeMode::Dark);
        dialog.cancel_button().emit_clicked();
        pump();
        dialog.window().destroy();
        pump();

        // Document macro replay refuses the viewer's hidden placeholder buffer.
        let placeholder_before = tab.engine().text();
        let error = wiring.replay_macro_now("anything", 1).unwrap_err();
        assert_eq!(error, MacroError::ReadOnly);
        assert_eq!(tab.engine().text(), placeholder_before);
        assert!(shell
            .status_label()
            .text()
            .contains("not available in the read-only large-file viewer"));

        window.destroy();
        drop(shell);
    });
}

#[test]
fn t098_formatter_toggles_and_editor_draft_preview_are_reversible() {
    gtk_thread::run(|| {
        let dir = TempDir::new("view-preview");
        let path = dir.join("settings.toml");
        let window = gtk::Window::new();
        let shell = Shell::new(&window);
        crate::wiring::core::install_wiring(&shell);
        let wiring = install_with_path(&shell, &path);
        shell.present();
        pump();

        let tab = shell.current().unwrap();
        assert!(tab.engine().view().shows_line_numbers());
        assert!(tab.engine().buffer().is_highlight_syntax());
        assert_eq!(
            tab.engine().view().smart_home_end(),
            sourceview5::SmartHomeEndType::Before
        );

        wiring.update_editor(|editor| {
            editor.show_line_numbers = false;
            editor.syntax_highlighting = false;
            editor.word_wrap = true;
            editor.tab_size = 2;
            editor.show_whitespace = true;
            editor.bracket_matching = true;
            editor.smart_home = false;
        });
        assert!(!tab.engine().view().shows_line_numbers());
        assert!(!tab.engine().buffer().is_highlight_syntax());
        assert!(rustpad_editor::display::wrap_enabled(tab.engine().view()));
        assert_eq!(tab.engine().view().tab_width(), 2);
        assert_eq!(
            tab.engine().view().smart_home_end(),
            sourceview5::SmartHomeEndType::Disabled
        );
        tab.split(rustpad_editor::split::SplitOrientation::Horizontal)
            .unwrap();
        let split = tab.split_workspace().unwrap();
        for pane in split.panes() {
            assert_eq!(pane.view().tab_width(), 2);
            assert_eq!(
                pane.view().smart_home_end(),
                sourceview5::SmartHomeEndType::Disabled
            );
        }
        assert!(rustpad_editor::markers::whitespace_visible(
            tab.engine().view()
        ));
        assert!(rustpad_editor::markers::bracket_matching_enabled(
            tab.engine().buffer()
        ));
        assert_eq!(
            shell
                .actions()
                .action_state("syntax-highlighting")
                .and_then(|state| state.get::<bool>()),
            Some(false)
        );

        wiring.set_formatter_enabled(FormatterKind::Json, false);
        wiring.set_font("Monospace", 16);
        wiring.set_show_toolbar(false);
        assert!(!shell.toolbar().is_visible());
        assert!(menu_has_action(
            shell.menu_model().upcast_ref(),
            "win.pretty-print"
        ));
        assert!(!wiring.draft_settings().tools.json_formatter);
        assert_eq!(wiring.draft_settings().appearance.font_size, 16);
        assert!(!path.exists());

        wiring.cancel();
        assert!(tab.engine().view().shows_line_numbers());
        assert!(tab.engine().buffer().is_highlight_syntax());
        assert!(!rustpad_editor::display::wrap_enabled(tab.engine().view()));
        assert_eq!(tab.engine().view().tab_width(), 4);
        assert_eq!(
            tab.engine().view().smart_home_end(),
            sourceview5::SmartHomeEndType::Before
        );
        for pane in split.panes() {
            assert_eq!(pane.view().tab_width(), 4);
            assert_eq!(
                pane.view().smart_home_end(),
                sourceview5::SmartHomeEndType::Before
            );
        }
        assert!(shell.toolbar().is_visible());
        assert!(wiring.draft_settings().tools.json_formatter);
        assert_eq!(wiring.draft_settings().appearance.font_size, 13);
        assert!(!path.exists());

        window.destroy();
        drop(shell);
    });
}

#[test]
fn committed_formatter_settings_gate_routed_actions_and_macro_replay() {
    gtk_thread::run(|| {
        use rustpad_editor::macros::MacroCommand;

        let dir = TempDir::new("formatter-state");
        let window = gtk::Window::new();
        let shell = Shell::new(&window);
        let wiring = install_with_path(&shell, dir.join("settings.toml"));
        let original = "{\"name\":1}";
        let tab = shell.current().unwrap();
        tab.engine().load(original);
        assert!(tab.engine().set_language(Some(Language::Xml)));
        wiring.set_formatter_enabled(FormatterKind::Json, false);
        wiring.update_editor(|editor| editor.default_language = "xml".to_owned());
        wiring.apply().unwrap();
        for action in ["win.pretty-print", "win.minify", "win.validate"] {
            window.activate_action(action, None).unwrap();
            assert_eq!(tab.engine().text(), original);
            assert!(shell
                .status_label()
                .label()
                .contains("JSON formatter is disabled"));
        }
        let new_tab = shell.new_tab();
        assert_eq!(new_tab.engine().language(), Some(Language::Xml));
        new_tab.engine().load("<root><child/></root>");
        window.activate_action("win.pretty-print", None).unwrap();
        assert!(new_tab.engine().text().contains('\n'));

        assert!(new_tab.engine().set_language(Some(Language::Json)));
        new_tab.engine().load(original);
        wiring
            .save_macro(
                "format",
                vec![MacroCommand::from_action_name("pretty-print").unwrap()],
            )
            .unwrap();
        let _ = wiring.replay_macro_now("format", 1);
        assert_eq!(new_tab.engine().text(), original);
        wiring.set_formatter_enabled(FormatterKind::Json, true);
        wiring.apply().unwrap();
        assert!(wiring.replay_macro_now("format", 1).unwrap().text_changed);
        assert!(new_tab.engine().text().contains('\n'));
        window.destroy();
        pump();
    });
}

#[test]
fn macro_recording_survives_preferences_cancel_and_last_replay_skips_deleted_names() {
    gtk_thread::run(|| {
        use rustpad_editor::macros::MacroCommand;

        let dir = TempDir::new("macro-lifecycle");
        let window = gtk::Window::new();
        let shell = Shell::new(&window);
        let wiring = install_with_path(&shell, dir.join("settings.toml"));
        let tab = shell.current().unwrap();
        assert!(tab.engine().set_language(Some(Language::Json)));
        let document = "{\"a\":1}";
        tab.engine().load(document);
        wiring
            .save_macro(
                "format",
                vec![MacroCommand::from_action_name("pretty-print").unwrap()],
            )
            .unwrap();
        wiring.apply().unwrap();

        window.activate_action("win.macro-record", None).unwrap();
        window.activate_action("win.pretty-print", None).unwrap();
        let dialog = wiring.open_dialog();
        assert!(wiring.delete_macro("format"));
        dialog.cancel_button().emit_clicked();
        pump();
        assert!(wiring.macro_is_recording());
        assert!(wiring.macro_entry("format").is_some());
        window.activate_action("win.macro-record", None).unwrap();
        assert!(!wiring.macro_is_recording());
        let last = wiring.last_macro_name().unwrap();
        assert_ne!(last, "format");
        assert_eq!(
            wiring.macro_entry(&last).unwrap().action_names(),
            vec!["pretty-print"]
        );

        assert!(wiring.delete_macro(&last));
        assert_eq!(wiring.last_macro_name().as_deref(), Some("format"));
        wiring.cancel();
        assert_eq!(wiring.last_macro_name().as_deref(), Some(last.as_str()));
        assert!(wiring.delete_macro(&last));
        wiring.apply().unwrap();
        tab.engine().load(document);
        window.activate_action("win.macro-replay", None).unwrap();
        assert_ne!(tab.engine().text(), document);
        window.destroy();
        pump();
    });
}

#[test]
fn user_command_editor_enforces_the_settings_file_limits() {
    gtk_thread::run(|| {
        use rustpad_settings::config::MAX_USER_COMMANDS;

        let dir = TempDir::new("command-limits");
        let path = dir.join("settings.toml");
        let window = gtk::Window::new();
        let shell = Shell::new(&window);
        let wiring = install_with_path(&shell, &path);
        let dialog = wiring.open_dialog();
        dialog.command_id_entry().set_text(&"x".repeat(129));
        dialog.command_program_entry().set_text("/usr/bin/printf");
        dialog.add_command_button().emit_clicked();
        assert!(dialog.command_message_text().contains("128 bytes"));
        assert!(wiring.user_commands().is_empty());
        dialog.cancel_button().emit_clicked();
        pump();

        let command = |id| SettingsUserCommand {
            id,
            label: "".to_owned(),
            program: "/usr/bin/printf".to_owned(),
            args: vec!["İzmir".to_owned()],
            timeout_ms: 2_000,
            max_output_bytes: 4096,
        };
        let mut oversized = command("oversized".to_owned());
        oversized.args[0] = "x".repeat(64 * 1024 + 1);
        assert!(wiring.upsert_user_command(oversized).is_err());
        for index in 0..MAX_USER_COMMANDS {
            wiring
                .upsert_user_command(command(format!("command-{index}")))
                .unwrap();
        }
        assert!(wiring
            .upsert_user_command(command("too-many".to_owned()))
            .is_err());
        let mut replacement = command("command-0".to_owned());
        replacement.label = "Changed".to_owned();
        wiring.upsert_user_command(replacement).unwrap();
        wiring.apply().unwrap();
        let reloaded = load_from_path(&path);
        assert_eq!(reloaded.status(), LoadStatus::Loaded);
        assert_eq!(
            reloaded.settings().tools.user_commands,
            wiring.user_commands()
        );
        assert_eq!(reloaded.settings().tools.user_commands[0].label, "Changed");
        window.destroy();
        pump();
    });
}

#[test]
fn t098_window_recording_commits_only_the_recorded_macro_and_replay_stays_bounded() {
    gtk_thread::run(|| {
        use rustpad_editor::macros::{MacroCommand, MacroLibrary, MAX_REPETITIONS};

        let dir = TempDir::new("macro-commit");
        let window = gtk::Window::new();
        let shell = Shell::new(&window);
        let wiring = install_with_path(&shell, dir.join("settings.toml"));
        let format = MacroCommand::from_action_name("pretty-print").unwrap();
        wiring.save_macro("macro-1", vec![format]).unwrap();
        wiring.apply().unwrap();
        let tab = shell.current().unwrap();
        tab.engine().set_language(Some(Language::Json));
        tab.engine().load("[1,2]");
        shell.present();
        let dialog = wiring.open_dialog();
        assert!(wiring.delete_macro("macro-1"));
        wiring.save_macro("pending", vec![format]).unwrap();
        window.activate_action("win.macro-record", None).unwrap();
        window.activate_action("win.pretty-print", None).unwrap();
        window.activate_action("win.macro-record", None).unwrap();

        let disk = MacroLibrary::load_from_path(dir.join("macros.txt")).unwrap();
        assert_eq!(disk.names(), vec!["macro-1", "macro-2"]);
        assert_eq!(wiring.macro_names(), vec!["macro-2", "pending"]);
        dialog.cancel_button().emit_clicked();
        pump();
        assert_eq!(wiring.macro_names(), vec!["macro-1", "macro-2"]);

        let version = tab.engine().version();
        for requested in [0, MAX_REPETITIONS + 1] {
            assert_eq!(
                wiring.start_macro_replay("macro-1", requested),
                Err(MacroError::InvalidRepetitions {
                    requested,
                    max: MAX_REPETITIONS
                })
            );
        }
        assert!(!wiring.macro_is_replaying());
        assert_eq!(tab.engine().version(), version);
        wiring.start_macro_replay("macro-1", 5).unwrap();
        assert!(matches!(
            wiring.start_macro_replay("macro-1", 1),
            Err(MacroError::Apply(message)) if message.contains("already running")
        ));
        assert!(matches!(
            wiring.replay_macro_now("macro-1", 1),
            Err(MacroError::Apply(message)) if message.contains("already running")
        ));
        assert_eq!(tab.engine().version(), version);
        assert!(wiring.cancel_macro_replay());
        window.destroy();
        pump();
    });
}

#[test]
fn t098_command_edit_and_toolbar_reset_preserve_existing_profile_data() {
    gtk_thread::run(|| {
        let dir = TempDir::new("preserve-profile");
        let path = dir.join("settings.toml");
        let mut settings = Settings::default();
        settings.appearance.toolbar_actions = vec![
            "save".to_owned(),
            "save-as".to_owned(),
            "future-action".to_owned(),
        ];
        settings
            .keyboard
            .set_shortcut("future-shortcut", "Ctrl+Shift+F12");
        let args = vec![
            "".to_owned(),
            "one\ntwo".to_owned(),
            r"\n".to_owned(),
            "".to_owned(),
        ];
        settings.tools.user_commands.push(SettingsUserCommand {
            id: "literal".to_owned(),
            label: "Literal".to_owned(),
            program: "/usr/bin/printf".to_owned(),
            args: args.clone(),
            timeout_ms: 2_000,
            max_output_bytes: 4096,
        });
        settings.save_to(&path).unwrap();
        let window = gtk::Window::new();
        let shell = Shell::new(&window);
        let wiring = install_with_path(&shell, &path);
        shell.present();
        let dialog = wiring.open_dialog();
        let row = dialog.commands_box().first_child().unwrap();
        let edit = std::iter::successors(row.first_child(), |widget| widget.next_sibling())
            .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
            .find(|button| button.label().as_deref() == Some("Edit"))
            .unwrap();
        edit.emit_clicked();
        dialog.command_label_entry().set_text("Renamed");
        dialog.add_command_button().emit_clicked();
        assert_eq!(wiring.user_commands()[0].args, args);
        dialog.reset_toolbar_button().emit_clicked();
        assert!(!toolbar_action_names(&shell)
            .iter()
            .any(|action| action == "future-action"));
        dialog.apply_button().emit_clicked();
        let reloaded = load_from_path(&path);
        assert_eq!(reloaded.status(), LoadStatus::Loaded);
        assert_eq!(reloaded.settings().tools.user_commands[0].args, args);
        assert_eq!(reloaded.settings().tools.user_commands[0].label, "Renamed");
        for action in ["save-as", "future-action"] {
            assert!(reloaded
                .settings()
                .appearance
                .toolbar_actions
                .iter()
                .any(|saved| saved == action));
        }
        dialog.defaults_button().emit_clicked();
        dialog.apply_button().emit_clicked();
        let defaults = load_from_path(&path);
        for action in ["save-as", "future-action"] {
            assert!(defaults
                .settings()
                .appearance
                .toolbar_actions
                .iter()
                .any(|saved| saved == action));
        }
        assert_eq!(
            defaults
                .settings()
                .keyboard
                .shortcut_override("future-shortcut"),
            Some("Ctrl+Shift+F12")
        );
        window.destroy();
        pump();
    });
}

const CUSTOM_THEME_TOML: &str = r##"version = 1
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

#[test]
fn t098_live_custom_theme_updates_two_buffers_and_invalid_edit_preserves_active() {
    gtk_thread::run(|| {
        let dir = TempDir::new("custom-theme");
        let settings_path = dir.join("settings.toml");
        let theme_path = dir.join("theme.toml");
        let window = gtk::Window::new();
        let shell = Shell::new(&window);
        crate::wiring::core::install_wiring(&shell);
        let wiring = install_with_path(&shell, &settings_path);
        shell.present();
        pump();

        let tab1 = shell.current().unwrap();
        tab1.engine().load("fn one() {}\n");
        tab1.engine().buffer().set_modified(false);
        let tab2 = shell.new_tab();
        tab2.engine().load("fn two() {}\n");
        tab2.engine().buffer().set_modified(false);
        pump();
        assert!(!tab1.is_dirty());
        assert!(!tab2.is_dirty());

        window
            .activate_action("win.preferences", None)
            .expect("preferences action");
        pump();
        let dialog = wiring.dialog().expect("preferences dialog");
        let panel = dialog.custom_theme_panel();
        assert_eq!(
            dialog
                .custom_theme_preview_button()
                .label()
                .map(|label| label.to_string())
                .as_deref(),
            Some("Preview Custom Theme")
        );
        assert_eq!(
            dialog
                .custom_theme_apply_button()
                .label()
                .map(|label| label.to_string())
                .as_deref(),
            Some("Apply Custom Theme")
        );
        dialog.set_custom_theme_text(CUSTOM_THEME_TOML);

        // Isolated preview renders without changing the active theme or buffers.
        let builtin1 = tab1
            .engine()
            .buffer()
            .style_scheme()
            .unwrap()
            .id()
            .to_string();
        let builtin2 = tab2
            .engine()
            .buffer()
            .style_scheme()
            .unwrap()
            .id()
            .to_string();
        dialog.custom_theme_preview_button().emit_clicked();
        pump();
        assert!(panel.has_preview(), "custom preview widget is shown");
        assert!(wiring.custom_theme_active().is_none());
        assert_eq!(
            tab1.engine()
                .buffer()
                .style_scheme()
                .unwrap()
                .id()
                .to_string(),
            builtin1
        );
        assert_eq!(
            tab2.engine()
                .buffer()
                .style_scheme()
                .unwrap()
                .id()
                .to_string(),
            builtin2
        );

        // Explicit apply updates both real editor buffers and persists the
        // profile theme.toml without editing either document.
        dialog.custom_theme_apply_button().emit_clicked();
        pump();
        let active = wiring.custom_theme_active().expect("custom theme active");
        assert_eq!(active.id, "sea-glass");
        let scheme1 = tab1
            .engine()
            .buffer()
            .style_scheme()
            .unwrap()
            .id()
            .to_string();
        let scheme2 = tab2
            .engine()
            .buffer()
            .style_scheme()
            .unwrap()
            .id()
            .to_string();
        assert!(
            scheme1.starts_with("rustpad-custom-sea-glass-"),
            "{scheme1}"
        );
        assert_eq!(scheme1, scheme2);
        assert_ne!(scheme1, builtin1);
        assert!(wiring
            .custom_theme_css()
            .unwrap()
            .contains("background-color: #102030;"));
        assert_eq!(fs::read_to_string(&theme_path).unwrap(), CUSTOM_THEME_TOML);
        assert_eq!(tab1.engine().text(), "fn one() {}\n");
        assert_eq!(tab2.engine().text(), "fn two() {}\n");
        assert!(!tab1.engine().buffer().is_modified());
        assert!(!tab2.engine().buffer().is_modified());
        assert!(!tab1.is_dirty());
        assert!(!tab2.is_dirty());
        assert!(dialog.custom_theme_status_text().contains("Applied"));

        // Invalid TOML reports the field and preserves the active theme, both
        // buffer schemes, clean documents and the saved file byte-for-byte.
        let invalid =
            CUSTOM_THEME_TOML.replace("background = \"#102030\"", "background = \"#12345\"");
        dialog.set_custom_theme_text(&invalid);
        dialog.custom_theme_apply_button().emit_clicked();
        pump();
        assert!(
            dialog
                .custom_theme_status_text()
                .contains("editor.background"),
            "{}",
            dialog.custom_theme_status_text()
        );
        assert!(panel.status_is_error());
        assert_eq!(wiring.custom_theme_active(), Some(active));
        assert_eq!(
            tab1.engine()
                .buffer()
                .style_scheme()
                .unwrap()
                .id()
                .to_string(),
            scheme1
        );
        assert_eq!(
            tab2.engine()
                .buffer()
                .style_scheme()
                .unwrap()
                .id()
                .to_string(),
            scheme2
        );
        assert_eq!(fs::read_to_string(&theme_path).unwrap(), CUSTOM_THEME_TOML);
        assert_eq!(tab1.engine().text(), "fn one() {}\n");
        assert!(!tab1.is_dirty());
        assert!(!tab2.is_dirty());

        // Restore Built-in removes the profile override and reapplies the
        // currently selected built-in theme to both buffers.
        dialog.custom_theme_restore_button().emit_clicked();
        pump();
        assert!(wiring.custom_theme_active().is_none());
        assert!(!theme_path.exists());
        let fallback =
            crate::appearance::style_scheme_for_mode(shell.theme_controller().unwrap().effective())
                .unwrap()
                .id()
                .to_string();
        assert_eq!(
            tab1.engine()
                .buffer()
                .style_scheme()
                .unwrap()
                .id()
                .to_string(),
            fallback
        );
        assert_eq!(
            tab2.engine()
                .buffer()
                .style_scheme()
                .unwrap()
                .id()
                .to_string(),
            fallback
        );
        assert!(dialog.custom_theme_status_text().contains("Restored"));
        assert_eq!(tab1.engine().text(), "fn one() {}\n");
        assert!(!tab1.is_dirty());

        // Normal Preferences Cancel still discards uncommitted previews and
        // leaves settings.toml untouched.
        dialog.select_theme(SettingsTheme::Dark);
        assert_eq!(shell.theme_controller().unwrap().mode(), ThemeMode::Dark);
        dialog.cancel_button().emit_clicked();
        pump();
        dialog.window().destroy();
        pump();
        assert!(wiring.dialog().is_none());
        assert_eq!(
            shell.theme_controller().unwrap().mode(),
            ThemeMode::FollowSystem
        );
        assert!(!settings_path.exists());

        window.destroy();
        drop(shell);
    });
}

#[test]
fn t098_macro_save_failure_reports_that_preferences_were_saved() {
    gtk_thread::run(|| {
        let dir = TempDir::new("macro-save-failure");
        let settings_path = dir.join("settings.toml");
        let macro_path = dir.join("macros.txt");
        fs::create_dir(&macro_path).unwrap();
        let window = gtk::Window::new();
        let shell = Shell::new(&window);
        let wiring = install_with_path(&shell, &settings_path);
        wiring.preview_theme(SettingsTheme::Dark);
        wiring
            .save_macro(
                "cleanup",
                vec![rustpad_editor::macros::MacroCommand::Minify],
            )
            .unwrap();

        let error = wiring.apply().expect_err("macro path cannot be saved");
        assert!(error.contains("Preferences saved"), "{error}");
        assert!(
            error.contains("macro library could not be saved"),
            "{error}"
        );
        assert_eq!(
            load_from_path(&settings_path).settings.appearance.theme,
            SettingsTheme::Dark
        );
        assert_eq!(
            wiring.committed_settings().appearance.theme,
            SettingsTheme::Dark
        );
        assert_eq!(wiring.macro_names(), ["cleanup"]);
        assert!(macro_path.is_dir());

        wiring.cancel();
        assert!(wiring.macro_names().is_empty());
        assert_eq!(
            wiring.draft_settings().appearance.theme,
            SettingsTheme::Dark
        );
        window.destroy();
    });
}
