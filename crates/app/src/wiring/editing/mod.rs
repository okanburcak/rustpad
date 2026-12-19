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

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use gtk::prelude::*;

use rustpad_editor::bookmarks::LiveBookmarks;
use rustpad_editor::folding::FoldManager;

use crate::ports::{EditorEngine, StatusKind};
use crate::shell::Shell;

/// Install all editing action handlers into `shell`.
pub fn install_editing(shell: &Rc<Shell>) {
    register_editing_action_handlers(shell);
    // Install the fold gutter and the smart-newline Return handler for every
    // existing tab's view.
    for tab in shell.tabs().tabs() {
        let engine = tab.engine();
        let view = engine.view();
        if let Some(mgr) = fold_manager(engine) {
            rustpad_editor::folding::install_fold_gutter_with(view, mgr);
        }
        install_smart_newline_key(view, shell);
    }
    // Connect page-added: install fold gutter and smart newline on new tabs.
    let weak_shell = Rc::downgrade(shell);
    shell
        .tabs()
        .notebook()
        .connect_page_added(move |_, page, _| {
            let Some(shell) = weak_shell.upgrade() else {
                return;
            };
            if let Some(tab) = shell.tabs().tab_for_page(page) {
                let engine = tab.engine();
                let view = engine.view();
                if let Some(mgr) = fold_manager(engine) {
                    rustpad_editor::folding::install_fold_gutter_with(view, mgr);
                }
                install_smart_newline_key(view, &shell);
            }
        });
    // Drop per-buffer fold/bookmark controllers when a tab closes so global
    // thread-local maps never retain closed buffers.
    let weak_shell = Rc::downgrade(shell);
    shell
        .tabs()
        .notebook()
        .connect_page_removed(move |_, page, _| {
            let Some(shell) = weak_shell.upgrade() else {
                return;
            };
            if let Some(tab) = shell.tabs().tab_for_page(page) {
                let key = buffer_key(tab.engine());
                FOLD_MANAGERS.with(|fm| {
                    fm.borrow_mut().remove(&key);
                });
                LIVE_BOOKMARKS.with(|bm| {
                    bm.borrow_mut().remove(&key);
                });
            }
        });
    let weak_shell = Rc::downgrade(shell);
    shell.window().connect_destroy(move |_| {
        let Some(shell) = weak_shell.upgrade() else {
            return;
        };
        for tab in shell.tabs().tabs() {
            let key = buffer_key(tab.engine());
            FOLD_MANAGERS.with(|fm| {
                fm.borrow_mut().remove(&key);
            });
            LIVE_BOOKMARKS.with(|bm| {
                bm.borrow_mut().remove(&key);
            });
        }
    });
}

thread_local! {
    /// Per-buffer fold managers, keyed by buffer pointer, so both gutter
    /// clicks and menu actions share the same controller.
    static FOLD_MANAGERS: std::cell::RefCell<
        HashMap<usize, std::rc::Rc<std::cell::RefCell<FoldManager>>>,
    > = std::cell::RefCell::new(HashMap::new());
    /// Per-buffer LiveBookmarks, so toggle-bm, next-bm etc. share the same set.
    static LIVE_BOOKMARKS: std::cell::RefCell<
        HashMap<usize, std::rc::Rc<LiveBookmarks>>,
    > = std::cell::RefCell::new(HashMap::new());
    /// Views that already have a Return key controller for Smart Newline.
    static SMART_NEWLINE_VIEWS: std::cell::RefCell<std::collections::HashSet<usize>> =
        std::cell::RefCell::new(std::collections::HashSet::new());
}

/// Run the shared Smart Newline edit on a live engine.
pub fn apply_smart_newline(engine: &crate::ports::SourceEngine) -> Result<(), &'static str> {
    let buffer = engine.buffer();
    let source_id = rustpad_editor::indent::buffer_source_id(buffer);
    rustpad_editor::indent::smart_newline(buffer, 4, true, source_id.as_deref())
}

/// True when a key event should activate the Smart Newline action: an
/// unmodified Return/KP_Enter when no special multicaret/rectangular selection
/// is active. Control/Alt/Super combinations stay with the native view.
fn is_smart_newline_key(keyval: gtk::gdk::Key, state: gtk::gdk::ModifierType) -> bool {
    (keyval == gtk::gdk::Key::Return || keyval == gtk::gdk::Key::KP_Enter)
        && !state.intersects(
            gtk::gdk::ModifierType::CONTROL_MASK
                | gtk::gdk::ModifierType::ALT_MASK
                | gtk::gdk::ModifierType::SUPER_MASK,
        )
}

