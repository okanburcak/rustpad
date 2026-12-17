//! Core wiring: connects the shell, document commands, tab host, language
//! menu, view preferences, theme controller and status area. Provides action
//! slots so later tickets (T020) can install custom handlers without touching
//! the shell.
//!
//! Layout:
//!   `register_language_actions` – one parameterised win.set-language action
//!   `populate_language_menu`    – View > Language submenu items
//!   `wire_view_preferences`     – syntax highlighting toggle
//!   `wire_appearance`           – theme controller, style schemes, menu
//!   `register_format_action`    – reserved slot for T020 formatters
//!
//! Each function takes `&Rc<Shell>` so signal closures can safely capture
//! a `Weak<Shell>`. Call `install_wiring` after creating the shell.

use std::rc::Rc;

use gtk::gio;
use gtk::glib;
use gtk::prelude::*;
use sourceview5::prelude::BufferExt;

use crate::appearance::{ThemeController, ThemeMode};
use crate::ports::{EditorEngine, Language, StatusKind};
use crate::shell::Shell;

/// Register the language menu and syntax toggle for the first editor frame.
pub(crate) fn install_document_view_actions(shell: &Rc<Shell>) {
    register_language_actions(shell);
    populate_language_menu(shell);
    wire_view_preferences(shell);
}

/// Install all core wiring into `shell`. Must be called after the shell has
/// been created with `CommandRegistry::with_builtin()`.
pub fn install_wiring(shell: &Rc<Shell>) {
    install_document_view_actions(shell);
    // The shell's own `install_default_handlers` already wires file and edit
    // commands (new-tab, open, save, save-as, close-tab, quit, undo, redo,
    // cut, copy, paste, select-all, pretty-print, minify, validate).
    // Install T034 developer editing actions (indent, outdent, comment,
    // line ops, folding, markers, bookmarks).
    crate::wiring::editing::install_editing(shell);
    // Re-wrap text-mutating editing actions with the read-only guard.
    guard_editing_actions(shell);
    // Install the per-tab rectangular/multicaret selection controller.
    crate::wiring::selection::install_selection(shell);
    // Install theme controller and apply to all tabs.
    wire_appearance(shell);
    // T049: Find dialog, results panel, search shortcuts and the folder
    // replacement flow (default backup writer; replaceable via
    // `wiring::search::install_search_with` or `SearchWiring::set_writer`).
    crate::wiring::search::install_search(shell);
    // T057: Recent files / Reopen Closed. Launch pre-installs a profile-scoped
    // list when a session profile is available; otherwise use the default.
    if shell.recents().is_none() {
        let recents = crate::recents::install(shell);
        shell.attach_recents(recents);
    }
    // T062: Folder browser side panel and workspace actions.
    let workspace = crate::workspace::install(shell);
    shell.attach_workspace(workspace);
    // T065: encodings, split views, read-only guards, log following and
    // shared per-document watchers/conflicts.
    crate::wiring::session::install_file_modes(shell);
    // T078: all developer tools in the Tools menu, their shortcut actions and
    // the conflict/log-follow entry points. Installed after file modes so the
    // Follow Log submenu exists when Filter Log… is attached to it.
    crate::wiring::tools::install_tools(shell);
    // T088: async ordinary open, shared background progress/cancellation and
    // per-tab rendering/edit budgets for every document.
    let performance = crate::wiring::performance::install_performance(shell);
    performance.sync_tabs(shell);
}

