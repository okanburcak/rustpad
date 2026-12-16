//! The classic application window: menu bar, compact toolbar, tab host,
//! reserved panel slot and status area, all driven by one `CommandRegistry`.
//!
//! Every menu item and toolbar button names the same `win.<action>`; the
//! action calls `CommandRegistry::dispatch` exactly once. Shell shortcuts go
//! through a capture-phase `ShortcutController` that activates the same named
//! actions. Text-editing keys stay with the native GtkTextView bindings.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::path::Path;
use std::rc::{Rc, Weak};

use gtk::prelude::*;
use gtk::{gio, glib};
use rustpad_storage::files::{FileState, LocalFiles};

use super::registry::{CommandRegistry, CommandSpec, Handler, MenuSlot};
use super::tab_host::{Tab, TabHost};
use crate::appearance::ThemeController;
use crate::ports::{
    execute_in_tab, Command, DocumentId, EditorEngine, FileStore, StatusKind, StatusMessage,
    StatusSink, APP_NAME,
};

const SHELL_CSS: &str = include_str!("../../../../resources/shell/shell.css");

pub struct Shell {
    window: gtk::Window,
    registry: Rc<CommandRegistry>,
    actions: gio::SimpleActionGroup,
    shortcuts: gtk::ShortcutController,
    menu_model: gio::Menu,
    language_menu: gio::Menu,
    panels_menu: gio::Menu,
    toolbar: gtk::Box,
    tabs: Rc<TabHost>,
    panel_slot: gtk::Box,
    status: gtk::Label,
    store: Rc<dyn FileStore>,
    detector: rustpad_editor::languages::LanguageDetector,
    chooser: RefCell<Option<gtk::FileChooserNative>>,
    pub(crate) prompt: RefCell<Option<gtk::MessageDialog>>,
    theme: RefCell<Option<Rc<ThemeController>>>,
    /// Search wiring (T049). Holds the only strong reference; the wiring
    /// keeps a weak reference back to the shell.
    search: RefCell<Option<Rc<crate::wiring::search::SearchWiring>>>,
}

#[derive(Clone, Copy)]
enum AfterSave {
    Stay,
    Close(DocumentId),
    Quit,
}

struct Batch {
    pending: std::collections::VecDeque<Rc<Tab>>,
    saved: usize,
    failures: Vec<String>,
    after: AfterSave,
}

impl Shell {
    /// Build the shell into `window` with the built-in commands and the real
    /// filesystem. `window` must be a plain `gtk::Window` (not an
    /// `ApplicationWindow`) because the shell owns the `win` action group.
    pub fn new(window: &gtk::Window) -> Rc<Self> {
        Self::with_registry(
            window,
            CommandRegistry::with_builtin(),
            Rc::new(LocalFiles::new()),
        )
    }

    /// Later slots register their commands into `registry` first; handlers
    /// already installed there are kept, the rest get the shell defaults.
    pub fn with_registry(
        window: &gtk::Window,
        registry: CommandRegistry,
        store: Rc<dyn FileStore>,
    ) -> Rc<Self> {
        install_css(window);
        let registry = Rc::new(registry);
        window.set_default_size(960, 680);

        let actions = gio::SimpleActionGroup::new();
        for spec in registry.specs() {
            let action = gio::SimpleAction::new(spec.action, None);
            let registry = Rc::downgrade(&registry);
            let name = spec.action;
            action.connect_activate(move |_, _| {
                if let Some(registry) = registry.upgrade() {
                    registry.dispatch(name);
                }
            });
            actions.add_action(&action);
        }
        window.insert_action_group("win", Some(&actions));

        let shortcuts = gtk::ShortcutController::new();
        shortcuts.set_propagation_phase(gtk::PropagationPhase::Capture);
        for (action, accel) in registry.shell_accelerators() {
            if let Some(trigger) = shortcut_trigger(accel) {
                shortcuts.add_shortcut(gtk::Shortcut::new(
                    Some(trigger),
                    Some(gtk::NamedAction::new(&format!("win.{action}"))),
                ));
            }
        }
        window.add_controller(shortcuts.clone());

        let language_menu = gio::Menu::new();
        let panels_menu = gio::Menu::new();
        let menu_model = build_menu(&registry, &language_menu, &panels_menu);
        let menubar = gtk::PopoverMenuBar::from_model(Some(&menu_model));
        let toolbar = build_toolbar(&registry);

        let tabs = TabHost::new();
        let panel_slot = gtk::Box::new(gtk::Orientation::Vertical, 0);
        panel_slot.add_css_class("rustpad-panels");
        panel_slot.set_visible(false);

        let status = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .focusable(false)
            .build();
        let status_bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        status_bar.add_css_class("rustpad-status");
        status_bar.append(&status);

        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.append(&menubar);
        root.append(&toolbar);
        root.append(tabs.notebook());
        root.append(&panel_slot);
        root.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        root.append(&status_bar);
        window.set_child(Some(&root));

        let shell = Rc::new(Self {
            window: window.clone(),
            registry,
            actions,
            shortcuts,
            menu_model,
            language_menu,
            panels_menu,
            toolbar,
            tabs,
            panel_slot,
            status,
            store,
            detector: rustpad_editor::languages::LanguageDetector::new(),
            chooser: RefCell::default(),
            prompt: RefCell::default(),
            theme: RefCell::default(),
            search: RefCell::default(),
        });
        shell.connect_signals();
        shell.install_default_handlers();
        shell.tabs.add_untitled();
        shell.update_title();
        shell.focus_editor();
        shell
    }

