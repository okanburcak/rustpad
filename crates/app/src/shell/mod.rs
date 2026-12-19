//! Classic application shell (T013): main window, traditional menus, compact
//! toolbar, tab host, status area and the command registry.
//!
//! * `registry`: one entry and one handler per command, shortcut ownership
//!   and duplicate-shortcut resolution. GTK-free.
//! * `tab_host`: GtkNotebook with one real `SourceEngine` per document.
//! * `window`: builds the window from the registry. Menus and toolbar call
//!   the same `win.<action>`, so each activation runs its handler once.
//!
//! Reserved slots: `Shell::language_menu` (View > Language),
//! `CommandRegistry::register_resolving` and `Shell::with_registry` for extra
//! formatter or language commands, `Shell::add_panel` / `Shell::panels_menu`
//! for panels.

pub mod registry;
pub mod tab_host;
pub mod window;

pub use registry::{
    builtin_specs, display_accel, normalize_accel, Binding, CommandRegistry, CommandSpec, Conflict,
    Handler, MenuSlot, RegistryError,
};
pub use tab_host::{Tab, TabHost};
pub(crate) use window::LargeViewInstallError;
pub use window::{Shell, SYNC_OPEN_MAX_BYTES};

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::rc::Rc;
    use std::time::Duration;

    use gtk::prelude::*;
    use gtk::{gio, glib};
    use rustpad_storage::Encoding;

    use super::*;
    use crate::ports::{
        gtk_thread, EditorEngine, FileFormat, FileStore, Language, LoadedText, StatusKind,
        StorageError,
    };

    /// Let GTK process mapping, focus and idle callbacks.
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

    fn shortcut_for(shell: &Shell, accel: &str) -> Option<gtk::Shortcut> {
        let wanted = gtk::ShortcutTrigger::parse_string(accel)?.to_str();
        let controller = shell.shortcuts();
        (0..controller.n_items())
            .filter_map(|i| controller.item(i)?.downcast::<gtk::Shortcut>().ok())
            .find(|s| s.trigger().is_some_and(|t| t.to_str() == wanted))
    }

    fn press(shell: &Shell, accel: &str) -> bool {
        let shortcut = shortcut_for(shell, accel).unwrap_or_else(|| panic!("no {accel}"));
        shortcut
            .action()
            .unwrap()
            .activate(gtk::ShortcutActionFlags::empty(), shell.window(), None)
    }

    fn toolbar_button(shell: &Shell, action: &str) -> Option<gtk::Button> {
        let wanted = format!("win.{action}");
        let mut child = shell.toolbar().first_child();
        while let Some(widget) = child {
            child = widget.next_sibling();
            if let Ok(button) = widget.downcast::<gtk::Button>() {
                if button.action_name().is_some_and(|name| name == wanted) {
                    return Some(button);
                }
            }
        }
        None
    }

    /// (action, accel) of every item in a menu model, recursively.
    fn menu_items(model: &gio::MenuModel, out: &mut Vec<(String, Option<String>)>) {
        for i in 0..model.n_items() {
            if let Some(action) = model.item_attribute_value(i, "action", None) {
                let accel = model
                    .item_attribute_value(i, "accel", None)
                    .and_then(|v| v.str().map(str::to_owned));
                out.push((action.str().unwrap_or_default().to_owned(), accel));
            }
            for link in ["submenu", "section"] {
                if let Some(child) = model.item_link(i, link) {
                    menu_items(&child, out);
                }
            }
        }
    }

    fn text(tab: &Tab) -> String {
        tab.engine().text()
    }

    fn user_edit(buffer: &gtk::TextBuffer, edit: impl FnOnce(&gtk::TextBuffer)) {
        buffer.begin_user_action();
        edit(buffer);
        buffer.end_user_action();
    }

    #[test]
    fn t013_window_opens_blank_editable_focused_document() {
        gtk_thread::run(|| {
            let window = gtk::Window::new();
            let shell = Shell::new(&window);
            shell.present();
            pump();

            let title = window.title().unwrap().to_string();
            assert!(title.contains("RustPad"), "{title}");
            assert!(title.contains("Untitled 1"), "{title}");
            assert_eq!(shell.tabs().len(), 1);
            let first = shell.current().unwrap();
            let view = first.engine().view().clone();
            assert_eq!(text(&first), "");
            assert!(view.is_editable());
            assert!(view.is_focus(), "editor must have focus after opening");
            assert!(view.buffer().insert_interactive_at_cursor("{}", true));
            assert_eq!(text(&first), "{}");
            assert!(window.title().unwrap().starts_with("*Untitled 1"));

            // Ctrl+N with the real handler: a new focused, blank tab.
            assert!(press(&shell, "<Control>n"));
            pump();
            assert_eq!(shell.tabs().len(), 2);
            let second = shell.current().unwrap();
            assert_ne!(second.id(), first.id());
            assert_eq!(text(&second), "");
            assert!(second.engine().view().is_focus());
            assert!(!view.is_focus());
            assert_eq!(window.title().unwrap().as_str(), "Untitled 2 - RustPad");
            assert_eq!(text(&first), "{}", "other tabs keep unsaved text");

            // Undo/redo menu actions step the real history exactly once.
            let buffer = second.engine().view().buffer();
            user_edit(&buffer, |b| b.insert(&mut b.end_iter(), "hello"));
            user_edit(&buffer, |b| {
                b.delete(&mut b.iter_at_offset(2), &mut b.end_iter());
            });
            assert_eq!(text(&second), "he");
            window.activate_action("win.undo", None).unwrap();
            assert_eq!(text(&second), "hello");
            window.activate_action("win.redo", None).unwrap();
            assert_eq!(text(&second), "he");
            pump();
            assert!(second.engine().view().is_focus());
            // Ctrl+Z / Ctrl+Shift+Z stay native: the shell registers no key
            // for them, so a key press cannot undo twice.
            assert!(shortcut_for(&shell, "<Control>z").is_none());
            assert!(shortcut_for(&shell, "<Control><Shift>z").is_none());
            assert!(shortcut_for(&shell, "<Control>a").is_none());

            window.destroy();
        });
    }

    #[test]
    fn t013_menu_toolbar_and_shortcuts_call_mock_action_once() {
        gtk_thread::run(|| {
            let window = gtk::Window::new();
            let shell = Shell::new(&window);
            shell.present();
            pump();
            let calls: Rc<RefCell<HashMap<&'static str, usize>>> = Rc::default();
            for action in ["new-tab", "open", "save", "undo", "redo"] {
                let calls = calls.clone();
                shell
                    .registry()
                    .set_handler(
                        action,
                        Rc::new(move || *calls.borrow_mut().entry(action).or_default() += 1),
                    )
                    .unwrap();
            }
            let count = |action: &str| calls.borrow().get(action).copied().unwrap_or(0);
            let before = text(&shell.current().unwrap());

            for (action, accel) in [
                ("new-tab", Some("<Control>n")),
                ("open", Some("<Control>o")),
                ("save", Some("<Control>s")),
                ("undo", None),
                ("redo", None),
            ] {
                // Toolbar button.
                toolbar_button(&shell, action)
                    .unwrap_or_else(|| panic!("toolbar {action}"))
                    .emit_clicked();
                assert_eq!(count(action), 1, "toolbar {action}");
                // Menu item (a menu activates its `win.` action).
                window
                    .activate_action(&format!("win.{action}"), None)
                    .unwrap();
                assert_eq!(count(action), 2, "menu {action}");
                // Keyboard shortcut.
                if let Some(accel) = accel {
                    assert!(press(&shell, accel));
                    assert_eq!(count(action), 3, "shortcut {action}");
                }
            }
            assert_eq!(calls.borrow().values().sum::<usize>(), 3 * 3 + 2 * 2);
            // Mocks replaced the real handlers: no tab or text change.
            assert_eq!(shell.tabs().len(), 1);
            assert_eq!(text(&shell.current().unwrap()), before);

            // Menu items reference the same actions, with the shown keys.
            let mut items = Vec::new();
            menu_items(shell.menu_model().upcast_ref(), &mut items);
            for spec in shell.registry().specs() {
                let entry = items
                    .iter()
                    .find(|(a, _)| *a == spec.detailed_action())
                    .unwrap_or_else(|| panic!("menu {}", spec.action));
                match (entry.1.as_deref(), spec.binding.accelerator()) {
                    (Some(shown), Some(binding)) => {
                        let menu_trigger = gtk::ShortcutTrigger::parse_string(shown)
                            .unwrap_or_else(|| {
                                panic!("Invalid GTK menu accelerator for {}: {shown}", spec.action)
                            });
                        let binding_trigger = super::window::shortcut_trigger(binding)
                            .unwrap_or_else(|| {
                                panic!(
                                    "Invalid registry accelerator for {}: {binding}",
                                    spec.action
                                )
                            });
                        assert_eq!(
                            menu_trigger.to_str(),
                            binding_trigger.to_str(),
                            "{}",
                            spec.action
                        );
                    }
                    (None, None) => {}
                    (shown, binding) => {
                        panic!("{}: menu {shown:?}, registry {binding:?}", spec.action)
                    }
                }
                assert_eq!(
                    items
                        .iter()
                        .filter(|(a, _)| *a == spec.detailed_action())
                        .count(),
                    1
                );
                assert!(shell.actions().lookup_action(spec.action).is_some());
            }
            // One shortcut per shell-owned key, no more.
            assert_eq!(
                shell.shortcuts().n_items() as usize,
                shell.registry().shell_accelerators().len()
            );
            window.destroy();
        });
    }

    #[test]
    fn t025_paste_and_format_unnamed_tabs_with_shortcuts() {
        gtk_thread::run(|| {
            let window = gtk::Window::new();
            let shell = Shell::new(&window);
            crate::wiring::core::install_wiring(&shell);
            shell.present();
            pump();
            for (input, pretty) in [
                ("[1,2]", "[\n  1,\n  2\n]"),
                ("<r><a/></r>", "<r>\n  <a/>\n</r>"),
            ] {
                assert!(press(&shell, "<Control>n"));
                let tab = shell.current().unwrap();
                let engine = tab.engine();
                engine.view().clipboard().set_text(input);
                window.activate_action("win.paste", None).unwrap();
                let deadline = std::time::Instant::now() + Duration::from_secs(3);
                while engine.text() != input && std::time::Instant::now() < deadline {
                    glib::MainContext::default().iteration(false);
                    std::thread::sleep(Duration::from_millis(2));
                }
                assert_eq!(engine.text(), input);
                assert!(press(&shell, "<Control><Alt>f"));
                assert_eq!(engine.text(), pretty);
                assert!(press(&shell, "<Control><Alt>m"));
                assert_eq!(engine.text(), input);
                let before = engine.version();
                assert!(press(&shell, "<Control><Alt>v"));
                assert_eq!(before, engine.version());
                assert!(shell.status_label().text().starts_with("Valid "));
                window.activate_action("win.undo", None).unwrap();
                assert_eq!(engine.text(), pretty);
                assert!(engine.view().is_focus());
            }
            window.destroy();
        });
    }

    #[derive(Default)]
    struct MemoryStore {
        files: RefCell<HashMap<PathBuf, Vec<u8>>>,
        saves: Cell<usize>,
    }

    impl FileStore for MemoryStore {
        fn load(&self, path: &Path) -> Result<LoadedText, StorageError> {
            let bytes = self.files.borrow().get(path).cloned();
            let bytes = bytes.ok_or_else(|| StorageError::Io(io::ErrorKind::NotFound.into()))?;
            LoadedText::from_bytes(&bytes)
        }

        fn save(&self, path: &Path, text: &str, format: FileFormat) -> Result<(), StorageError> {
            self.files
                .borrow_mut()
                .insert(path.to_path_buf(), format.encoding.encode(text));
            self.saves.set(self.saves.get() + 1);
            Ok(())
        }
    }

    #[test]
    fn t086_closed_tab_releases_document_buffer_with_and_without_split() {
        gtk_thread::run(|| {
            let path = PathBuf::from("/memory/repeated-close.txt");
            let original = "A retained editor needs to release this text.\n".repeat(24_000);
            let store = Rc::new(MemoryStore::default());
            store
                .files
                .borrow_mut()
                .insert(path.clone(), original.as_bytes().to_vec());
            let window = gtk::Window::new();
            let shell = Shell::with_registry(&window, CommandRegistry::with_builtin(), store);
            shell.present();

            for split in [false, true] {
                let tab = shell.open_path(&path).unwrap();
                pump();
                let buffer = tab.engine().buffer().clone();
                let original_buffer = buffer.downgrade();
                buffer.insert(&mut buffer.start_iter(), "x");
                buffer.undo();
                assert_eq!(tab.engine().text(), original);
                if split {
                    tab.split(rustpad_editor::split::SplitOrientation::Horizontal)
                        .unwrap();
                    pump();
                    assert!(tab.focus_secondary());
                    assert!(tab.close_focused_pane());
                    assert_eq!(tab.engine().text(), original);
                }
                shell.close_current();
                assert_eq!(buffer.char_count(), 0, "closed buffer kept its text");
                assert!(!buffer.can_undo(), "closed buffer kept its undo history");
                drop(buffer);
                drop(tab);
                pump();
                assert!(
                    original_buffer.upgrade().is_none(),
                    "closed tab kept its document buffer"
                );
                assert_eq!(shell.tabs().len(), 1);
            }
            window.destroy();
        });
    }

    #[test]
    fn tab_close_button_targets_background_tab_and_honors_cancel_and_save() {
        gtk_thread::run(|| {
            let store = Rc::new(MemoryStore::default());
            let path = PathBuf::from("/memory/notes.txt");
            store
                .files
                .borrow_mut()
                .insert(path.clone(), b"original".to_vec());
            let window = gtk::Window::new();
            let shell =
                Shell::with_registry(&window, CommandRegistry::with_builtin(), store.clone());
            let edited = shell.open_path(&path).unwrap();
            let buffer = edited.engine().view().buffer();
            user_edit(&buffer, |buffer| {
                buffer.insert(&mut buffer.end_iter(), " changes")
            });
            let active = shell.tabs().add_untitled();
            let close_button = |tab: &Tab| {
                shell
                    .tabs()
                    .notebook()
                    .tab_label(tab.page())
                    .unwrap()
                    .last_child()
                    .unwrap()
                    .downcast::<gtk::Button>()
                    .unwrap()
            };
            close_button(&edited).emit_clicked();
            let dialog = shell.prompt.borrow().clone().unwrap();
            dialog.response(gtk::ResponseType::Cancel);
            assert_eq!(shell.current().unwrap().id(), active.id());
            assert_eq!(text(&edited), "original changes");
            assert_eq!(store.saves.get(), 0);

            close_button(&edited).emit_clicked();
            let dialog = shell.prompt.borrow().clone().unwrap();
            dialog.response(gtk::ResponseType::Accept);
            assert!(shell.tabs().tab(edited.id()).is_none());
            assert_eq!(shell.current().unwrap().id(), active.id());
            assert_eq!(store.files.borrow()[&path], b"original changes");

            close_button(&active).emit_clicked();
            assert_eq!(shell.tabs().len(), 1);
            assert_ne!(shell.current().unwrap().id(), active.id());
            window.destroy();
        });
    }

    #[test]
    fn t013_open_save_close_and_format_through_the_shell() {
        gtk_thread::run(|| {
            let store = Rc::new(MemoryStore::default());
            let path = PathBuf::from("/memory/data.json");
            let original = "{\"a\":1}\r\n";
            store
                .files
                .borrow_mut()
                .insert(path.clone(), Encoding::Utf8Bom.encode(original));
            let window = gtk::Window::new();
            let shell = Shell::with_registry(
                &window,
                CommandRegistry::with_builtin(),
                store.clone() as Rc<dyn FileStore>,
            );

            // The pristine untitled tab is reused for the opened file.
            let tab = shell.open_path(&path).unwrap();
            assert_eq!(shell.tabs().len(), 1);
            assert_eq!(text(&tab), original);
            assert_eq!(window.title().unwrap().as_str(), "data.json - RustPad");
            assert!(!tab.is_dirty());
            assert!(!tab.engine().buffer().can_undo(), "loading is not undoable");

            let buffer = tab.engine().view().buffer();
            user_edit(&buffer, |b| b.insert(&mut b.start_iter(), " "));
            assert!(tab.is_dirty());
            assert_eq!(window.title().unwrap().as_str(), "*data.json - RustPad");

            // Cancel the actual unsaved changes dialog.
            shell.close_current();
            assert_eq!(shell.tabs().len(), 1);
            assert_eq!(shell.current().unwrap().id(), tab.id());
            let dialog = shell.prompt.borrow().clone().unwrap();
            dialog.response(gtk::ResponseType::Cancel);
            assert!(tab.is_dirty());
            assert_eq!(text(&tab), " {\"a\":1}\r\n");

            // Ctrl+S saves with the original BOM and line ending.
            assert!(press(&shell, "<Control>s"));
            assert_eq!(store.saves.get(), 1);
            let saved = store.files.borrow().get(&path).cloned().unwrap();
            assert_eq!(saved, Encoding::Utf8Bom.encode(" {\"a\":1}\r\n"));
            assert!(!tab.is_dirty());
            assert_eq!(window.title().unwrap().as_str(), "data.json - RustPad");

            // A failed open reports a status and changes nothing.
            assert!(shell.open_path(Path::new("/memory/missing.json")).is_err());
            assert_eq!(shell.tabs().len(), 1);
            assert_eq!(text(&tab), " {\"a\":1}\r\n");
            assert!(shell.status_label().text().contains("missing.json"));

            // Formatter slot: the real default handler formats the tab.
            assert!(press(&shell, "<Control>n"));
            let json = shell.current().unwrap();
            assert!(json.engine().set_language(Some(Language::Json)));
            json.engine().load("{\"a\":[1,2]}");
            assert!(press(&shell, "<Control><Alt>f"));
            let formatted = text(&json);
            assert!(formatted.starts_with("{\n  \"a\""), "{formatted}");
            assert!(formatted.contains("\n    1,\n    2\n"), "{formatted}");
            assert_eq!(shell.status_label().text().as_str(), "JSON formatted");
            assert!(json.engine().buffer().can_undo());
            json.engine().load("{,}");
            assert!(press(&shell, "<Control><Alt>v"));
            assert_eq!(text(&json), "{,}");
            assert!(shell.status_label().has_css_class("error"));

            // Clean tabs close at once; the host keeps one blank document.
            shell.close_current();
            assert_eq!(shell.tabs().len(), 1);
            shell.close_current();
            assert_eq!(shell.tabs().len(), 1);
            let blank = shell.current().unwrap();
            assert_ne!(blank.id(), tab.id());
            assert_eq!(text(&blank), "");
            let shown = window.title().unwrap();
            assert!(shown.starts_with("Untitled") && shown.ends_with("RustPad"));

            shell.show_status(StatusKind::Info, "ready");
            assert!(!shell.status_label().has_css_class("error"));
            window.destroy();
        });
    }
}