fn guard_editing_actions(shell: &Rc<Shell>) {
    fn guarded(shell: &Rc<Shell>, action: &'static str, run: impl Fn(&Shell) + 'static) {
        if shell.registry().spec(action).is_none() {
            return;
        }
        let weak = Rc::downgrade(shell);
        let handler: crate::shell::Handler = Rc::new(move || {
            let Some(shell) = weak.upgrade() else {
                return;
            };
            if shell.current().is_some_and(|tab| tab.is_read_only()) {
                shell.show_status(
                    StatusKind::Error,
                    format!("{action}: the document is read-only"),
                );
                shell.focus_editor();
                return;
            }
            run(&shell);
        });
        let _ = shell.registry().set_handler(action, handler);
    }

    guarded(shell, "indent", |shell| {
        if let Some(tab) = shell.current() {
            let buffer = tab.engine().buffer();
            match rustpad_editor::indent::indent(buffer, 4, true) {
                Ok(()) => shell.show_status(StatusKind::Info, "Indented"),
                Err(e) => shell.show_status(StatusKind::Error, format!("Cannot indent: {e}")),
            }
            shell.tabs().changed();
            shell.schedule_state_after_change();
        }
        shell.focus_editor();
    });
    guarded(shell, "outdent", |shell| {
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
            shell.tabs().changed();
            shell.schedule_state_after_change();
        }
        shell.focus_editor();
    });
    guarded(shell, "toggle-comment", |shell| {
        if let Some(tab) = shell.current() {
            let buffer = tab.engine().buffer();
            let source_id = rustpad_editor::indent::buffer_source_id(buffer);
            let msg = match rustpad_editor::indent::toggle_comment(buffer, source_id.as_deref()) {
                Ok(()) => "Comment toggled".to_string(),
                Err(e) => format!("Cannot toggle comment: {e}"),
            };
            shell.show_status(StatusKind::Info, msg);
            shell.tabs().changed();
            shell.schedule_state_after_change();
        }
        shell.focus_editor();
    });
    for action in rustpad_editor::lines::LineAction::ALL {
        let name = action.action_name();
        if shell.registry().spec(name).is_none() {
            continue;
        }
        let weak = Rc::downgrade(shell);
        let handler: crate::shell::Handler = Rc::new(move || {
            let Some(shell) = weak.upgrade() else {
                return;
            };
            if shell.current().is_some_and(|tab| tab.is_read_only()) {
                shell.show_status(
                    StatusKind::Error,
                    format!("{name}: the document is read-only"),
                );
                shell.focus_editor();
                return;
            }
            if let Some(tab) = shell.current() {
                let label = action.label().replace('_', "");
                match rustpad_editor::lines::run(tab.engine(), action) {
                    Ok(Some(_)) => {
                        shell.show_status(StatusKind::Info, label);
                        shell.tabs().changed();
                        shell.schedule_state_after_change();
                    }
                    Ok(None) => {
                        shell.show_status(StatusKind::Info, format!("{label}: nothing to do"))
                    }
                    Err(e) => shell.show_status(StatusKind::Error, format!("{label}: {e}")),
                }
            }
            shell.focus_editor();
        });
        let _ = shell.registry().set_handler(name, handler);
    }
    guarded(shell, "smart-newline", |shell| {
        if let Some(tab) = shell.current() {
            match crate::wiring::editing::apply_smart_newline(tab.engine()) {
                Ok(()) => shell.show_status(StatusKind::Info, "Smart newline"),
                Err(e) => shell.show_status(StatusKind::Error, format!("Smart newline: {e}")),
            }
            shell.tabs().changed();
            shell.schedule_state_after_change();
        }
        shell.focus_editor();
    });
}

// ---------------------------------------------------------------------------
// Language menu – one parameterised GAction `set-language` taking a string
// parameter (the language source id, empty for Plain Text).
// ---------------------------------------------------------------------------

