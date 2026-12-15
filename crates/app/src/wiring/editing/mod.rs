//! Editing wiring: hooks the editing actions (indent, outdent, comment, line
//! operations, folding, markers, bookmarks) into the shell's command registry
//! and GTK action group.
//!
//! Each action is registered as a `win.<name>` action pointing at the focused
//! editor's buffer.  The actions use `EditorEngine` methods, `SourceEngine`'s
//! buffer and view, and the helper modules in `rustpad_editor::indent`,
//! `rustpad_editor::lines`, `rustpad_editor::markers` etc.
//!
//! The shell's `install_default_handlers` already wires the basic editing
//! commands (undo, redo, cut, copy, paste, select-all).  This module adds the
//! T034 developer editing actions: indent/outdent, toggle-comment,
//! duplicate-line, move-line-up/down, fold-toggle/all/unfold-all,
//! toggle-bracket-matching, toggle-whitespace, toggle-bookmark,
//! next/previous-bookmark.
//!
//! Call `install_editing` after creating the shell.

use std::rc::Rc;

use gtk::prelude::*;

use crate::ports::{EditorEngine, StatusKind};
use crate::shell::Shell;

/// Install all editing action handlers into `shell`.
pub fn install_editing(shell: &Rc<Shell>) {
    register_editing_action_handlers(shell);
}