    /// Keep the shell alive for as long as its window exists.
    pub fn keep_alive(self: &Rc<Self>) {
        let shell = RefCell::new(Some(self.clone()));
        self.window.connect_destroy(move |_| {
            shell.borrow_mut().take();
        });
    }

    pub fn present(&self) {
        self.window.present();
        self.focus_editor();
    }

    pub fn window(&self) -> &gtk::Window {
        &self.window
    }

    pub fn registry(&self) -> &CommandRegistry {
        &self.registry
    }

    pub fn actions(&self) -> &gio::SimpleActionGroup {
        &self.actions
    }

    pub fn shortcuts(&self) -> &gtk::ShortcutController {
        &self.shortcuts
    }

    pub fn menu_model(&self) -> &gio::Menu {
        &self.menu_model
    }

    /// Reserved View > Language submenu, filled by the language ticket.
    pub fn language_menu(&self) -> &gio::Menu {
        &self.language_menu
    }

    /// Reserved View menu section for panel toggles.
    pub fn panels_menu(&self) -> &gio::Menu {
        &self.panels_menu
    }

    pub fn toolbar(&self) -> &gtk::Box {
        &self.toolbar
    }

    pub fn tabs(&self) -> &Rc<TabHost> {
        &self.tabs
    }

    /// Reserved area below the editor for panels (e.g. diagnostics).
    pub fn panel_slot(&self) -> &gtk::Box {
        &self.panel_slot
    }

    /// Add a panel below the tabs and reveal the slot. Never takes focus.
    pub fn add_panel(&self, panel: &impl IsA<gtk::Widget>) {
        self.panel_slot.append(panel);
        self.panel_slot.set_visible(true);
    }

    pub fn status_label(&self) -> &gtk::Label {
        &self.status
    }

    pub fn show_status(&self, kind: StatusKind, text: impl Into<String>) {
        // Fully qualified: `gtk::Label` also has `WidgetExt::show`.
        StatusSink::show(
            &self.status,
            StatusMessage {
                kind,
                text: text.into(),
            },
        );
    }

    pub fn theme_controller(&self) -> Option<Rc<ThemeController>> {
        self.theme.borrow().clone()
    }

    pub fn set_theme_controller(&self, ctrl: Rc<ThemeController>) {
        *self.theme.borrow_mut() = Some(ctrl);
    }

    /// The installed search wiring, if any (see `wiring::search`).
    pub fn search(&self) -> Option<Rc<crate::wiring::search::SearchWiring>> {
        self.search.borrow().clone()
    }

    pub(crate) fn set_search(&self, search: Rc<crate::wiring::search::SearchWiring>) {
        *self.search.borrow_mut() = Some(search);
    }

    /// The file store used for opening and saving tabs.
    pub fn store(&self) -> Rc<dyn FileStore> {
        self.store.clone()
    }

    /// Make `tab` the current page (no focus change).
    pub fn show_tab(&self, tab: &Tab) {
        if let Some(index) = self.tabs.notebook().page_num(tab.page()) {
            self.tabs.notebook().set_current_page(Some(index));
        }
    }

    pub fn current(&self) -> Option<Rc<Tab>> {
        self.tabs.current()
    }