/// Install a capture-phase Return handler on `view` so the Edit > Smart
/// Newline accelerator shown in the menu actually runs for typed Return. When
/// a special selection controller is active the event proceeds to it, and
/// when the view is inactive native behavior is untouched.
fn install_smart_newline_key(view: &sourceview5::View, shell: &Rc<Shell>) {
    let key = view.as_ptr() as usize;
    if SMART_NEWLINE_VIEWS.with(|views| !views.borrow_mut().insert(key)) {
        return;
    }
    view.connect_destroy(move |_| {
        SMART_NEWLINE_VIEWS.with(|views| {
            views.borrow_mut().remove(&key);
        });
    });

    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let weak_view = view.downgrade();
    let weak_shell = Rc::downgrade(shell);
    keys.connect_key_pressed(move |_controller, keyval, _keycode, state| {
        if !is_smart_newline_key(keyval, state) {
            return gtk::glib::Propagation::Proceed;
        }
        let Some(view) = weak_view.upgrade() else {
            return gtk::glib::Propagation::Proceed;
        };
        let Some(shell) = weak_shell.upgrade() else {
            return gtk::glib::Propagation::Proceed;
        };
        if !crate::keymap::ui::uses_default_smart_newline(shell.window()) {
            return gtk::glib::Propagation::Proceed;
        }
        let Some(tab) = shell.current() else {
            return gtk::glib::Propagation::Proceed;
        };
        if tab.engine().view().as_ptr() != view.as_ptr()
            || !view.is_editable()
            || tab
                .selection_controller()
                .is_some_and(|controller| controller.is_active())
        {
            return gtk::glib::Propagation::Proceed;
        }
        match apply_smart_newline(tab.engine()) {
            Ok(()) => gtk::glib::Propagation::Stop,
            Err(_) => gtk::glib::Propagation::Proceed,
        }
    });
    view.add_controller(keys);
}

fn buffer_key(engine: &crate::ports::SourceEngine) -> usize {
    engine.buffer().as_ptr() as usize
}

fn fold_manager(
    engine: &crate::ports::SourceEngine,
) -> Option<std::rc::Rc<std::cell::RefCell<FoldManager>>> {
    let key = buffer_key(engine);
    FOLD_MANAGERS.with(|fm| {
        let mut map = fm.borrow_mut();
        if let Some(rc) = map.get(&key) {
            return Some(Rc::clone(rc));
        }
        let mgr = Rc::new(RefCell::new(FoldManager::new(engine.buffer())));
        map.insert(key, Rc::clone(&mgr));
        Some(mgr)
    })
}

fn live_bookmarks(engine: &crate::ports::SourceEngine) -> Option<Rc<LiveBookmarks>> {
    let key = buffer_key(engine);
    LIVE_BOOKMARKS.with(|bm| {
        let mut map = bm.borrow_mut();
        if let Some(marks) = map.get(&key) {
            return Some(Rc::clone(marks));
        }
        let marks = Rc::new(LiveBookmarks::attach_with_view(
            engine.buffer(),
            engine.view(),
        ));
        map.insert(key, Rc::clone(&marks));
        Some(marks)
    })
}

/// Public access to the live fold manager installed on a tab (tests and
/// integration probes use the same controller as the menu actions).
pub fn fold_manager_for(engine: &crate::ports::SourceEngine) -> Option<Rc<RefCell<FoldManager>>> {
    fold_manager(engine)
}

/// Public access to the live bookmark controller installed on a tab.
pub fn live_bookmarks_for(engine: &crate::ports::SourceEngine) -> Option<Rc<LiveBookmarks>> {
    live_bookmarks(engine)
}