/// Register `win.set-language` as a parameterised action that takes a string
/// parameter (the language source id, or empty for Plain Text). The action
/// is stateful so menu checkmarks work automatically: the state is the
/// current language id. The initial state matches the default tab (Plain Text).
fn register_language_actions(shell: &Rc<Shell>) {
    if shell.actions().lookup_action("set-language").is_some() {
        return;
    }

    let state_v = "".to_variant();
    let action =
        gio::SimpleAction::new_stateful("set-language", Some(glib::VariantTy::STRING), &state_v);
    let weak = Rc::downgrade(shell);
    action.connect_activate(move |_action, parameter| {
        let Some(shell) = weak.upgrade() else {
            return;
        };
        let lid: String = parameter
            .and_then(|v| v.get::<String>())
            .unwrap_or_default();
        if let Some(tab) = shell.current() {
            let lang = if lid.is_empty() {
                None
            } else {
                Language::from_source_id(&lid)
            };
            let label = lang.map_or("Plain Text", Language::label);
            let changed = tab.set_language_override(lang);
            if changed {
                if let Some(action) = shell.actions().lookup_action("set-language") {
                    action.change_state(&lid.to_variant());
                }
                shell.show_status(StatusKind::Info, format!("Language: {label}"));
                shell.tabs().changed();
                shell.schedule_state_after_change();
            }
            shell.focus_editor();
        }
    });
    shell.actions().add_action(&action);

    // Connect tab switches to update the action state.
    let weak = Rc::downgrade(shell);
    shell
        .tabs()
        .notebook()
        .connect_switch_page(move |_, page, _| {
            if let Some(shell) = weak.upgrade() {
                if let Some(tab) = shell.tabs().tab_for_page(page) {
                    update_language_state(&shell, tab.engine().language());
                    if let Some(enabled) = shell
                        .actions()
                        .action_state("syntax-highlighting")
                        .and_then(|state| state.get::<bool>())
                    {
                        for pane in tab.split_workspace().map(|w| w.panes()).unwrap_or_default() {
                            pane.buffer().set_highlight_syntax(enabled);
                        }
                        tab.engine().buffer().set_highlight_syntax(enabled);
                    }
                }
            }
        });

    update_language_state(shell, shell.current().and_then(|t| t.engine().language()));
}

/// Update the set-language action state to reflect the current tab's language.
pub(crate) fn update_language_state(shell: &Shell, language: Option<Language>) {
    let lid = language.map_or("", Language::source_id);
    if let Some(action) = shell.actions().lookup_action("set-language") {
        action.change_state(&lid.to_variant());
    }
}

/// Append menu items to the language submenu.
fn populate_language_menu(shell: &Shell) {
    let menu = shell.language_menu();
    menu.remove_all();

    // Plain Text first.
    let plain = gio::MenuItem::new(Some("Plain Text"), Some("win.set-language('')"));
    menu.append_item(&plain);

    // Separator section.
    let sep = gio::Menu::new();
    menu.append_section(None, &sep);

    for lang in Language::ALL {
        let detailed = format!("win.set-language::{}", lang.source_id());
        let item = gio::MenuItem::new(Some(lang.label()), Some(&detailed));
        menu.append_item(&item);
    }
}

// ---------------------------------------------------------------------------
// View preferences – syntax highlighting toggle (Ctrl+Alt+H).
// ---------------------------------------------------------------------------

fn wire_view_preferences(shell: &Rc<Shell>) {
    let action_name = "syntax-highlighting";
    if shell.actions().lookup_action(action_name).is_some() {
        return;
    }

    // Register the toggle action, defaulting to enabled.
    let action = gio::SimpleAction::new_stateful(action_name, None, &true.to_variant());
    let weak = Rc::downgrade(shell);
    action.connect_activate(move |action, _| {
        let Some(shell) = weak.upgrade() else {
            return;
        };
        let state: bool = action.state().and_then(|v| v.get::<bool>()).unwrap_or(true);
        let new_state = !state;
        action.set_state(&new_state.to_variant());
        for tab in shell.tabs().tabs() {
            tab.engine().buffer().set_highlight_syntax(new_state);
        }
        shell.show_status(
            StatusKind::Info,
            format!(
                "Syntax highlighting {}",
                if new_state { "enabled" } else { "disabled" }
            ),
        );
        shell.focus_editor();
    });
    shell.actions().add_action(&action);

    // Inject a menu item into the View menu's first section.
    let item = gio::MenuItem::new(
        Some("_Syntax Highlighting"),
        Some("win.syntax-highlighting"),
    );
    let menu_model = shell.menu_model();
    for i in 0..menu_model.n_items() {
        if let Some(submenu) = menu_model.item_link(i, "submenu") {
            let label_attr = menu_model.item_attribute_value(i, "label", None);
            let is_view = label_attr
                .and_then(|v| v.str().map(|s| s.to_string()))
                .is_some_and(|lbl| lbl == "_View" || lbl == "View");
            if is_view {
                if let Ok(view_menu) = submenu.downcast::<gio::Menu>() {
                    let section = gio::Menu::new();
                    section.append_item(&item);
                    view_menu.prepend_section(None, &section);
                }
                break;
            }
        }
    }

    // Ctrl+Alt+H shortcut.
    if let Some(trigger) = gtk::ShortcutTrigger::parse_string("<Control><Alt>h") {
        shell.shortcuts().add_shortcut(gtk::Shortcut::new(
            Some(trigger),
            Some(gtk::NamedAction::new("win.syntax-highlighting")),
        ));
    }
}