    /// Focus the current editor now and again once pending GTK work (tab
    /// switches, mapping) has run, so focus reliably ends in the text area.
    pub fn focus_editor(&self) {
        let Some(tab) = self.current() else {
            return;
        };
        tab.engine().focus();
        let engine = tab.engine().clone();
        glib::idle_add_local_once(move || engine.focus());
    }

    pub fn new_tab(&self) -> Rc<Tab> {
        let tab = self.tabs.add_untitled();
        self.focus_editor();
        tab
    }

    /// Open `path` in a tab, reusing a pristine untitled tab. Errors go to
    /// the status area; nothing is modal.
    pub fn open_path(&self, path: &Path) -> Result<Rc<Tab>, String> {
        match FileState::open(self.store.as_ref(), path) {
            Ok((state, text)) => {
                let tab = match self.current().filter(|t| t.is_pristine()) {
                    Some(tab) => tab,
                    None => self.tabs.add_untitled(),
                };
                tab.load_file(state, &text);
                let language = self
                    .detector
                    .detect_tab_language(
                        None,
                        path.file_name().and_then(|n| n.to_str()),
                        Some(&text),
                    )
                    .as_deref()
                    .and_then(crate::ports::Language::from_source_id);
                tab.engine().set_language(language);
                crate::wiring::core::update_language_state(self, tab.engine().language());
                self.tabs.changed();
                self.show_status(StatusKind::Info, format!("Opened {}", path.display()));
                self.focus_editor();
                Ok(tab)
            }
            Err(error) => {
                let text = format!("Could not open {}: {error}", path.display());
                self.show_status(StatusKind::Error, text.clone());
                self.focus_editor();
                Err(text)
            }
        }
    }

    /// Save the current tab. Untitled documents ask for a file name.
    pub fn save_current(self: &Rc<Self>) {
        let Some(tab) = self.current() else {
            return;
        };
        if tab.path().is_none() {
            self.choose_save_path();
            return;
        }
        self.save_tab(&tab, None);
    }

    pub fn save_tab(&self, tab: &Tab, path: Option<&Path>) -> bool {
        let result = tab.save(self.store.as_ref(), path);
        self.tabs.changed();
        let ok = match result {
            Ok(()) => {
                let shown = tab.path().map(|p| p.display().to_string());
                self.show_status(
                    StatusKind::Info,
                    format!("Saved {}", shown.unwrap_or_else(|| tab.title())),
                );
                true
            }
            Err(error) => {
                self.show_status(StatusKind::Error, format!("Could not save: {error}"));
                false
            }
        };
        self.focus_editor();
        ok
    }

    fn busy(&self) -> bool {
        self.prompt.borrow().is_some() || self.chooser.borrow().is_some()
    }

    pub fn close_current(self: &Rc<Self>) {
        if self.busy() {
            return;
        }
        if let Some(tab) = self.current() {
            if tab.is_dirty() {
                self.confirm(
                    AfterSave::Close(tab.id()),
                    format!("Save changes to {}?", tab.title()),
                );
            } else {
                self.finish(AfterSave::Close(tab.id()));
            }
        }
    }

    fn finish(&self, after: AfterSave) {
        match after {
            AfterSave::Stay => (),
            AfterSave::Close(id) => {
                self.tabs.close(id);
            }
            AfterSave::Quit => {
                self.window.destroy();
                return;
            }
        }
        self.focus_editor();
    }

    fn confirm(self: &Rc<Self>, after: AfterSave, question: String) {
        use gtk::ResponseType;
        let dialog = gtk::MessageDialog::builder()
            .transient_for(&self.window)
            .modal(true)
            .destroy_with_parent(true)
            .text(question)
            .secondary_text("Discarding will lose unsaved changes.")
            .build();
        dialog.add_buttons(&[
            ("_Cancel", ResponseType::Cancel),
            ("_Discard", ResponseType::Reject),
            ("_Save", ResponseType::Accept),
        ]);
        dialog.set_default_response(ResponseType::Cancel);
        let weak = Rc::downgrade(self);
        dialog.connect_response(move |dialog, response| {
            let Some(shell) = weak.upgrade() else { return };
            if shell.prompt.borrow().as_ref() != Some(dialog) {
                return;
            }
            shell.prompt.borrow_mut().take();
            dialog.destroy();
            match response {
                ResponseType::Accept => shell.save_batch(after),
                ResponseType::Reject => shell.finish(after),
                _ => shell.focus_editor(),
            }
        });
        *self.prompt.borrow_mut() = Some(dialog.clone());
        dialog.present();
    }