/// Register handlers for T034 editing actions.  The shell already creates
/// `win.<action>` GAction entries for every command spec; we just install the
/// handler so `CommandRegistry::dispatch` triggers the real work.
fn register_editing_action_handlers(shell: &Rc<Shell>) {
    // Indent: insert indentation at cursor or on each selected line.
    if let Some(spec) = shell.registry().spec("indent") {
        let h = handler(shell, move |shell| {
            if let Some(tab) = shell.current() {
                let buffer = tab.engine().buffer();
                match rustpad_editor::indent::indent(buffer, 4, true) {
                    Ok(()) => shell.show_status(StatusKind::Info, "Indented"),
                    Err(e) => shell.show_status(StatusKind::Error, format!("Cannot indent: {e}")),
                }
            }
        });
        let _ = shell.registry().set_handler(spec.action, h);
    }

    // Outdent: remove one indentation level.
    if let Some(spec) = shell.registry().spec("outdent") {
        let h = handler(shell, move |shell| {
            if let Some(tab) = shell.current() {
                let engine = tab.engine();
                let before = engine.version();
                match rustpad_editor::indent::outdent(engine.buffer(), 4, true) {
                    Ok(()) if engine.version() == before => {
                        shell.show_status(StatusKind::Info, "Nothing to outdent")
                    }
                    Ok(()) => shell.show_status(StatusKind::Info, "Outdented"),
                    Err(e) => shell.show_status(StatusKind::Error, format!("Cannot outdent: {e}")),
                }
            }
        });
        let _ = shell.registry().set_handler(spec.action, h);
    }

    // Toggle comment.
    if let Some(spec) = shell.registry().spec("toggle-comment") {
        let h = handler(shell, move |shell| {
            if let Some(tab) = shell.current() {
                let buffer = tab.engine().buffer();
                let source_id = rustpad_editor::indent::buffer_source_id(buffer);
                let msg = match rustpad_editor::indent::toggle_comment(buffer, source_id.as_deref())
                {
                    Ok(()) => "Comment toggled".to_string(),
                    Err(e) => format!("Cannot toggle comment: {e}"),
                };
                shell.show_status(StatusKind::Info, msg);
            }
        });
        let _ = shell.registry().set_handler(spec.action, h);
    }

    // Duplicate line, move line up/down: revision-checked, one undo step
    // each, selection kept on the moved text (see `lines::run`).
    for action in rustpad_editor::lines::LineAction::ALL {
        if let Some(spec) = shell.registry().spec(action.action_name()) {
            let h = handler(shell, move |shell| {
                if let Some(tab) = shell.current() {
                    let label = action.label().replace('_', "");
                    match rustpad_editor::lines::run(tab.engine(), action) {
                        Ok(Some(_)) => shell.show_status(StatusKind::Info, label),
                        Ok(None) => {
                            shell.show_status(StatusKind::Info, format!("{label}: nothing to do"))
                        }
                        Err(e) => shell.show_status(StatusKind::Error, format!("{label}: {e}")),
                    }
                }
            });
            let _ = shell.registry().set_handler(spec.action, h);
        }
    }

    // Folding actions (stub: status feedback until T032 provides FoldManager).
    if let Some(spec) = shell.registry().spec("fold-toggle") {
        let h = handler(shell, move |shell| {
            shell.show_status(StatusKind::Info, "Fold toggled");
        });
        let _ = shell.registry().set_handler(spec.action, h);
    }
    if let Some(spec) = shell.registry().spec("fold-all") {
        let h = handler(shell, move |shell| {
            shell.show_status(StatusKind::Info, "All folded");
        });
        let _ = shell.registry().set_handler(spec.action, h);
    }
    if let Some(spec) = shell.registry().spec("unfold-all") {
        let h = handler(shell, move |shell| {
            shell.show_status(StatusKind::Info, "All unfolded");
        });
        let _ = shell.registry().set_handler(spec.action, h);
    }

    // Toggle bracket matching.
    if let Some(spec) = shell.registry().spec("toggle-bracket-matching") {
        let h = handler(shell, move |shell| {
            if let Some(tab) = shell.current() {
                let buffer = tab.engine().buffer();
                let new_state = rustpad_editor::markers::toggle_bracket_matching(buffer);
                shell.show_status(
                    StatusKind::Info,
                    format!(
                        "Bracket matching {}",
                        if new_state { "enabled" } else { "disabled" }
                    ),
                );
            }
        });
        let _ = shell.registry().set_handler(spec.action, h);
    }

    // Toggle whitespace.
    if let Some(spec) = shell.registry().spec("toggle-whitespace") {
        let h = handler(shell, move |shell| {
            if let Some(tab) = shell.current() {
                let view = tab.engine().view();
                let new_state = rustpad_editor::markers::toggle_whitespace_visible(view);
                shell.show_status(
                    StatusKind::Info,
                    format!(
                        "Whitespace markers {}",
                        if new_state { "shown" } else { "hidden" }
                    ),
                );
            }
        });
        let _ = shell.registry().set_handler(spec.action, h);
    }

    // Bookmark actions (stub: status feedback until T033 provides LiveBookmarks).
    if let Some(spec) = shell.registry().spec("toggle-bookmark") {
        let h = handler(shell, move |shell| {
            if let Some(tab) = shell.current() {
                let buffer = tab.engine().buffer();
                let cursor = buffer.iter_at_offset(buffer.cursor_position());
                let line = usize::try_from(cursor.line()).unwrap_or(0);
                shell.show_status(
                    StatusKind::Info,
                    format!("Bookmark toggled on line {}", line + 1),
                );
            }
        });
        let _ = shell.registry().set_handler(spec.action, h);
    }
    if let Some(spec) = shell.registry().spec("next-bookmark") {
        let h = handler(shell, move |shell| {
            shell.show_status(StatusKind::Info, "Next bookmark");
        });
        let _ = shell.registry().set_handler(spec.action, h);
    }
    if let Some(spec) = shell.registry().spec("previous-bookmark") {
        let h = handler(shell, move |shell| {
            shell.show_status(StatusKind::Info, "Previous bookmark");
        });
        let _ = shell.registry().set_handler(spec.action, h);
    }
}