// ---------------------------------------------------------------------------
// Theme appearance – controller, style schemes, menu
// ---------------------------------------------------------------------------

/// Install the ThemeController, apply it to all existing tabs, and add
/// Light/Dark/Follow System choices to the View menu.
fn wire_appearance(shell: &Rc<Shell>) {
    if shell.theme_controller().is_some() {
        return;
    }
    let ctrl = ThemeController::new(&gtk::prelude::WidgetExt::display(shell.window()));
    let weak = Rc::downgrade(shell);
    ctrl.set_listener(Rc::new(move |_effective| {
        let Some(shell) = weak.upgrade() else {
            return;
        };
        apply_theme_to_tabs(&shell);
    }));
    shell.set_theme_controller(ctrl.clone());

    // Apply style scheme and CSS to every existing tab.
    apply_theme_to_tabs(shell);

    // Also apply to new tabs as they are created.
    let weak = Rc::downgrade(shell);
    shell
        .tabs()
        .notebook()
        .connect_page_added(move |_, page, _| {
            let Some(shell) = weak.upgrade() else {
                return;
            };
            if let Some(tab) = shell.tabs().tab_for_page(page) {
                if let Some(ctrl) = shell.theme_controller() {
                    let scheme = style_scheme_for(ctrl.effective());
                    if let Some(scheme) = &scheme {
                        tab.engine().buffer().set_style_scheme(Some(scheme));
                    }
                }
            }
        });

    // Register theme-switch actions and add a submenu to the View menu.
    register_theme_actions(shell);
    add_theme_menu(shell);
}

/// Apply the current theme's style scheme to all open buffers.
fn apply_theme_to_tabs(shell: &Shell) {
    let ctrl = shell.theme_controller();
    let Some(ctrl) = ctrl else {
        return;
    };
    let scheme = style_scheme_for(ctrl.effective());
    for tab in shell.tabs().tabs() {
        if let Some(scheme) = &scheme {
            tab.engine().buffer().set_style_scheme(Some(scheme));
        }
    }
}

/// Choose a GtkSourceView style scheme matching the effective theme.
fn style_scheme_for(mode: ThemeMode) -> Option<sourceview5::StyleScheme> {
    crate::appearance::style_scheme_for_mode(mode)
}

/// Register win.theme-light, win.theme-dark, win.theme-follow-system actions.
fn register_theme_actions(shell: &Rc<Shell>) {
    let actions = shell.actions();
    for mode in ThemeMode::ALL {
        let action_name = theme_action_name(mode);
        if actions.lookup_action(action_name).is_some() {
            continue;
        }
        let action = gio::SimpleAction::new(action_name, None);
        let weak = Rc::downgrade(shell);
        action.connect_activate(move |_, _| {
            let Some(shell) = weak.upgrade() else {
                return;
            };
            if let Some(ctrl) = shell.theme_controller() {
                ctrl.set_mode(mode);
                shell.show_status(StatusKind::Info, format!("Theme: {}", mode.label()));
            }
        });
        actions.add_action(&action);
    }
    let action = gio::SimpleAction::new("theme-preview", None);
    let weak = Rc::downgrade(shell);
    action.connect_activate(move |_, _| {
        if let Some(shell) = weak.upgrade() {
            show_theme_preview(&shell);
        }
    });
    actions.add_action(&action);
}

