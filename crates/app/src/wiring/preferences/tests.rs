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

        wiring.update_editor(|editor| {
            editor.show_line_numbers = false;
            editor.syntax_highlighting = false;
            editor.word_wrap = true;
            editor.tab_size = 2;
            editor.show_whitespace = true;
            editor.bracket_matching = true;
        });
        assert!(!tab.engine().view().shows_line_numbers());
        assert!(!tab.engine().buffer().is_highlight_syntax());
        assert!(rustpad_editor::display::wrap_enabled(tab.engine().view()));
        assert_eq!(tab.engine().view().tab_width(), 2);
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
        assert!(shell.toolbar().is_visible());
        assert!(wiring.draft_settings().tools.json_formatter);
        assert_eq!(wiring.draft_settings().appearance.font_size, 13);
        assert!(!path.exists());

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
