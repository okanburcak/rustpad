//! RustPad headless test harness (T012).
//!
//! Registered as the `harness` integration test of `rustpad-app`
//! (crates/app/tests/harness.rs). It runs under `xvfb-run` with
//! `--test-threads=1`, like every other GTK test in the workspace, and checks
//! that the virtual display, the real GtkSourceView editor engine and the core
//! fixtures work together. All GTK work runs on the shared GTK thread from
//! `rustpad_editor::gtk_thread`.
//!
//! What is not covered here (no live human desktop is attached): real
//! keyboard input through a window manager and the system clipboard shared
//! with other applications. Those are exercised by the external GUI check
//! that the coordinator runs against the release binary.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use rustpad_contracts::{Command, Formatter, Language};
use rustpad_editor::{gtk_thread, run_command, EditorEngine, Outcome, SourceEngine};

/// Workspace root: the nearest ancestor of this crate with a `[workspace]`
/// manifest.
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

/// Text of `fixtures/core/<name>`.
fn fixture_text(name: &str) -> String {
    let path = workspace_root().join("fixtures").join("core").join(name);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("cannot read fixture {}: {e}", path.display()))
}

/// Drive the GTK main context (on the GTK thread) until `done` holds or the
/// timeout passes. Returns whether `done` became true.
fn pump_until(timeout: Duration, done: impl Fn() -> bool) -> bool {
    let context = gtk::glib::MainContext::default();
    let deadline = Instant::now() + timeout;
    while !done() {
        if Instant::now() >= deadline {
            return false;
        }
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(5));
    }
    true
}

#[test]
fn t012_harness_locates_workspace_and_fixtures() {
    let root = workspace_root();
    assert!(root.join("crates/contracts/Cargo.toml").is_file());
    assert!(root.join("scripts/ci/check.sh").is_file());
    let json = fixture_text("valid_json_01.json");
    assert!(json.contains("\"name\": \"RustPad\""));
    // The fixture is real, valid JSON according to the shipped formatter.
    let formatter: &dyn Formatter = rustpad_tools::formatter_for(Language::Json).unwrap();
    assert_eq!(formatter.validate(&json), Ok(()));
}

/// Regression (T091 fix-33): the README verification/source-check
/// prerequisites include `libxtst6`, matching CI and the performance input
/// path that needs XTest.
#[test]
fn t091_readme_verification_prerequisites_include_libxtst6() {
    let readme = std::fs::read_to_string(workspace_root().join("README.md")).unwrap();
    assert!(
        readme
            .lines()
            .any(|line| line.contains("bash scripts/ci/check.sh")),
        "README documents the verification script"
    );
    let install_line = readme
        .lines()
        .find(|line| line.contains("sudo apt install") && line.contains("xvfb"))
        .expect("README has a verification install command");
    assert!(
        install_line.contains("libxtst6"),
        "README verification install must include libxtst6: {install_line}"
    );
}

#[test]
fn t012_window_with_editor_maps_under_virtual_display() {
    let (mapped, title, text) = gtk_thread::run(|| {
        use gtk::prelude::*;
        let engine = SourceEngine::new();
        engine.load("{\"ok\": true}");
        let window = gtk::Window::new();
        window.set_title(Some("RustPad harness"));
        window.set_default_size(400, 300);
        window.set_child(Some(engine.view()));
        window.present();
        let mapped = pump_until(Duration::from_secs(10), || window.is_mapped());
        let title = window.title().map(|t| t.to_string()).unwrap_or_default();
        let text = engine.text();
        window.destroy();
        (mapped, title, text)
    });
    assert!(mapped, "window was not mapped on the virtual display");
    assert!(title.contains("RustPad"));
    assert_eq!(text, "{\"ok\": true}");
}

#[test]
fn t012_fixture_formats_through_real_engine_with_one_undo() {
    let input = fixture_text("valid_json_01.json");
    let (minified, restored) = gtk_thread::run(move || {
        let engine = SourceEngine::new();
        assert!(engine.set_language(Some(Language::Json)));
        engine.load(&input);
        let json = rustpad_tools::formatter_for(Language::Json).unwrap();
        let outcome = run_command(&engine, Command::Minify, json).unwrap();
        assert!(matches!(outcome, Outcome::Edited(_)), "{outcome:?}");
        let minified = engine.text();
        assert!(engine.undo(), "minify must be undoable");
        let restored = engine.text() == input;
        assert!(!engine.undo(), "minify must be exactly one undo unit");
        (minified, restored)
    });
    assert!(minified.starts_with("{\"name\":\"RustPad\",\"version\":\"0.1.0\""));
    assert!(minified.contains("\"unicode_key\":\"üñîçödé\""));
    assert!(!minified.contains('\n'));
    assert!(restored, "undo did not restore the fixture text");
}