fn show_theme_preview(shell: &Shell) {
    let Some(controller) = shell.theme_controller() else {
        return;
    };
    let dialog = gtk::Dialog::builder()
        .title("Theme Preview")
        .transient_for(shell.window())
        .modal(true)
        .destroy_with_parent(true)
        .build();
    dialog.add_button("_Close", gtk::ResponseType::Close);
    dialog.connect_response(|dialog, _| dialog.close());
    let previews = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    previews.set_margin_top(12);
    previews.set_margin_bottom(12);
    previews.set_margin_start(12);
    previews.set_margin_end(12);
    for mode in [ThemeMode::Light, ThemeMode::Dark] {
        previews.append(controller.preview(mode).widget());
    }
    dialog.content_area().append(&previews);
    dialog.present();
}

fn theme_action_name(mode: ThemeMode) -> &'static str {
    match mode {
        ThemeMode::Light => "theme-light",
        ThemeMode::Dark => "theme-dark",
        ThemeMode::FollowSystem => "theme-follow-system",
    }
}

/// Add a Theme submenu to the View menu.
fn add_theme_menu(shell: &Shell) {
    let menu_model = shell.menu_model();
    for i in 0..menu_model.n_items() {
        let label_attr = menu_model.item_attribute_value(i, "label", None);
        let is_view = label_attr
            .and_then(|v| v.str().map(|s| s.to_string()))
            .is_some_and(|lbl| lbl == "_View" || lbl == "View");
        if !is_view {
            continue;
        }
        if let Some(view_menu) = menu_model
            .item_link(i, "submenu")
            .and_then(|l| l.downcast::<gio::Menu>().ok())
        {
            let theme_menu = gio::Menu::new();
            for mode in ThemeMode::ALL {
                let label = mode.label();
                let action = format!("win.{}", theme_action_name(mode));
                theme_menu.append(Some(label), Some(&action));
            }
            theme_menu.append(Some("_Preview Themes…"), Some("win.theme-preview"));
            let section = gio::Menu::new();
            section.append_submenu(Some("_Theme"), &theme_menu);
            view_menu.append_section(None, &section);
        }
        break;
    }
}

// ---------------------------------------------------------------------------
// Action slots for T020 (formatting registration)
// ---------------------------------------------------------------------------