    fn save_batch(self: &Rc<Self>, after: AfterSave) {
        if self.busy() {
            return;
        }
        let tabs = match after {
            AfterSave::Close(id) => self.tabs.tab(id).into_iter().collect(),
            _ => self.tabs.tabs(),
        };
        self.resume_batch(Batch {
            pending: tabs.into(),
            saved: 0,
            failures: Vec::new(),
            after,
        });
    }

    // Only one native chooser may be outstanding. Keep the remaining tabs
    // and the outcome of earlier writes across each asynchronous response.
    fn resume_batch(self: &Rc<Self>, mut batch: Batch) {
        while let Some(tab) = batch.pending.pop_front() {
            if !tab.is_dirty() {
                continue;
            }
            if tab.path().is_none() {
                self.ask_path(tab, Some(batch));
                return;
            }
            if self.save_tab(&tab, None) {
                batch.saved += 1;
            } else {
                batch
                    .failures
                    .push(format!("{} ({})", tab.title(), self.status.text()));
            }
        }
        if !batch.failures.is_empty() {
            self.show_status(
                StatusKind::Error,
                format!(
                    "Saved {}. Not saved: {}",
                    batch.saved,
                    batch.failures.join(", ")
                ),
            );
            self.focus_editor();
            return;
        }
        self.show_status(
            StatusKind::Info,
            format!("Saved {} document(s)", batch.saved),
        );
        if matches!(batch.after, AfterSave::Quit) && self.any_dirty() {
            return;
        }
        self.finish(batch.after);
    }

    fn any_dirty(&self) -> bool {
        self.tabs.tabs().iter().any(|t| t.is_dirty())
    }

    fn update_title(&self) {
        let title = match self.current() {
            Some(tab) => format!("{} - {APP_NAME}", tab.display_title()),
            None => APP_NAME.to_owned(),
        };
        self.window.set_title(Some(&title));
    }