/// Reset per-document view metadata when a tab is reused for a newly loaded
/// document: drop bookmarks and folds, clear any active special selection,
/// and return marker settings to their defaults. None of this touches the
/// text or the native undo history.
pub fn reset_document_state(tab: &crate::shell::Tab) {
    let engine = tab.engine();
    if let Some(controller) = tab.selection_controller() {
        controller.clear_special();
    }
    let key = buffer_key(engine);
    FOLD_MANAGERS.with(|fm| {
        let mgr = fm.borrow().get(&key).cloned();
        if let Some(mgr) = mgr {
            mgr.borrow_mut().clear();
        }
    });
    LIVE_BOOKMARKS.with(|bm| {
        let marks = bm.borrow().get(&key).cloned();
        if let Some(marks) = marks {
            marks.clear();
        }
    });
    if let Some(marks) = tab.search_marks() {
        marks.clear_search_marks();
    }
    rustpad_editor::markers::install_defaults(engine.buffer(), engine.view());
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

    // Folding actions — live FoldManager.
    if let Some(spec) = shell.registry().spec("fold-toggle") {
        let h = handler(shell, move |shell| {
            if let Some(tab) = shell.current() {
                let engine = tab.engine();
                if let Some(mgr) = fold_manager(engine) {
                    let mut mgr = mgr.borrow_mut();
                    let cursor = engine.caret().unwrap_or(0);
                    let line = usize::try_from(
                        engine
                            .buffer()
                            .iter_at_offset(
                                rustpad_contracts::byte_to_char(&engine.text(), cursor).unwrap_or(0)
                                    as i32,
                            )
                            .line(),
                    )
                    .unwrap_or(0)
                        + 1;
                    mgr.ensure_current();
                    mgr.toggle_fold_at_line(line as u32);
                    engine.view().queue_draw();
                    rustpad_editor::folding::update_fold_gutter(engine.view());
                    shell.show_status(StatusKind::Info, "Fold toggled");
                }
            }
        });
        let _ = shell.registry().set_handler(spec.action, h);
    }
    if let Some(spec) = shell.registry().spec("fold-all") {
        let h = handler(shell, move |shell| {
            if let Some(tab) = shell.current() {
                let engine = tab.engine();
                if let Some(mgr) = fold_manager(engine) {
                    let mut mgr = mgr.borrow_mut();
                    mgr.ensure_current();
                    mgr.fold_all();
                    engine.view().queue_draw();
                    rustpad_editor::folding::update_fold_gutter(engine.view());
                    shell.show_status(StatusKind::Info, "All folded");
                }
            }
        });
        let _ = shell.registry().set_handler(spec.action, h);
    }
    if let Some(spec) = shell.registry().spec("unfold-all") {
        let h = handler(shell, move |shell| {
            if let Some(tab) = shell.current() {
                let engine = tab.engine();
                if let Some(mgr) = fold_manager(engine) {
                    let mut mgr = mgr.borrow_mut();
                    mgr.unfold_all();
                    engine.view().queue_draw();
                    rustpad_editor::folding::update_fold_gutter(engine.view());
                    shell.show_status(StatusKind::Info, "All unfolded");
                }
            }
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

    // Bookmark actions — live LiveBookmarks.
    if let Some(spec) = shell.registry().spec("toggle-bookmark") {
        let h = handler(shell, move |shell| {
            if let Some(tab) = shell.current() {
                let engine = tab.engine();
                if let Some(marks) = live_bookmarks(engine) {
                    let line = engine
                        .buffer()
                        .iter_at_offset(engine.buffer().cursor_position())
                        .line();
                    let line = usize::try_from(line).unwrap_or(0);
                    let added = marks.toggle(line);
                    shell.show_status(
                        StatusKind::Info,
                        format!(
                            "Bookmark {} on line {}",
                            if added { "added" } else { "removed" },
                            line + 1
                        ),
                    );
                }
            }
        });
        let _ = shell.registry().set_handler(spec.action, h);
    }
    if let Some(spec) = shell.registry().spec("next-bookmark") {
        let h = handler(shell, move |shell| {
            if let Some(tab) = shell.current() {
                let engine = tab.engine();
                if let Some(marks) = live_bookmarks(engine) {
                    if marks.goto_next().is_some() {
                        shell.show_status(StatusKind::Info, "Next bookmark");
                    } else {
                        shell.show_status(StatusKind::Info, "No bookmarks");
                    }
                }
            }
        });
        let _ = shell.registry().set_handler(spec.action, h);
    }
    if let Some(spec) = shell.registry().spec("previous-bookmark") {
        let h = handler(shell, move |shell| {
            if let Some(tab) = shell.current() {
                let engine = tab.engine();
                if let Some(marks) = live_bookmarks(engine) {
                    if marks.goto_previous().is_some() {
                        shell.show_status(StatusKind::Info, "Previous bookmark");
                    } else {
                        shell.show_status(StatusKind::Info, "No bookmarks");
                    }
                }
            }
        });
        let _ = shell.registry().set_handler(spec.action, h);
    }
    if let Some(spec) = shell.registry().spec("clear-bookmarks") {
        let h = handler(shell, move |shell| {
            if let Some(tab) = shell.current() {
                let engine = tab.engine();
                if let Some(marks) = live_bookmarks(engine) {
                    marks.clear();
                    shell.show_status(StatusKind::Info, "Bookmarks cleared");
                }
            }
        });
        let _ = shell.registry().set_handler(spec.action, h);
    }
    if let Some(spec) = shell.registry().spec("smart-newline") {
        let h = handler(shell, move |shell| {
            if let Some(tab) = shell.current() {
                match apply_smart_newline(tab.engine()) {
                    Ok(()) => shell.show_status(StatusKind::Info, "Smart newline"),
                    Err(e) => shell.show_status(StatusKind::Error, format!("Smart newline: {e}")),
                }
            }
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
        let _accels: Vec<Option<&'static str>> = registry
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
                registry
                    .resolve(native)
                    .is_none_or(|s| matches!(s.binding, crate::shell::Binding::Native(_))),
                "{native} should remain native"
            );
        }
    }

    /// The advertised Return binding for Smart Newline is implemented by the
    /// wired key path and produces the same closing-brace edit as the menu.
    #[test]
    fn t036_smart_newline_return_key_wired() {
        gtk_thread::run(|| {
            let window = gtk::Window::new();
            let shell = Shell::with_registry(
                &window,
                CommandRegistry::with_builtin(),
                Rc::new(TestStore::default()) as Rc<dyn FileStore>,
            );
            crate::wiring::core::install_wiring(&shell);
            shell.present();
            pump();

            let tab = shell.current().unwrap();
            let engine = tab.engine();
            engine.load("fn main() {");
            let end = engine.text().len();
            engine.select(end..end).unwrap();

            assert!(is_smart_newline_key(
                gtk::gdk::Key::Return,
                gtk::gdk::ModifierType::empty(),
            ));
            assert!(!is_smart_newline_key(
                gtk::gdk::Key::Return,
                gtk::gdk::ModifierType::CONTROL_MASK,
            ));

            assert!(apply_smart_newline(engine).is_ok());
            assert_eq!(engine.text(), "fn main() {\n    \n}");
            window.activate_action("win.undo", None).unwrap();
            pump();
            assert_eq!(engine.text(), "fn main() {");
            assert!(!engine.buffer().can_undo());

            // Selection is replaced like native Return, still as one undo step.
            engine.load("abc def");
            engine.select(0..3).unwrap();
            assert!(apply_smart_newline(engine).is_ok());
            assert_eq!(engine.text(), "\n def");
            window.activate_action("win.undo", None).unwrap();
            pump();
            assert_eq!(engine.text(), "abc def");
            window.destroy();
        });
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

    /// Opening a file over a pristine untitled tab clears the per-document
    /// bookmark, marker, fold and special-selection state of the old document.
    #[test]
    fn t036_reused_tab_clears_document_metadata() {
        gtk_thread::run(|| {
            let window = gtk::Window::new();
            let store = Rc::new(TestStore::default());
            let shell = Shell::with_registry(
                &window,
                CommandRegistry::with_builtin(),
                store.clone() as Rc<dyn FileStore>,
            );
            crate::wiring::core::install_wiring(&shell);
            shell.present();
            pump();

            let tab = shell.current().unwrap();
            let engine = tab.engine();
            assert!(tab.is_pristine());

            // Set every kind of per-document metadata on the empty untitled tab.
            window.activate_action("win.toggle-bookmark", None).unwrap();
            window
                .activate_action("win.toggle-bracket-matching", None)
                .unwrap();
            window
                .activate_action("win.toggle-whitespace", None)
                .unwrap();
            window
                .activate_action("win.rect-select-right", None)
                .unwrap();
            pump();

            let marks = live_bookmarks_for(engine).expect("bookmark controller");
            assert_eq!(marks.controller().bookmarks().all(), vec![0]);
            assert!(rustpad_editor::markers::bracket_matching_enabled(
                engine.buffer()
            ));
            assert!(rustpad_editor::markers::whitespace_visible(engine.view()));
            assert!(tab.selection_controller().unwrap().is_active());

            let path = PathBuf::from("/test/reused.rs");
            store
                .save(&path, "fn opened() {\n}\n", FileFormat::default())
                .unwrap();
            let opened = shell.open_path(&path).unwrap();
            assert_eq!(opened.id(), tab.id(), "pristine untitled tab was reused");
            assert_eq!(shell.tabs().len(), 1);
            let engine = opened.engine();
            assert_eq!(engine.text(), "fn opened() {\n}\n");

            assert!(
                live_bookmarks_for(engine)
                    .unwrap()
                    .controller()
                    .bookmarks()
                    .is_empty(),
                "stale bookmarks are cleared on document replacement"
            );
            assert!(
                !rustpad_editor::markers::bracket_matching_enabled(engine.buffer()),
                "bracket matching returns to default off"
            );
            assert!(
                !rustpad_editor::markers::whitespace_visible(engine.view()),
                "whitespace markers return to default off"
            );
            let controller = opened.selection_controller().unwrap();
            assert!(!controller.is_active(), "special selection is cleared");
            assert!(controller.ranges().is_empty(), "no stale caret ranges");

            window.activate_action("win.next-bookmark", None).unwrap();
            pump();
            assert!(
                shell.status_label().text().contains("No bookmarks"),
                "navigation sees no stale bookmark: {}",
                shell.status_label().text()
            );
            window.destroy();
        });
    }
}