/// Reserved slot for T020: replace the handler for a formatter action.
/// Returns true if the action exists and the handler was installed.
pub fn register_format_action(
    shell: &Rc<Shell>,
    action: &'static str,
    handler: crate::shell::Handler,
) -> bool {
    if shell.registry().spec(action).is_some() {
        let _ = shell.registry().set_handler(action, handler);
        true
    } else {
        false
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::gtk_thread;
    use crate::shell::CommandRegistry;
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

    // ------------------------------------------------------------------
    // Language menu tests
    // ------------------------------------------------------------------

    #[test]
    fn t019_language_menu_has_all_languages() {
        gtk_thread::run(|| {
            let window = gtk::Window::new();
            let shell = Shell::with_registry(
                &window,
                CommandRegistry::with_builtin(),
                Rc::new(TestStore::default()) as Rc<dyn FileStore>,
            );
            install_wiring(&shell);
            shell.present();
            pump();

            let lang_menu = shell.language_menu();
            // Plain Text + separator + 3 languages = at least 5 entries
            assert!(
                lang_menu.n_items() >= 5,
                "language menu has {} items (expected >= 5)",
                lang_menu.n_items()
            );

            // First item is "Plain Text".
            let first_label = lang_menu
                .item_attribute_value(0, "label", None)
                .and_then(|v| v.str().map(|s| s.to_owned()));
            assert_eq!(first_label.as_deref(), Some("Plain Text"));

            // GMenu stores the action and its string target separately.
            for (label, target) in std::iter::once(("Plain Text", "")).chain(
                Language::ALL
                    .into_iter()
                    .map(|lang| (lang.label(), lang.source_id())),
            ) {
                let matches = (0..lang_menu.n_items()).filter(|&i| {
                    let attr = |name| lang_menu.item_attribute_value(i, name, None);
                    attr("action") == Some("win.set-language".to_variant())
                        && attr("target") == Some(target.to_variant())
                        && attr("label") == Some(label.to_variant())
                });
                assert_eq!(matches.count(), 1, "menu entry for {label}");
            }

            window.destroy();
        });
    }

    #[test]
    fn t019_language_switching_through_menu_actions() {
        gtk_thread::run(|| {
            let window = gtk::Window::new();
            let shell = Shell::with_registry(
                &window,
                CommandRegistry::with_builtin(),
                Rc::new(TestStore::default()) as Rc<dyn FileStore>,
            );
            install_wiring(&shell);
            shell.present();
            pump();

            let tab = shell.current().unwrap();
            assert!(tab.engine().language().is_none());

            // Activate with the same target that GMenu supplies.
            window
                .activate_action("win.set-language", Some(&"json".to_variant()))
                .unwrap();
            pump();
            assert_eq!(tab.engine().language(), Some(Language::Json));
            assert!(
                shell.status_label().text().contains("JSON"),
                "status: {}",
                shell.status_label().text()
            );

            // Switch to XML
            window
                .activate_action("win.set-language", Some(&"xml".to_variant()))
                .unwrap();
            pump();
            assert_eq!(tab.engine().language(), Some(Language::Xml));

            shell.registry().dispatch("new-tab");
            pump();
            let action = shell.actions().lookup_action("set-language").unwrap();
            assert_eq!(action.state(), Some("".to_variant()));
            shell.tabs().notebook().set_current_page(Some(0));
            pump();
            assert_eq!(action.state(), Some("xml".to_variant()));

            // Back to Plain Text
            window
                .activate_action("win.set-language", Some(&"".to_variant()))
                .unwrap();
            pump();
            assert!(tab.engine().language().is_none());

            window.destroy();
        });
    }

    // ------------------------------------------------------------------
    // View preferences tests
    // ------------------------------------------------------------------

    #[test]
    fn t019_syntax_highlighting_toggle_installed_and_works() {
        gtk_thread::run(|| {
            let window = gtk::Window::new();
            let shell = Shell::with_registry(
                &window,
                CommandRegistry::with_builtin(),
                Rc::new(TestStore::default()) as Rc<dyn FileStore>,
            );
            install_wiring(&shell);
            shell.present();
            pump();

            let action = shell
                .actions()
                .lookup_action("syntax-highlighting")
                .expect("syntax-highlighting action exists");
            let state: bool = action
                .state()
                .and_then(|v| v.get::<bool>())
                .unwrap_or(false);
            assert!(state, "syntax highlighting defaults to enabled");

            // Toggle off.
            window
                .activate_action("win.syntax-highlighting", None)
                .unwrap();
            pump();
            let state2: bool = action.state().and_then(|v| v.get::<bool>()).unwrap_or(true);
            assert!(!state2, "syntax highlighting toggled off");

            // Toggle back on.
            window
                .activate_action("win.syntax-highlighting", None)
                .unwrap();
            pump();
            let state3: bool = action
                .state()
                .and_then(|v| v.get::<bool>())
                .unwrap_or(false);
            assert!(state3, "syntax highlighting toggled back on");

            window.destroy();
        });
    }

    // ------------------------------------------------------------------
    // Action slot tests
    // ------------------------------------------------------------------

    #[test]
    fn t020_untitled_selection_routes_without_changing_language() {
        gtk_thread::run(|| {
            let window = gtk::Window::new();
            let shell = Shell::new(&window);
            install_wiring(&shell);
            shell.present();
            pump();
            let tab = shell.current().unwrap();
            let engine = tab.engine();
            let original = "ğ [1,2] tail";
            engine.load(original);
            engine.select("ğ ".len().."ğ [1,2]".len()).unwrap();
            window.activate_action("win.pretty-print", None).unwrap();
            assert_eq!(engine.text(), "ğ [\n  1,\n  2\n] tail");
            assert_eq!(engine.language(), None);
            window.activate_action("win.undo", None).unwrap();
            assert_eq!(engine.text(), original);
            engine.load("{,}");
            let before = engine.version();
            window.activate_action("win.validate", None).unwrap();
            assert_eq!(engine.text(), "{,}");
            assert_eq!(engine.version(), before);
            assert!(shell.status_label().text().contains("Invalid JSON"));
            assert!(engine.view().is_focus());
            window.destroy();
        });
    }

    #[test]
    fn t019_action_slots_available_for_t020() {
        gtk_thread::run(|| {
            let window = gtk::Window::new();
            let shell = Shell::with_registry(
                &window,
                CommandRegistry::with_builtin(),
                Rc::new(TestStore::default()) as Rc<dyn FileStore>,
            );
            install_wiring(&shell);

            for action in &["pretty-print", "minify", "validate"] {
                assert!(
                    shell.registry().spec(action).is_some(),
                    "{action} spec exists"
                );
                assert!(
                    shell.registry().has_handler(action),
                    "{action} has default handler"
                );
            }

            let handler = Rc::new(|| {});
            assert!(register_format_action(
                &shell,
                "pretty-print",
                handler.clone()
            ));
            assert!(register_format_action(&shell, "minify", handler.clone()));
            assert!(register_format_action(&shell, "validate", handler.clone()));
            assert!(!register_format_action(&shell, "no-such-action", handler));

            window.destroy();
        });
    }

    // ------------------------------------------------------------------
    // Acceptance: real window operations
    // ------------------------------------------------------------------

    #[test]
    fn t019_acceptance_window_operations() {
        gtk_thread::run(|| {
            let window = gtk::Window::new();
            let store = Rc::new(TestStore::default()) as Rc<dyn FileStore>;
            let shell =
                Shell::with_registry(&window, CommandRegistry::with_builtin(), store.clone());
            install_wiring(&shell);
            shell.present();
            pump();

            // ---- New ----
            assert_eq!(shell.tabs().len(), 1);
            shell.registry().dispatch("new-tab");
            pump();
            assert_eq!(shell.tabs().len(), 2);
            let second = shell.current().unwrap();
            assert_eq!(second.title(), "Untitled 2");
            assert!(second.engine().view().is_focus());

            // Keep the second tab non-pristine so Open creates a third tab.
            second.engine().buffer().insert_at_cursor("draft");
            // ---- Open ----
            let path = PathBuf::from("/test/data.json");
            store
                .save(&path, "{\"a\":1}", FileFormat::default())
                .unwrap();
            let tab = shell.open_path(&path).unwrap();
            assert_eq!(tab.title(), "data.json");
            assert!(!tab.is_dirty());

            // ---- Dirty title ----
            let buf = tab.engine().buffer();
            buf.begin_user_action();
            buf.insert(&mut buf.end_iter(), " edit");
            buf.end_user_action();
            pump();
            assert!(tab.is_dirty());
            assert!(window.title().unwrap().starts_with('*'));
            assert!(window.title().unwrap().contains("data.json"));

            // ---- Save As ----
            // Since the tab already has a path, save works directly.
            shell.save_current();
            pump();
            assert!(!tab.is_dirty());
            assert!(!window.title().unwrap().starts_with('*'));

            // ---- Undo/Redo ----
            // Switch to the first tab first so undo/redo act on it.
            let tabs = shell.tabs();
            tabs.notebook().set_current_page(Some(0));
            pump();
            let first_tab = shell.current().unwrap();
            let fb = first_tab.engine().buffer();
            fb.begin_user_action();
            fb.insert(&mut fb.end_iter(), "hello");
            fb.end_user_action();
            assert_eq!(first_tab.engine().text(), "hello");
            window.activate_action("win.undo", None).unwrap();
            assert_eq!(first_tab.engine().text(), "");
            window.activate_action("win.redo", None).unwrap();
            assert_eq!(first_tab.engine().text(), "hello");

            // ---- Close with unsaved warning ----
            // Switch to the data.json tab.
            let tabs = shell.tabs();
            let close_tab = tabs
                .tabs()
                .iter()
                .find(|t| t.title() == "data.json")
                .cloned()
                .expect("data.json tab must exist");
            let close_idx = tabs
                .notebook()
                .page_num(close_tab.page())
                .expect("open page");
            tabs.notebook().set_current_page(Some(close_idx));
            pump();
            let cb = close_tab.engine().buffer();
            cb.begin_user_action();
            cb.insert(&mut cb.end_iter(), "unsaved");
            cb.end_user_action();
            pump();
            shell.close_current();
            let prompt = shell.prompt.borrow().clone().unwrap();
            prompt.response(gtk::ResponseType::Cancel);
            pump();
            assert!(shell.tabs().tab(close_tab.id()).is_some());
            assert!(close_tab.is_dirty());
            shell.close_current();
            let prompt = shell.prompt.borrow().clone().unwrap();
            prompt.response(gtk::ResponseType::Reject);
            pump();
            assert!(
                shell.tabs().tab(close_tab.id()).is_none(),
                "Discard removes tab"
            );
            assert_eq!(shell.tabs().len(), 2);

            assert_eq!(second.engine().text(), "draft");

            // ---- Reorder ----
            let tabs = shell.tabs();
            let notebook = tabs.notebook();
            let ids_orig: Vec<_> = tabs.tabs().iter().map(|t| t.id()).collect();
            let page_count = notebook.n_pages();
            if page_count >= 2 {
                let page0 = notebook.nth_page(Some(0)).unwrap();
                // Move first page to the end.
                notebook.reorder_child(&page0, Some(page_count - 1));
                pump();
                let ids_after: Vec<_> = tabs.tabs().iter().map(|t| t.id()).collect();
                assert_ne!(ids_after[0], ids_orig[0], "reorder changes position");
            }

            // ---- Focus on new tab ----
            shell.registry().dispatch("new-tab");
            pump();
            assert!(shell.current().unwrap().engine().view().is_focus());

            // ---- Dirty status label ----
            let new_tab = shell.current().unwrap();
            assert!(!new_tab.is_dirty());
            let nb = new_tab.engine().buffer();
            nb.begin_user_action();
            nb.insert(&mut nb.end_iter(), "x");
            nb.end_user_action();
            pump();
            assert!(new_tab.is_dirty());
            assert!(window.title().unwrap().starts_with('*'));

            window.destroy();
        });
    }

    /// Check that focus is maintained across tab switches.
    #[test]
    fn t019_focus_across_tab_changes() {
        gtk_thread::run(|| {
            let window = gtk::Window::new();
            let shell = Shell::with_registry(
                &window,
                CommandRegistry::with_builtin(),
                Rc::new(TestStore::default()) as Rc<dyn FileStore>,
            );
            install_wiring(&shell);
            shell.present();
            pump();

            // The first tab has focus.
            assert!(shell.current().unwrap().engine().view().is_focus());

            // Create a second tab.
            shell.registry().dispatch("new-tab");
            pump();
            let tab2 = shell.current().unwrap();
            assert!(tab2.engine().view().is_focus());

            // Switch back to the first tab via notebook API.
            let notebook = shell.tabs().notebook();
            notebook.set_current_page(Some(0));
            pump();
            // After the switch-page signal, focus should go to the first tab.
            let tab1 = shell.current().unwrap();
            assert!(tab1.engine().view().is_focus());

            window.destroy();
        });
    }
}