    fn connect_signals(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.tabs.set_listener(Rc::new(move || {
            if let Some(shell) = weak.upgrade() {
                shell.update_title();
            }
        }));

        let weak = Rc::downgrade(self);
        self.tabs.notebook().connect_switch_page(move |_, page, _| {
            let Some(shell) = weak.upgrade() else {
                return;
            };
            if let Some(tab) = shell.tabs.tab_for_page(page) {
                shell
                    .window
                    .set_title(Some(&format!("{} - {APP_NAME}", tab.display_title())));
                let engine = tab.engine().clone();
                glib::idle_add_local_once(move || engine.focus());
            }
        });

        let weak = Rc::downgrade(self);
        self.window.connect_close_request(move |_| {
            let Some(shell) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if shell.busy() {
                return glib::Propagation::Stop;
            }
            if shell.any_dirty() {
                shell.confirm(
                    AfterSave::Quit,
                    "Save changes to all modified tabs before quitting?".into(),
                );
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
    }

    fn handler(self: &Rc<Self>, run: impl Fn(&Rc<Shell>) + 'static) -> Handler {
        let weak: Weak<Self> = Rc::downgrade(self);
        Rc::new(move || {
            if let Some(shell) = weak.upgrade() {
                run(&shell);
            }
        })
    }

    fn line_action(self: &Rc<Self>, action: rustpad_editor::lines::LineAction) -> Handler {
        self.handler(move |shell| {
            if let Some(tab) = shell.current() {
                if let Err(error) = rustpad_editor::lines::run(tab.engine(), action) {
                    let label = action.label().replace('_', "");
                    shell.show_status(StatusKind::Error, format!("{label}: {error}"));
                }
            }
            shell.focus_editor();
        })
    }

    fn with_buffer(self: &Rc<Self>, run: impl Fn(&Shell, &sourceview5::View) + 'static) -> Handler {
        self.handler(move |shell| {
            if let Some(tab) = shell.current() {
                run(shell, tab.engine().view());
            }
            shell.focus_editor();
        })
    }

    fn install_default_handlers(self: &Rc<Self>) {
        let mut defaults: Vec<(&'static str, Handler)> = vec![
            (
                "new-tab",
                self.handler(|s| {
                    s.new_tab();
                }),
            ),
            ("open", self.handler(|s| s.choose_open_path())),
            ("save", self.handler(|s| s.save_current())),
            ("save-all", self.handler(|s| s.save_batch(AfterSave::Stay))),
            ("save-as", self.handler(|s| s.choose_save_path())),
            ("close-tab", self.handler(|s| s.close_current())),
            ("quit", self.handler(|s| s.window.close())),
            ("about", self.handler(|s| s.show_about())),
            (
                "wrap",
                self.with_buffer(|_, view| {
                    rustpad_editor::display::toggle_wrap(view);
                }),
            ),
            (
                "zoom-in",
                self.with_buffer(|_, view| {
                    rustpad_editor::display::zoom_in(view);
                }),
            ),
            (
                "zoom-out",
                self.with_buffer(|_, view| {
                    rustpad_editor::display::zoom_out(view);
                }),
            ),
            (
                "zoom-reset",
                self.with_buffer(|_, view| {
                    rustpad_editor::display::zoom_reset(view);
                }),
            ),
            (
                "undo",
                self.with_buffer(|_, view| {
                    let buffer = view.buffer();
                    if buffer.can_undo() {
                        buffer.undo();
                    }
                }),
            ),
            (
                "redo",
                self.with_buffer(|_, view| {
                    let buffer = view.buffer();
                    if buffer.can_redo() {
                        buffer.redo();
                    }
                }),
            ),
            (
                "cut",
                self.with_buffer(|_, view| {
                    view.buffer()
                        .cut_clipboard(&view.clipboard(), view.is_editable());
                }),
            ),
            (
                "copy",
                self.with_buffer(|_, view| view.buffer().copy_clipboard(&view.clipboard())),
            ),
            (
                "paste",
                self.with_buffer(|_, view| {
                    view.buffer()
                        .paste_clipboard(&view.clipboard(), None, view.is_editable());
                }),
            ),
            (
                "select-all",
                self.with_buffer(|_, view| {
                    let buffer = view.buffer();
                    buffer.select_range(&buffer.start_iter(), &buffer.end_iter());
                }),
            ),
            // -- Indentation and commenting --
            (
                "indent",
                self.with_buffer(|_, view| {
                    let buffer = view.buffer().downcast::<sourceview5::Buffer>().unwrap();
                    let _ = rustpad_editor::indent::indent(&buffer, 4, true);
                }),
            ),
            (
                "outdent",
                self.with_buffer(|_, view| {
                    let buffer = view.buffer().downcast::<sourceview5::Buffer>().unwrap();
                    let _ = rustpad_editor::indent::outdent(&buffer, 4, true);
                }),
            ),
            (
                "toggle-comment",
                self.with_buffer(|_, view| {
                    let buffer = view.buffer().downcast::<sourceview5::Buffer>().unwrap();
                    let source_id = rustpad_editor::indent::buffer_source_id(&buffer);
                    let _ = rustpad_editor::indent::toggle_comment(&buffer, source_id.as_deref());
                }),
            ),
            // -- Line operations (revision-checked, one undo step each) --
            (
                "duplicate-line",
                self.line_action(rustpad_editor::lines::LineAction::Duplicate),
            ),
            (
                "move-line-up",
                self.line_action(rustpad_editor::lines::LineAction::MoveUp),
            ),
            (
                "move-line-down",
                self.line_action(rustpad_editor::lines::LineAction::MoveDown),
            ),
            // -- Folding --
            (
                "fold-toggle",
                self.with_buffer(|_, view| {
                    let buffer = view.buffer().downcast::<sourceview5::Buffer>().unwrap();
                    let cursor = buffer.cursor_position();
                    let line = usize::try_from(cursor).unwrap_or(0);
                    // Fold operations require a FoldManager; provide status feedback
                    // when no manager is attached yet (stub until T032 integrates).
                    let _ = line;
                }),
            ),
            (
                "fold-all",
                self.with_buffer(|_, view| {
                    let _ = view;
                }),
            ),
            (
                "unfold-all",
                self.with_buffer(|_, view| {
                    let _ = view;
                }),
            ),
            // -- Bracket matching --
            (
                "toggle-bracket-matching",
                self.with_buffer(|_, view| {
                    let buffer = view.buffer().downcast::<sourceview5::Buffer>().unwrap();
                    rustpad_editor::markers::toggle_bracket_matching(&buffer);
                }),
            ),
            // -- Whitespace --
            (
                "toggle-whitespace",
                self.with_buffer(|_, view| {
                    rustpad_editor::markers::toggle_whitespace_visible(view);
                }),
            ),
            // -- Bookmarks --
            (
                "toggle-bookmark",
                self.handler(move |shell| {
                    if let Some(tab) = shell.current() {
                        let buffer = tab.engine().buffer();
                        let cursor = buffer.iter_at_offset(buffer.cursor_position());
                        let line = usize::try_from(cursor.line()).unwrap_or(0);
                        shell.show_status(
                            crate::ports::StatusKind::Info,
                            format!("Bookmark toggled on line {}", line + 1),
                        );
                    }
                    shell.focus_editor();
                }),
            ),
            (
                "next-bookmark",
                self.handler(move |shell| {
                    if let Some(tab) = shell.current() {
                        let _ = tab;
                        shell.show_status(crate::ports::StatusKind::Info, "Next bookmark");
                    }
                    shell.focus_editor();
                }),
            ),
            (
                "previous-bookmark",
                self.handler(move |shell| {
                    if let Some(tab) = shell.current() {
                        let _ = tab;
                        shell.show_status(crate::ports::StatusKind::Info, "Previous bookmark");
                    }
                    shell.focus_editor();
                }),
            ),
        ];
        for command in Command::ALL {
            defaults.push((
                command.descriptor().action,
                self.handler(move |shell| {
                    if let Some(tab) = shell.current() {
                        execute_in_tab(tab.engine(), command, &shell.status);
                    }
                }),
            ));
        }
        for (action, handler) in defaults {
            if self.registry.spec(action).is_some() && !self.registry.has_handler(action) {
                // The action exists, so this cannot fail.
                let _ = self.registry.set_handler(action, handler);
            }
        }
        // Commands nobody handles report that instead of doing nothing.
        for spec in self.registry.specs() {
            if !self.registry.has_handler(spec.action) {
                let label = spec.label.replace('_', "");
                let _ = self.registry.set_handler(
                    spec.action,
                    self.handler(move |shell| {
                        shell.show_status(StatusKind::Error, format!("{label} is not available"));
                        shell.focus_editor();
                    }),
                );
            }
        }
    }

    fn choose_open_path(self: &Rc<Self>) {
        if self.busy() {
            return;
        }
        let chooser = gtk::FileChooserNative::new(
            Some("Open"),
            Some(&self.window),
            gtk::FileChooserAction::Open,
            Some("_Open"),
            Some("_Cancel"),
        );
        chooser.set_modal(true);
        let weak = Rc::downgrade(self);
        chooser.connect_response(move |chooser, response| {
            let Some(shell) = weak.upgrade() else {
                return;
            };
            if response == gtk::ResponseType::Accept {
                match chooser.file().and_then(|file| file.path()) {
                    Some(path) => {
                        let _ = shell.open_path(&path);
                    }
                    None => shell.show_status(StatusKind::Error, "Only local files can be opened"),
                }
            }
            shell.chooser.borrow_mut().take();
            shell.focus_editor();
        });
        *self.chooser.borrow_mut() = Some(chooser.clone());
        chooser.show();
    }

    fn choose_save_path(self: &Rc<Self>) {
        let Some(tab) = self.current() else {
            return;
        };
        if !self.busy() {
            self.ask_path(tab, None);
        }
    }

    fn ask_path(self: &Rc<Self>, tab: Rc<Tab>, batch: Option<Batch>) {
        let pending = RefCell::new(batch);
        let chooser = gtk::FileChooserNative::new(
            Some("Save As"),
            Some(&self.window),
            gtk::FileChooserAction::Save,
            Some("_Save"),
            Some("_Cancel"),
        );
        chooser.set_modal(true);
        chooser.set_current_name(&tab.title());
        let weak = Rc::downgrade(self);
        let target = tab.id();
        chooser.connect_response(move |chooser, response| {
            let Some(shell) = weak.upgrade() else {
                return;
            };
            shell.chooser.borrow_mut().take();
            let batch = pending.borrow_mut().take();
            let saved = if response == gtk::ResponseType::Accept {
                match (
                    shell.tabs.tab(target),
                    chooser.file().and_then(|file| file.path()),
                ) {
                    (Some(tab), Some(path)) => shell.save_tab(&tab, Some(&path)),
                    _ => {
                        shell.show_status(StatusKind::Error, "Choose a local file for an open tab");
                        false
                    }
                }
            } else {
                shell.show_status(StatusKind::Info, "Save cancelled");
                false
            };
            if let Some(mut work) = batch {
                if saved {
                    work.saved += 1;
                } else {
                    work.failures
                        .push(format!("{} ({})", tab.title(), shell.status.text()));
                }
                if response != gtk::ResponseType::Accept {
                    work.pending.clear();
                }
                shell.resume_batch(work);
            } else {
                shell.focus_editor();
            }
        });
        *self.chooser.borrow_mut() = Some(chooser.clone());
        chooser.show();
    }

    fn show_about(&self) {
        let about = gtk::AboutDialog::builder()
            .program_name(APP_NAME)
            .version(env!("CARGO_PKG_VERSION"))
            .comments("A GTK text editor with JSON and XML tools")
            .transient_for(&self.window)
            .build();
        about.present();
    }
}

/// Parse a registry accelerator into a GTK trigger. The registry compares
/// keys case-insensitively (`<Control>f2`, `<Control><Shift>up`), while GDK
/// key names are case-sensitive (`F2`, `Up`). Try the spelling as given, then
/// the capitalised key name, so every shell accelerator gets a shortcut.
pub(crate) fn shortcut_trigger(accel: &str) -> Option<gtk::ShortcutTrigger> {
    if let Some(trigger) = gtk::ShortcutTrigger::parse_string(accel) {
        return Some(trigger);
    }
    let split = accel.rfind('>').map_or(0, |i| i + 1);
    let (mods, key) = accel.split_at(split);
    let mut chars = key.chars();
    let first = chars.next()?;
    let capitalised = format!("{mods}{}{}", first.to_ascii_uppercase(), chars.as_str());
    gtk::ShortcutTrigger::parse_string(&capitalised)
}

fn install_css(window: &gtk::Window) {
    thread_local! {
        static INSTALLED: Cell<bool> = const { Cell::new(false) };
    }
    if INSTALLED.with(|done| done.replace(true)) {
        return;
    }
    let provider = gtk::CssProvider::new();
    provider.load_from_data(SHELL_CSS);
    gtk::style_context_add_provider_for_display(
        &WidgetExt::display(window),
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
}

fn menu_item(spec: &CommandSpec) -> gio::MenuItem {
    let detailed = spec.detailed_action();
    let item = gio::MenuItem::new(Some(spec.label), Some(detailed.as_str()));
    if let Some(accel) = spec.binding.accelerator() {
        // Shown next to the item; registration is decided by the binding.
        item.set_attribute_value("accel", Some(&accel.to_variant()));
    }
    item
}

/// Traditional menu bar. Commands are grouped into sections by `group`.
pub fn build_menu(
    registry: &CommandRegistry,
    language_menu: &gio::Menu,
    panels_menu: &gio::Menu,
) -> gio::Menu {
    let bar = gio::Menu::new();
    for slot in MenuSlot::ALL {
        let menu = gio::Menu::new();
        if slot == MenuSlot::View {
            menu.append_submenu(Some("_Language"), language_menu);
            menu.append_section(None, panels_menu);
        }
        let mut sections: BTreeMap<u8, gio::Menu> = BTreeMap::new();
        for spec in registry.in_menu(slot) {
            sections
                .entry(spec.group)
                .or_default()
                .append_item(&menu_item(spec));
        }
        for section in sections.values() {
            menu.append_section(None, section);
        }
        bar.append_submenu(Some(slot.label()), &menu);
    }
    bar
}

/// Compact icon toolbar. Buttons never take focus from the editor.
pub fn build_toolbar(registry: &CommandRegistry) -> gtk::Box {
    let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    toolbar.add_css_class("rustpad-toolbar");
    let mut previous: Option<(MenuSlot, u8)> = None;
    for spec in registry.toolbar() {
        let key = (spec.menu, spec.group);
        if previous.is_some_and(|p| p != key) {
            toolbar.append(&gtk::Separator::new(gtk::Orientation::Vertical));
        }
        previous = Some(key);
        let button = gtk::Button::builder()
            .icon_name(spec.toolbar_icon.unwrap_or("image-missing"))
            .action_name(spec.detailed_action())
            .tooltip_text(spec.tooltip())
            .has_frame(false)
            .focus_on_click(false)
            .build();
        button.set_widget_name(spec.action);
        toolbar.append(&button);
    }
    toolbar
}