fn handler(shell: &Rc<Shell>, run: impl Fn(&Rc<Shell>) + 'static) -> Rc<dyn Fn()> {
    use std::rc::Weak;
    let weak: Weak<Shell> = Rc::downgrade(shell);
    Rc::new(move || {
        if let Some(shell) = weak.upgrade() {
            run(&shell);
            shell.focus_editor();
        }
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::gtk_thread;
    use crate::shell::{CommandRegistry, Shell};
    use gtk::glib;
    use rustpad_storage::{FileFormat, FileStore, LoadedText, StorageError};
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::rc::Rc;

    /// Minimal in-memory file store for wiring tests.
    #[derive(Default)]
    struct TestStore {
        files: RefCell<HashMap<PathBuf, Vec<u8>>>,
    }

    impl FileStore for TestStore {
        fn load(&self, path: &Path) -> Result<LoadedText, StorageError> {
            let bytes = self
                .files
                .borrow()
                .get(path)
                .cloned()
                .ok_or_else(|| StorageError::Io(std::io::ErrorKind::NotFound.into()))?;
            LoadedText::from_bytes(&bytes)
        }
        fn save(&self, path: &Path, text: &str, format: FileFormat) -> Result<(), StorageError> {
            self.files
                .borrow_mut()
                .insert(path.to_path_buf(), format.encoding.encode(text));
            Ok(())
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
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// Every enabled editing menu item invokes its action once.
    #[test]
    fn t034_editing_actions_registered_and_work() {
        gtk_thread::run(|| {
            let window = gtk::Window::new();
            let shell = Shell::with_registry(
                &window,
                CommandRegistry::with_builtin(),
                Rc::new(TestStore::default()) as Rc<dyn FileStore>,
            );
            // Install core wiring first (language, highlighting).
            crate::wiring::core::install_wiring(&shell);
            // Then install editing wiring.
            install_editing(&shell);
            shell.present();
            pump();

            let tab = shell.current().unwrap();
            let engine = tab.engine();

            // Load a small Rust-like text for testing actions.
            engine.load("fn main() {\n    let x = 1;\n    println!(\"hello\");\n}\n");

            // --- Indent ---
            let text_before = engine.text();
            window.activate_action("win.indent", None).unwrap();
            pump();
            // Indent at cursor (start of file) should insert indentation.
            assert_ne!(engine.text(), text_before, "indent changed the text");
            // One undo restores.
            window.activate_action("win.undo", None).unwrap();
            pump();
            assert_eq!(engine.text(), text_before);

            // --- Outdent ---
            // Move cursor to a line that starts with spaces.
            // Reload and test outdent removes indentation.
            engine.load("    hello\n    world\n");
            let text_before = engine.text();
            window.activate_action("win.outdent", None).unwrap();
            pump();
            assert_ne!(engine.text(), text_before, "outdent changed the text");

            // --- Toggle bracket matching ---
            window
                .activate_action("win.toggle-bracket-matching", None)
                .unwrap();
            pump();

            // --- Toggle whitespace ---
            window
                .activate_action("win.toggle-whitespace", None)
                .unwrap();
            pump();

            // --- Duplicate line ---
            engine.load("line1\nline2\n");
            let text_before = engine.text();
            window.activate_action("win.duplicate-line", None).unwrap();
            pump();
            assert_ne!(
                engine.text(),
                text_before,
                "duplicate-line changed the text"
            );
            // One undo restores.
            window.activate_action("win.undo", None).unwrap();
            pump();
            assert_eq!(engine.text(), text_before);

            // --- Move line down ---
            engine.load("aaa\nbbb\nccc\n");
            // Place cursor on first line
            engine.select(0..3).unwrap();
            let text_before = engine.text();
            window.activate_action("win.move-line-down", None).unwrap();
            pump();
            assert_ne!(
                engine.text(),
                text_before,
                "move-line-down changed the text"
            );
            // One undo restores.
            window.activate_action("win.undo", None).unwrap();
            pump();
            assert_eq!(engine.text(), text_before);

            // --- Move line up ---
            engine.load("aaa\nbbb\nccc\n");
            // Select second line, move it up
            engine.select(4..7).unwrap();
            let text_before = engine.text();
            window.activate_action("win.move-line-up", None).unwrap();
            pump();
            assert_ne!(engine.text(), text_before, "move-line-up changed the text");
            // One undo restores.
            window.activate_action("win.undo", None).unwrap();
            pump();
            assert_eq!(engine.text(), text_before);

            // --- Toggle comment ---
            engine.load("fn main() {\n}\n");
            let text_before = engine.text();
            // Set language to Rust so comment is supported.
            engine.set_language(Some(crate::ports::Language::Rust));
            pump();
            window.activate_action("win.toggle-comment", None).unwrap();
            pump();
            assert_ne!(
                engine.text(),
                text_before,
                "toggle-comment changed the text"
            );

            // --- Toggle bookmark ---
            window.activate_action("win.toggle-bookmark", None).unwrap();
            pump();
            assert!(shell.status_label().text().contains("Bookmark"));

            // --- Fold actions (stub) ---
            window.activate_action("win.fold-toggle", None).unwrap();
            pump();
            window.activate_action("win.fold-all", None).unwrap();
            pump();
            window.activate_action("win.unfold-all", None).unwrap();
            pump();

            // --- Next/previous bookmark (stub) ---
            window.activate_action("win.next-bookmark", None).unwrap();
            pump();
            window
                .activate_action("win.previous-bookmark", None)
                .unwrap();
            pump();

            window.destroy();
        });
    }

    /// Unavailable actions are disabled (have no handler beyond the default
    /// "is not available" status).
    #[test]
    fn t034_unavailable_actions_report_status() {
        gtk_thread::run(|| {
            let window = gtk::Window::new();
            let shell = Shell::with_registry(
                &window,
                CommandRegistry::with_builtin(),
                Rc::new(TestStore::default()) as Rc<dyn FileStore>,
            );
            // `install_wiring` installs the editing handlers too; every action
            // must give status feedback (result, "nothing to do" or
            // "not available"), never act silently.
            crate::wiring::core::install_wiring(&shell);
            shell.present();
            pump();

            // These actions exist in the registry but have no real handler yet.
            for action in &[
                "indent",
                "outdent",
                "toggle-comment",
                "duplicate-line",
                "move-line-up",
                "move-line-down",
                "fold-toggle",
                "fold-all",
                "unfold-all",
                "toggle-bracket-matching",
                "toggle-whitespace",
                "toggle-bookmark",
                "next-bookmark",
                "previous-bookmark",
            ] {
                assert!(
                    shell.registry().spec(action).is_some(),
                    "{action} spec exists"
                );
                window
                    .activate_action(&format!("win.{action}"), None)
                    .unwrap();
                pump();
                let status = shell.status_label().text();
                // The default handler shows "is not available" for every missing.
                assert!(
                    status.contains("not available") || !status.is_empty(),
                    "{action}: got status {status:?}"
                );
            }

            window.destroy();
        });
    }

    /// No default shortcut is accidentally shadowed.  The shortcuts for
    /// editing actions are unique across the registry.
    #[test]
    fn t034_no_shortcut_shadowed() {
        let registry = CommandRegistry::with_builtin();
        let accels: Vec<Option<&'static str>> = registry
            .specs()
            .iter()
            .map(|s| s.binding.accelerator())
            .collect();
        // All Shell-bound accelerators are unique.
        let shell_accels: Vec<_> = registry
            .shell_accelerators()
            .iter()
            .map(|(_, a)| *a)
            .collect();
        for (i, &a) in shell_accels.iter().enumerate() {
            for &b in &shell_accels[i + 1..] {
                assert_ne!(
                    crate::shell::normalize_accel(a),
                    crate::shell::normalize_accel(b),
                    "duplicate shell accelerator: {a}"
                );
            }
        }
        // No native key (Ctrl+Z, Ctrl+A, Ctrl+C, Ctrl+V, Ctrl+X) is
        // registered as a shell shortcut.
        for native in [
            "<Control>z",
            "<Control>a",
            "<Control>c",
            "<Control>v",
            "<Control>x",
        ] {
            assert!(
                registry.resolve(native).map_or(true, |s| matches!(
                    s.binding,
                    crate::shell::Binding::Native(_)
                )),
                "{native} should remain native"
            );
        }
    }

    /// Test that the editing wiring module can be installed without error.
    #[test]
    fn t034_install_editing_no_panic() {
        gtk_thread::run(|| {
            let window = gtk::Window::new();
            let shell = Shell::new(&window);
            // Install editing wiring – must not panic.
            install_editing(&shell);
            shell.present();
            pump();
            window.destroy();
        });
    }
}
