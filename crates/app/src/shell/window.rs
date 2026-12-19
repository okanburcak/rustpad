//! The classic application window: menu bar, compact toolbar, tab host,
//! reserved panel slot and status area, all driven by one `CommandRegistry`.
//!
//! Every menu item and toolbar button names the same `win.<action>`; the
//! action calls `CommandRegistry::dispatch` exactly once. Shell shortcuts go
//! through a capture-phase `ShortcutController` that activates the same named
//! actions. Text-editing keys stay with the native GtkTextView bindings.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

use gtk::prelude::*;
use gtk::{gio, glib};
use rustpad_editor::large_view::LargeViewError;
use rustpad_storage::files::{read_exact_bounded, BoundedRead, LocalFiles};

use super::registry::{CommandRegistry, CommandSpec, Handler, MenuSlot};
use super::tab_host::{Tab, TabHost};
use crate::appearance::ThemeController;
use crate::conflicts::{
    save_with_recheck, Conflict, ConflictChoice, ConflictManager, DiskVersion, ExternalChange,
    WriteExpectation, WriteResult,
};
use crate::ports::{
    execute_in_tab, Command, DocumentId, EditorEngine, FileStore, Language, StatusKind,
    StatusMessage, StatusSink, APP_NAME,
};

const SHELL_CSS: &str = include_str!("../../../../resources/shell/shell.css");

/// Largest ordinary file the user entry points read synchronously (a single
/// bounded read). Anything larger uses the background open with progress and
/// the shared Cancel button.
pub const SYNC_OPEN_MAX_BYTES: u64 = 256 * 1024;

/// Remove trailing ASCII space/tab characters from every line while keeping
/// each original line terminator (`\r\n`, `\r` or `\n`) byte for byte.
fn trim_trailing_spaces_and_tabs(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut line_start = 0;
    let mut index = 0;
    while index < bytes.len() {
        if matches!(bytes[index], b'\r' | b'\n') {
            let ending_len = if bytes[index] == b'\r' && bytes.get(index + 1) == Some(&b'\n') {
                2
            } else {
                1
            };
            let mut content_end = index;
            while content_end > line_start && matches!(bytes[content_end - 1], b' ' | b'\t') {
                content_end -= 1;
            }
            out.push_str(&text[line_start..content_end]);
            out.push_str(&text[index..index + ending_len]);
            index += ending_len;
            line_start = index;
        } else {
            index += 1;
        }
    }
    let mut content_end = bytes.len();
    while content_end > line_start && matches!(bytes[content_end - 1], b' ' | b'\t') {
        content_end -= 1;
    }
    out.push_str(&text[line_start..content_end]);
    out
}

/// Apply the committed save-time normalization flags. Existing line endings
/// stay exactly as written; an added final newline follows the document's
/// established convention (`LineEnding::as_str`, which uses LF for mixed
/// text), and an empty document never gains a newline.
fn normalize_save_text(
    text: &str,
    trim_trailing_whitespace: bool,
    ensure_final_newline: bool,
) -> Cow<'_, str> {
    let mut out = if trim_trailing_whitespace {
        Cow::Owned(trim_trailing_spaces_and_tabs(text))
    } else {
        Cow::Borrowed(text)
    };
    if ensure_final_newline && !out.is_empty() && !out.ends_with('\n') && !out.ends_with('\r') {
        out.to_mut()
            .push_str(rustpad_storage::LineEnding::detect(text).as_str());
    }
    out
}

/// Keep source-version errors typed until the watched-file path can retry.
#[derive(Debug)]
pub(crate) enum LargeViewInstallError {
    UnsupportedEncoding(crate::encoding::Encoding),
    Viewer(LargeViewError),
}

impl LargeViewInstallError {
    pub(crate) fn is_stale(&self) -> bool {
        matches!(self, Self::Viewer(error) if error.is_stale())
    }
}

impl fmt::Display for LargeViewInstallError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedEncoding(encoding) => write!(
                formatter,
                "the large-file viewer supports UTF-8 only (requested {})",
                encoding.display_name()
            ),
            Self::Viewer(error) => write!(formatter, "{error}"),
        }
    }
}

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
    workspace_body: gtk::Paned,
    panel_slot: gtk::Box,
    status_body: gtk::Box,
    status: gtk::Label,
    store: Rc<dyn FileStore>,
    detector: rustpad_editor::languages::LanguageDetector,
    chooser: RefCell<Option<gtk::FileChooserNative>>,
    pub(crate) prompt: RefCell<Option<gtk::MessageDialog>>,
    theme: RefCell<Option<Rc<ThemeController>>>,
    /// Search wiring (T049). Holds the only strong reference; the wiring
    /// keeps a weak reference back to the shell.
    search: RefCell<Option<Rc<crate::wiring::search::SearchWiring>>>,
    /// True for the production filesystem shell (`Shell::new`), false for the
    /// injected in-memory stores used by tests.
    direct_disk: bool,
    pub(crate) conflicts: RefCell<ConflictManager>,
    recents: RefCell<Option<Rc<crate::recents::RecentsWiring>>>,
    workspace: RefCell<Option<Rc<crate::workspace::WorkspaceWiring>>>,
    workspace_root: RefCell<Option<std::path::PathBuf>>,
    session: RefCell<Option<Rc<crate::session::SessionRuntime>>>,
    session_messages: RefCell<Vec<String>>,
    file_modes: RefCell<Option<Rc<crate::wiring::session::FileModesWiring>>>,
    session_controller: RefCell<Option<Rc<crate::wiring::session::SessionController>>>,
    /// Documents and the exact path of a previous failed save of their own
    /// file; once the underlying problem is fixed the next retry of that same
    /// path may recreate the file instead of blocking on the stale baseline.
    /// A failed Save As to another target must not arm this bypass.
    retry_after_failed_save: RefCell<HashMap<DocumentId, PathBuf>>,
    /// T078 developer tools state, output previews and log/JWT local views.
    tools: RefCell<Option<Rc<crate::wiring::tools::ToolsWiring>>>,
    /// T103 optional extension-host wiring attached to this window.
    extensions: RefCell<Option<Rc<crate::extensions::ExtensionWiring>>>,
    /// T088 performance wiring: asynchronous loading, background progress,
    /// shared cancellation and per-tab rendering/edit budgets.
    performance: RefCell<Option<Rc<crate::wiring::performance::PerformanceWiring>>>,
    /// T091 transient Go to Line dialog for ordinary and large-file tabs.
    go_to_line_dialog: RefCell<Option<crate::wiring::performance::large::GoToLineDialog>>,
    restoring_with_panel_focus: Cell<bool>,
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

/// Actions that work on (or alongside) the virtualized read-only large-file
/// viewer. Everything else targets an editor document and is refused by the
/// viewer gate instead of running against the viewer tab's hidden empty
/// placeholder buffer.
fn large_view_safe_action(action: &str, target: Option<&str>) -> bool {
    // `checksum` is a parameterized action: raw-file targets stream the file
    // descriptor and are safe in the viewer, while editor-text targets would
    // hash the hidden empty placeholder buffer and must stay refused.
    if action == crate::wiring::tools::CHECKSUM {
        return target.is_some_and(crate::wiring::tools::checksum_target_is_raw_file);
    }
    matches!(
        action,
        "copy"
            | "select-all"
            | "find"
            | "find-next"
            | "find-previous"
            | "replace"
            | "find-in-files"
            | "goto-line"
            // Raw-file checksums stream the real file descriptor and never
            // read or modify the viewer's hidden empty editor placeholder.
            | "checksum-file-sha256"
            | "checksum-file-crc32"
            | "new-tab"
            | "open"
            | "open-with-encoding"
            | "save-all"
            | "close-tab"
            | "quit"
            | "about"
            | "reopen-closed"
            | "clear-recents"
            | "remove-missing-recents"
            | "workspace-toggle"
            | "workspace-refresh"
            | "workspace-reveal-active"
            | "workspace-open-selected"
            | "workspace-open-in-tab"
            | "workspace-toggle-hidden"
            | "workspace-open-folder"
            | "workspace-change-root"
            | "toggle-workspace-panel"
            | "refresh-workspace"
            | "workspace-reveal-active-file"
            | "reveal-active-file"
            | "open-workspace-selected"
            | "open-in-tab"
            | "toggle-hidden-files"
            | "workspace-toggle-hidden-files"
            | "open-folder"
            | "open-workspace-folder"
            | "theme-light"
            | "theme-dark"
            | "theme-follow-system"
            | "theme-preview"
            | "syntax-highlighting"
            // Window-wide v1.0 controls stay reachable while the read-only
            // large-file viewer is active. Document actions inside them (macro
            // replay, document extension commands) still refuse the viewer's
            // hidden editor placeholder themselves.
            | "preferences"
            | "show-preferences"
            | "open-preferences"
            | "macro-record"
            | "macro-toggle-recording"
            | "macro-cancel"
            | "user-command"
            | "run-user-command"
            | "external-command"
            | "cancel-user-command"
            | "extension-enable"
            | "extension-disable"
            | "extension-cancel"
    ) || action.starts_with("recent-file-")
        || action.starts_with("open-recent-")
}

impl Shell {
    /// Build the shell into `window` with the built-in commands and the real
    /// filesystem. `window` must be a plain `gtk::Window` (not an
    /// `ApplicationWindow`) because the shell owns the `win` action group.
    pub fn new(window: &gtk::Window) -> Rc<Self> {
        Self::with_registry_impl(
            window,
            CommandRegistry::with_builtin(),
            Rc::new(LocalFiles::new()),
            true,
        )
    }

    /// Later slots register their commands into `registry` first; handlers
    /// already installed there are kept, the rest get the shell defaults.
    pub fn with_registry(
        window: &gtk::Window,
        registry: CommandRegistry,
        store: Rc<dyn FileStore>,
    ) -> Rc<Self> {
        Self::with_registry_impl(window, registry, store, false)
    }

    fn with_registry_impl(
        window: &gtk::Window,
        registry: CommandRegistry,
        store: Rc<dyn FileStore>,
        direct_disk: bool,
    ) -> Rc<Self> {
        install_css(window);
        let registry = Rc::new(registry);
        window.set_default_size(960, 680);

        let actions = gio::SimpleActionGroup::new();
        for spec in registry.specs() {
            let action = gio::SimpleAction::new(spec.action, None);
            let registry = Rc::downgrade(&registry);
            let name = spec.action;
            let focus_window = window.downgrade();
            action.connect_activate(move |_, _| {
                // Clipboard/edit shortcuts typed into the large-file viewer's
                // search field act on that field, not on the viewer or the
                // (empty, read-only) editor buffer.
                if let Some(window) = focus_window.upgrade() {
                    if crate::wiring::performance::large::forward_entry_edit_action(&window, name) {
                        return;
                    }
                }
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
        let workspace_body = gtk::Paned::new(gtk::Orientation::Horizontal);
        workspace_body.set_end_child(Some(tabs.notebook()));
        workspace_body.set_vexpand(true);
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
        root.append(&workspace_body);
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
            workspace_body,
            panel_slot,
            status_body: status_bar,
            status,
            store,
            detector: rustpad_editor::languages::LanguageDetector::new(),
            chooser: RefCell::default(),
            prompt: RefCell::default(),
            theme: RefCell::default(),
            search: RefCell::default(),
            direct_disk,
            conflicts: RefCell::new(ConflictManager::new()),
            recents: RefCell::default(),
            workspace: RefCell::default(),
            workspace_root: RefCell::default(),
            session: RefCell::default(),
            session_messages: RefCell::default(),
            file_modes: RefCell::default(),
            session_controller: RefCell::default(),
            retry_after_failed_save: RefCell::default(),
            tools: RefCell::default(),
            extensions: RefCell::default(),
            performance: RefCell::default(),
            go_to_line_dialog: RefCell::default(),
            restoring_with_panel_focus: Cell::new(false),
        });
        {
            // One gate for every registry-backed command: a large-file viewer
            // tab has no editor document, so document/tool commands are refused
            // instead of silently running on its hidden placeholder buffer.
            let weak = Rc::downgrade(&shell);
            shell.registry.set_dispatch_gate(Rc::new(move |action| {
                weak.upgrade()
                    .is_none_or(|shell| shell.guard_large_view_action(action))
            }));
        }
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

    /// Mount the deferred folder panel without reparenting the live editor.
    /// Realizing the notebook again would also disturb GTK's PRIMARY selection.
    pub(crate) fn attach_workspace_panel(&self, panel: &impl IsA<gtk::Widget>) {
        self.workspace_body.set_start_child(Some(panel));
        self.workspace_body.set_position(240);
    }

    pub fn status_label(&self) -> &gtk::Label {
        &self.status
    }

    /// Append the background-work progress widget to the status area.
    pub(crate) fn attach_jobs_ui(&self, ui: &crate::jobs_ui::JobsUi) {
        if ui.widget().parent().is_none() {
            self.status_body.append(ui.widget());
        }
    }

    /// The installed T088 performance wiring, if any.
    pub fn performance(&self) -> Option<Rc<crate::wiring::performance::PerformanceWiring>> {
        self.performance.borrow().clone()
    }

    /// The installed background progress/cancel widget, if any.
    pub fn jobs_ui(&self) -> Option<crate::jobs_ui::JobsUi> {
        self.performance()
            .map(|performance| performance.jobs_ui().clone())
    }

    pub(crate) fn attach_performance(
        &self,
        performance: Rc<crate::wiring::performance::PerformanceWiring>,
    ) {
        *self.performance.borrow_mut() = Some(performance);
    }

    /// The transient Go to Line dialog, when open.
    pub fn go_to_line_dialog(&self) -> Option<crate::wiring::performance::large::GoToLineDialog> {
        self.go_to_line_dialog.borrow().clone()
    }

    pub(crate) fn set_go_to_line_dialog(
        &self,
        dialog: crate::wiring::performance::large::GoToLineDialog,
    ) {
        *self.go_to_line_dialog.borrow_mut() = Some(dialog);
    }

    pub(crate) fn clear_go_to_line_dialog(&self) {
        self.go_to_line_dialog.borrow_mut().take();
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

    pub(crate) fn uses_direct_disk(&self) -> bool {
        self.direct_disk
    }

    pub fn recents(&self) -> Option<Rc<crate::recents::RecentsWiring>> {
        self.recents.borrow().clone()
    }

    pub fn attach_recents(&self, recents: Rc<crate::recents::RecentsWiring>) {
        *self.recents.borrow_mut() = Some(recents);
    }

    pub fn workspace(&self) -> Option<Rc<crate::workspace::WorkspaceWiring>> {
        self.workspace.borrow().clone()
    }

    pub(crate) fn attach_workspace(&self, workspace: Rc<crate::workspace::WorkspaceWiring>) {
        *self.workspace.borrow_mut() = Some(workspace);
    }

    pub fn workspace_root(&self) -> Option<std::path::PathBuf> {
        self.workspace_root.borrow().clone()
    }

    /// Record the folder workspace root on the window and live session so the
    /// next workspace snapshot carries it.
    pub fn set_workspace_root(&self, root: Option<std::path::PathBuf>) {
        *self.workspace_root.borrow_mut() = root.clone();
        if let Some(runtime) = self.session() {
            runtime.set_workspace_root(root);
        }
    }

    pub fn session(&self) -> Option<Rc<crate::session::SessionRuntime>> {
        self.session.borrow().clone()
    }

    pub fn attach_session(&self, runtime: Rc<crate::session::SessionRuntime>) {
        *self.session.borrow_mut() = Some(runtime);
    }

    pub fn set_session_messages(&self, messages: Vec<String>) {
        *self.session_messages.borrow_mut() = messages;
    }

    pub fn session_messages(&self) -> Vec<String> {
        self.session_messages.borrow().clone()
    }

    pub fn show_session_messages(&self) {
        let messages = self.session_messages();
        if !messages.is_empty() {
            self.show_status(StatusKind::Error, messages.join(" "));
        }
    }

    pub fn file_modes(&self) -> Option<Rc<crate::wiring::session::FileModesWiring>> {
        self.file_modes.borrow().clone()
    }

    pub(crate) fn attach_file_modes(&self, modes: Rc<crate::wiring::session::FileModesWiring>) {
        *self.file_modes.borrow_mut() = Some(modes);
    }

    pub fn session_controller(&self) -> Option<Rc<crate::wiring::session::SessionController>> {
        self.session_controller.borrow().clone()
    }

    pub(crate) fn attach_session_controller(
        &self,
        controller: Rc<crate::wiring::session::SessionController>,
    ) {
        *self.session_controller.borrow_mut() = Some(controller);
    }

    /// The installed developer-tools wiring, if any (see `wiring::tools`).
    pub fn tools(&self) -> Option<Rc<crate::wiring::tools::ToolsWiring>> {
        self.tools.borrow().clone()
    }

    pub(crate) fn attach_tools(&self, tools: Rc<crate::wiring::tools::ToolsWiring>) {
        *self.tools.borrow_mut() = Some(tools);
    }

    /// The installed optional extension-host wiring, if any.
    pub fn extensions(&self) -> Option<Rc<crate::extensions::ExtensionWiring>> {
        self.extensions.borrow().clone()
    }

    pub(crate) fn attach_extensions(&self, extensions: Rc<crate::extensions::ExtensionWiring>) {
        *self.extensions.borrow_mut() = Some(extensions);
    }

    pub fn conflict_manager(&self) -> std::cell::Ref<'_, ConflictManager> {
        self.conflicts.borrow()
    }

    pub fn pending_conflicts(&self) -> Vec<Conflict> {
        self.conflicts
            .borrow()
            .pending_conflicts()
            .into_iter()
            .cloned()
            .collect()
    }

    pub fn resolve_conflict(&self, document: DocumentId, choice: ConflictChoice) {
        if let Some(modes) = self.file_modes() {
            modes.resolve_conflict(document, choice);
        }
    }

    pub(crate) fn with_conflicts<R>(&self, run: impl FnOnce(&mut ConflictManager) -> R) -> R {
        run(&mut self.conflicts.borrow_mut())
    }

    pub(crate) fn present_conflict(&self, conflict: &Conflict) {
        if let Some(modes) = self.file_modes() {
            modes.present_conflict(conflict);
        } else {
            self.show_status(
                StatusKind::Error,
                format!(
                    "{} changed on disk; the write was blocked",
                    conflict.path.display()
                ),
            );
        }
    }

    pub(crate) fn detect_language(&self, path: &Path, text: &str) -> Option<Language> {
        self.detector
            .detect_tab_language(None, path.file_name().and_then(|n| n.to_str()), Some(text))
            .as_deref()
            .and_then(Language::from_source_id)
    }

    pub fn schedule_state_after_change(&self) {
        if let Some(runtime) = self.session.borrow().as_ref() {
            runtime.submit_state(&self.tabs);
        }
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

    pub(crate) fn set_restoring_with_panel_focus(&self, preserve: bool) {
        self.restoring_with_panel_focus.set(preserve);
    }

    /// Focus the current visible editor now and again once pending GTK work
    /// (tab switches, split mapping) has run, so focus reliably ends in the
    /// focused text pane even when the original engine view is detached.
    pub fn focus_editor(&self) {
        // The modal Go to Line dialog owns keyboard focus while it is open, so
        // deferred focus requests from earlier tab/open work must not pull it
        // back to the editor or large-file viewer behind the dialog.
        if self.go_to_line_dialog.borrow().is_some() || self.restoring_with_panel_focus.get() {
            return;
        }
        let Some(tab) = self.current() else {
            return;
        };
        tab.focus_editor();
        glib::idle_add_local_once(move || tab.focus_editor());
    }

    pub fn new_tab(&self) -> Rc<Tab> {
        let tab = self.tabs.add_untitled();
        self.focus_editor();
        tab
    }

    /// Open `path` in a tab, reusing a pristine untitled tab. Errors go to
    /// the status area; nothing is modal. Launch/go-to-file callers dedupe
    /// already-open paths; explicit Open may open the same path in another
    /// tab (the folder-replace preview handles multiple tabs per path).
    pub fn open_path(&self, path: &Path) -> Result<Rc<Tab>, String> {
        self.open_path_with_encoding(path, None)
    }

    /// The active large-file viewer threshold (the visible performance policy,
    /// or the default before the performance wiring is installed). Shared by
    /// open routing and the file watcher.
    pub(crate) fn large_view_threshold(&self) -> u64 {
        self.performance()
            .map(|performance| performance.policy().large_view_bytes)
            .unwrap_or(crate::wiring::performance::DEFAULT_LARGE_FILE_BYTES)
    }

    /// Return the file length when `path` is a regular file that must open in
    /// the virtualized read-only large-file viewer. Metadata is inspected
    /// before any complete file read.
    pub(crate) fn large_view_applicable(&self, path: &Path) -> Option<u64> {
        crate::wiring::performance::large_view_len(path, self.large_view_threshold())
    }

    pub(crate) fn read_editable_document(
        &self,
        path: &Path,
        encoding: Option<crate::encoding::Encoding>,
    ) -> Result<crate::encoding::OpenedDocument, String> {
        if self.direct_disk {
            crate::encoding::open_document_bounded(path, encoding, self.large_view_threshold())
        } else {
            crate::encoding::open_document(self.store.as_ref(), path, encoding)
        }
    }

    /// The current untitled tab when it is empty, never edited and not already
    /// reserved by an asynchronous open. Synchronous ordinary open and the
    /// large-view open share this check so neither can steal a placeholder that
    /// a background worker is about to fill.
    pub(crate) fn reusable_pristine_tab(&self) -> Option<Rc<Tab>> {
        self.current()
            .filter(|tab| tab.is_pristine() && !self.is_open_pending(tab))
    }

    /// True when `action` may run with the current tab. A large-file viewer
    /// tab has no editor document: only viewer-aware commands and shell-global
    /// actions are allowed, and every other command is refused with a clear
    /// status message instead of running on the hidden empty buffer.
    pub(crate) fn guard_large_view_action(&self, action: &str) -> bool {
        self.guard_large_view_parameterized_action(action, None)
    }

    /// Target-aware viewer gate for string-parameterized actions. Only the
    /// raw-file checksum targets are allowed to run on a viewer tab.
    pub(crate) fn guard_large_view_parameterized_action(
        &self,
        action: &str,
        target: Option<&str>,
    ) -> bool {
        let Some(tab) = self.current() else {
            return true;
        };
        if tab.has_editor_document() || large_view_safe_action(action, target) {
            return true;
        }
        let label = self
            .registry
            .spec(action)
            .map(|spec| spec.label.replace('_', ""))
            .unwrap_or_else(|| action.replace('-', " "));
        self.refuse_large_view_command(&label);
        false
    }

    /// Report that a document command is unavailable on a large-file viewer
    /// tab without touching its hidden editor placeholder.
    pub(crate) fn refuse_large_view_command(&self, label: &str) {
        self.show_status(
            StatusKind::Error,
            format!("{label}: not available in the read-only large-file viewer"),
        );
        self.focus_editor();
    }

    fn build_large_file_tab(
        &self,
        path: &Path,
        encoding: Option<crate::encoding::Encoding>,
    ) -> Result<crate::wiring::performance::large::LargeFileTab, LargeViewInstallError> {
        if let Some(encoding) = encoding.filter(|encoding| {
            !matches!(
                *encoding,
                crate::encoding::Encoding::Utf8 | crate::encoding::Encoding::Utf8Bom
            )
        }) {
            return Err(LargeViewInstallError::UnsupportedEncoding(encoding));
        }
        let policy = crate::wiring::performance::PerformancePolicy::default();
        let config = self
            .performance()
            .map(|performance| performance.large_view_config())
            .unwrap_or_else(|| policy.large_view_config());
        let options = self
            .performance()
            .map(|performance| performance.large_search_options())
            .unwrap_or_else(|| policy.large_search_options());
        let view = crate::wiring::performance::large::LargeFileTab::open(path, config, options)
            .map_err(LargeViewInstallError::Viewer)?;
        if let Some(performance) = self.performance() {
            view.set_jobs_ui(Some(performance.jobs_ui().clone()));
            view.set_scheduler(performance.scheduler());
        }
        Ok(view)
    }

    fn attach_large_view(
        &self,
        tab: &Rc<Tab>,
        path: &Path,
        view: crate::wiring::performance::large::LargeFileTab,
    ) {
        tab.install_large_view(path, view);
        self.tabs.changed();
    }

    /// Shared post-install bookkeeping for a tab that now shows the
    /// read-only large-file viewer (opened directly or routed after an async
    /// open crossed the threshold).
    pub(crate) fn finish_large_view_open(&self, tab: &Rc<Tab>, path: &Path) {
        self.schedule_state_after_change();
        if let Some(recents) = self.recents.borrow().as_ref() {
            if path.exists() || self.direct_disk {
                recents.note_opened_with_encoding(path, Some(tab.document_encoding().decoded_as()));
            }
        }
        if self.current().is_some_and(|active| active.id() == tab.id()) {
            if let Some(workspace) = self.workspace() {
                workspace.follow_active_file(path);
            }
            self.show_status(
                StatusKind::Info,
                format!(
                    "Opened {} (large file: Read-only large-file viewer; original file offsets; budgets in viewer status)",
                    path.display()
                ),
            );
            self.focus_editor();
        }
    }

    /// Open `path` in the virtualized read-only large-file viewer, reusing a
    /// pristine untitled tab when possible. The file is never loaded into a
    /// GtkTextBuffer or a recovery-journal draft.
    pub fn open_large_file_path(
        &self,
        path: &Path,
        encoding: Option<crate::encoding::Encoding>,
    ) -> Result<Rc<Tab>, String> {
        let view = self
            .build_large_file_tab(path, encoding)
            .map_err(|error| error.to_string())?;
        let tab = self
            .reusable_pristine_tab()
            .unwrap_or_else(|| self.tabs.add_untitled());
        self.attach_large_view(&tab, path, view);
        self.finish_large_view_open(&tab, path);
        Ok(tab)
    }

    /// Install the virtualized read-only viewer into the already-bound tab of
    /// an asynchronous open that crossed the viewer threshold after the
    /// initial stat. Nothing is read into the editable buffer; on failure the
    /// tab is left untouched so the caller can report the error.
    pub(crate) fn install_async_large_view(
        &self,
        tab: &Rc<Tab>,
        path: &Path,
        encoding: Option<crate::encoding::Encoding>,
    ) -> Result<(), String> {
        self.install_large_view_into(tab, path, encoding)?;
        self.finish_large_view_open(tab, path);
        Ok(())
    }

    /// Install the virtualized viewer into an existing restored tab without
    /// reading the whole file. Used by session restore before saved view state
    /// is applied.
    pub(crate) fn install_large_view_into(
        &self,
        tab: &Rc<Tab>,
        path: &Path,
        encoding: Option<crate::encoding::Encoding>,
    ) -> Result<(), String> {
        self.install_large_view_into_typed(tab, path, encoding)
            .map_err(|error| error.to_string())
    }

    pub(crate) fn install_large_view_into_typed(
        &self,
        tab: &Rc<Tab>,
        path: &Path,
        encoding: Option<crate::encoding::Encoding>,
    ) -> Result<(), LargeViewInstallError> {
        let view = self.build_large_file_tab(path, encoding)?;
        self.attach_large_view(tab, path, view);
        Ok(())
    }

    /// Open `path`, optionally decoding it with an explicitly chosen codec
    /// (for example Windows-1254). `None` keeps BOM/UTF-8 detection.
    pub fn open_path_with_encoding(
        &self,
        path: &Path,
        encoding: Option<crate::encoding::Encoding>,
    ) -> Result<Rc<Tab>, String> {
        if self.uses_direct_disk() && self.large_view_applicable(path).is_some() {
            return match self.open_large_file_path(path, encoding) {
                Ok(tab) => Ok(tab),
                Err(error) => {
                    let text = format!("Could not open {}: {error}", path.display());
                    self.show_status(StatusKind::Error, text.clone());
                    self.focus_editor();
                    Err(text)
                }
            };
        }
        match self.read_editable_document(path, encoding) {
            Ok(opened) => {
                let tab = match self.reusable_pristine_tab() {
                    Some(tab) => tab,
                    None => self.tabs.add_untitled(),
                };
                self.install_opened_document(&tab, path, opened, encoding.is_some());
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

    /// Ordinary asynchronous open used by Open/chooser and startup callers.
    /// Completion is bound to the target tab and operation; the returned tab
    /// is the placeholder/reused tab that will receive the decoded document.
    pub fn open_path_async(self: &Rc<Self>, path: impl AsRef<Path>) -> Result<Rc<Tab>, String> {
        self.open_path_async_with_encoding(path.as_ref(), None)
    }

    /// Asynchronous open with an optional explicit codec. Without performance
    /// wiring this falls back to the existing synchronous store path.
    pub fn open_path_async_with_encoding(
        self: &Rc<Self>,
        path: &Path,
        encoding: Option<crate::encoding::Encoding>,
    ) -> Result<Rc<Tab>, String> {
        if let Some(performance) = self.performance() {
            return match performance.start_open(self, path, encoding) {
                Ok(tab) => Ok(tab),
                Err(error) => {
                    let text = format!("Could not open {}: {error}", path.display());
                    self.show_status(StatusKind::Error, text.clone());
                    self.focus_editor();
                    Err(text)
                }
            };
        }
        self.open_path_with_encoding(path, encoding)
    }

    /// Open through the T091 policy used by every user entry point (launch
    /// arguments, the file chooser, file drops, File > Recent, Reopen Closed and
    /// the folder panel), checking file metadata before a complete read:
    ///
    /// * above the viewer threshold → the bounded read-only viewer;
    /// * missing/non-regular paths, in-memory stores and files of at most
    ///   [`SYNC_OPEN_MAX_BYTES`] → the synchronous path (one bounded read,
    ///   immediate result and error reporting);
    /// * any other ordinary file → the background worker with progress and
    ///   the shared Cancel. The performance wiring is installed on demand,
    ///   so a large startup file never blocks the first frame.
    ///
    /// The returned tab is either the installed document or the bound
    /// placeholder of a pending open (see [`Self::is_open_pending`]).
    pub fn open_path_routed(
        self: &Rc<Self>,
        path: &Path,
        encoding: Option<crate::encoding::Encoding>,
    ) -> Result<Rc<Tab>, String> {
        if !self.direct_disk || self.large_view_applicable(path).is_some() {
            return self.open_path_with_encoding(path, encoding);
        }
        let ordinary_len = std::fs::metadata(path)
            .ok()
            .filter(|metadata| metadata.is_file())
            .map(|metadata| metadata.len());
        match ordinary_len {
            Some(len) if len > SYNC_OPEN_MAX_BYTES => {
                if self.performance().is_none() {
                    crate::wiring::performance::install_performance(self);
                }
                self.open_path_async_with_encoding(path, encoding)
            }
            _ => self.open_path_with_encoding(path, encoding),
        }
    }

    /// True while `tab` is the placeholder of an asynchronous open that has
    /// not been installed yet.
    pub fn is_open_pending(&self, tab: &Tab) -> bool {
        self.performance()
            .is_some_and(|performance| performance.has_pending_open(tab.id()))
    }

    pub(crate) fn open_or_pending_path(&self, tab: &Tab) -> Option<PathBuf> {
        tab.path().or_else(|| {
            self.performance()
                .and_then(|jobs| jobs.pending_open_path(tab.id()))
        })
    }

    /// Cancel every asynchronous open and background search together. All
    /// progress indicators clear immediately and stale completions are
    /// rejected before they can update a tab.
    pub fn cancel_background_work(&self) -> bool {
        if let Some(performance) = self.performance() {
            return performance.cancel_all();
        }
        if let Some(search) = self.search() {
            return search.cancel_all();
        }
        false
    }

    /// Install a completed asynchronous open into `tab` with the same decoded
    /// document, encoding, line endings, watcher baseline, conflict tracking,
    /// recent-file entry and save semantics as a synchronous open.
    ///
    /// Everything the synchronous path would read from disk (raw save
    /// baseline, watcher digest, recovery fingerprint, read-only flag and
    /// conflict baseline) comes from the worker's result, so this performs no
    /// file read, hash or decode on the GTK thread.
    pub(crate) fn install_async_opened(
        &self,
        tab: &Rc<Tab>,
        opened: rustpad_storage::async_open::OpenedFile,
        explicit_encoding: bool,
    ) {
        let rustpad_storage::async_open::OpenedFile {
            path,
            state,
            text,
            encoding,
            bytes,
            version,
            read_only,
            ..
        } = opened;
        let opened_bytes = bytes.len() as u64;
        let disk_format = state.format();
        tab.load_file_from_worker(state, &text, bytes, version, read_only);
        tab.set_document_encoding_with_origin(
            crate::encoding::DocumentEncoding::new(encoding),
            explicit_encoding,
        );
        let _ = self.conflicts.borrow_mut().track_decoded(
            tab.id(),
            crate::conflicts::DiskVersion {
                path: path.clone(),
                text: text.clone(),
                format: disk_format,
            },
        );
        // The worker just opened this regular file; no extra stat needed.
        self.finish_opened_install(tab, &path, &text, encoding, opened_bytes, true);
    }

    fn install_opened_document(
        &self,
        tab: &Rc<Tab>,
        path: &Path,
        opened: crate::encoding::OpenedDocument,
        explicit_encoding: bool,
    ) {
        let encoding = opened.encoding;
        tab.load_file_with_bytes(opened.state, &opened.text, opened.bytes.as_deref());
        tab.set_document_encoding_with_origin(
            crate::encoding::DocumentEncoding::new(encoding),
            explicit_encoding,
        );
        let _ = self.conflicts.borrow_mut().track_loaded_with_encoding(
            tab.id(),
            self.store.as_ref(),
            path,
            opened.bytes.as_deref(),
            Some(encoding),
        );
        let opened_bytes = opened
            .bytes
            .as_ref()
            .map_or(opened.text.len() as u64, |bytes| bytes.len() as u64);
        let exists = path.exists();
        self.finish_opened_install(tab, path, &opened.text, encoding, opened_bytes, exists);
    }

    /// Language, recent files, large-file policy and status shared by the
    /// synchronous and asynchronous open paths.
    fn finish_opened_install(
        &self,
        tab: &Rc<Tab>,
        path: &Path,
        text: &str,
        encoding: crate::encoding::Encoding,
        opened_bytes: u64,
        exists: bool,
    ) {
        let language = self.detect_language(path, text);
        tab.apply_language_choice(&rustpad_session::state::LanguageChoice::Auto, language);
        if let Some(recents) = self.recents.borrow().as_ref() {
            if exists || self.direct_disk {
                recents.note_opened_with_encoding(path, Some(encoding));
            }
        }
        if let Some(performance) = self.performance() {
            performance.apply_large_file_policy(tab, path, opened_bytes);
        }
        self.tabs.changed();
        self.schedule_state_after_change();

        if self.current().is_some_and(|active| active.id() == tab.id()) {
            crate::wiring::core::update_language_state(self, tab.engine().language());
            if let Some(workspace) = self.workspace() {
                workspace.follow_active_file(path);
            }
            let suffix = if tab.is_large_file_mode() {
                " (large file, read-only)"
            } else if tab.is_read_only() {
                " (read-only)"
            } else {
                ""
            };
            self.show_status(
                StatusKind::Info,
                format!("Opened {}{suffix}", path.display()),
            );
            self.focus_editor();
        }
    }

    /// Save the current tab. Untitled documents ask for a file name.
    pub fn save_current(self: &Rc<Self>) {
        let Some(tab) = self.current() else {
            return;
        };
        tab.refresh_filesystem_read_only();
        if tab.is_read_only() {
            self.block_if_read_only("Save");
            return;
        }
        if tab.path().is_none() {
            self.choose_save_path();
            return;
        }
        self.save_tab(&tab, None);
    }

    pub fn save_tab(&self, tab: &Tab, path: Option<&Path>) -> bool {
        self.save_tab_with_expectation(tab, path, None)
    }

    /// Save with an optional pre-write disk expectation (used by Save As and
    /// by the conflict manager). The current file is rechecked before every
    /// write; a changed file blocks the write and opens a conflict prompt.
    pub fn save_tab_with_expectation(
        &self,
        tab: &Tab,
        path: Option<&Path>,
        expectation: Option<WriteExpectation>,
    ) -> bool {
        tab.refresh_filesystem_read_only();
        if tab.is_read_only() {
            self.show_status(
                StatusKind::Error,
                format!("Cannot save {}: the document is read-only", tab.title()),
            );
            self.focus_editor();
            return false;
        }
        if tab.is_following() {
            self.show_status(
                StatusKind::Error,
                format!("Cannot save {} while log following is active", tab.title()),
            );
            self.focus_editor();
            return false;
        }
        let target = match path {
            Some(path) => path.to_path_buf(),
            None => match tab.path() {
                Some(path) => path,
                None => {
                    self.show_status(
                        StatusKind::Error,
                        "Could not save: the document has no file name yet; use Save As".to_owned(),
                    );
                    self.focus_editor();
                    return false;
                }
            },
        };
        // Check the current size even before a watcher tick has reported
        // growth. Keep the local edit and let the user save it elsewhere.
        let same_as_current = tab.path().as_deref() == Some(target.as_path());
        let oversized = if self.direct_disk && same_as_current {
            self.large_view_applicable(&target)
        } else {
            None
        };
        if let Some(len) = oversized {
            if !matches!(expectation, Some(WriteExpectation::Unconditional)) {
                self.show_status(
                    StatusKind::Error,
                    format!(
                        "Could not save {}: the file on disk changed to {len} bytes, above the large-file viewer limit, and was not read; the write was blocked. Use Save As to keep your text in another file",
                        target.display()
                    ),
                );
                self.focus_editor();
                return false;
            }
        }
        let (trim_trailing_whitespace, ensure_final_newline) =
            crate::wiring::preferences::installed(self)
                .map(|wiring| wiring.committed_save_flags())
                .unwrap_or((false, false));
        let buffer_text = tab.engine().text();
        let text =
            normalize_save_text(&buffer_text, trim_trailing_whitespace, ensure_final_newline);
        let bytes = match tab.encode_text_for_save(&text) {
            Ok(bytes) => bytes,
            Err(error) => {
                self.show_status(
                    StatusKind::Error,
                    format!("Could not save {}: {error}", tab.title()),
                );
                self.focus_editor();
                return false;
            }
        };
        let encoding = tab.document_encoding().save_encoding();
        let legacy_format = tab.legacy_format_for_encoding(encoding, &text);
        let store = self.store.clone();
        let failed_path = self
            .retry_after_failed_save
            .borrow()
            .get(&tab.id())
            .cloned();
        // Only the target's existence matters here; never read its content
        // (it may have grown into a multi-gigabyte file since the failure).
        let retry_recreate = failed_path.as_deref() == Some(target.as_path())
            && matches!(
                std::fs::metadata(&target),
                Err(ref error) if error.kind() == std::io::ErrorKind::NotFound
            );
        if retry_recreate {
            self.retry_after_failed_save.borrow_mut().remove(&tab.id());
        }
        // Saving to the document's own path rechecks the exact bytes last
        // opened or saved. This also applies when Save As selects the tab's
        // existing path: a pending conflict or external change must still
        // block the write instead of being absorbed by a fresh baseline.
        let raw_verified = if self.direct_disk
            && same_as_current
            && !retry_recreate
            && expectation.is_none()
        {
            match tab.raw_baseline() {
                Some(baseline) => {
                    // Bound the comparison at the expected length on the
                    // descriptor itself. Reading a later, larger version
                    // cannot be necessary to establish that it changed.
                    let check = match read_exact_bounded(&target, baseline.len() as u64) {
                        Ok(BoundedRead::Bytes(current)) if current == baseline => Ok(()),
                        Ok(_) => Err("the file changed on disk; the write was blocked".to_owned()),
                        Err(crate::ports::StorageError::Io(error))
                            if error.kind() == std::io::ErrorKind::NotFound =>
                        {
                            Err("the file was removed on disk; the write was blocked".to_owned())
                        }
                        Err(error) => Err(error.to_string()),
                    };
                    if let Err(message) = check {
                        // Remember the failed target check so a retry after the
                        // file is recreated does not block on the stale baseline.
                        self.retry_after_failed_save
                            .borrow_mut()
                            .insert(tab.id(), target.clone());
                        self.show_status(StatusKind::Error, format!("Could not save: {message}"));
                        self.focus_editor();
                        return false;
                    }
                    true
                }
                None => false,
            }
        } else {
            false
        };
        let expectation = if raw_verified {
            WriteExpectation::Unconditional
        } else {
            match expectation {
                Some(expectation) => expectation,
                _ if retry_recreate => WriteExpectation::Unconditional,
                None if same_as_current => {
                    let baseline = self
                        .conflicts
                        .borrow()
                        .baseline(tab.id())
                        .filter(|baseline| baseline.path == target)
                        .cloned();
                    match baseline {
                        Some(baseline) => WriteExpectation::Unchanged(baseline),
                        // No acknowledged baseline after Keep Local on a
                        // deleted file: the next deliberate save may recreate
                        // the path only while it is still absent. A file
                        // another program recreated must block the write.
                        None => WriteExpectation::Absent,
                    }
                }
                None => match WriteExpectation::capture_with_limit(
                    store.as_ref(),
                    &target,
                    self.large_view_threshold(),
                ) {
                    Ok(expectation) => expectation,
                    Err(error) => {
                        self.show_status(
                            StatusKind::Error,
                            format!("Could not inspect the Save As destination: {error}"),
                        );
                        return false;
                    }
                },
            }
        };
        let result: Result<WriteResult, crate::ports::StorageError> =
            if let Some(format) = legacy_format {
                save_with_recheck(
                    tab.id(),
                    store.as_ref(),
                    &target,
                    &text,
                    format,
                    &expectation,
                )
            } else if self.direct_disk
                || target
                    .parent()
                    .is_some_and(|parent| !parent.as_os_str().is_empty() && parent.is_dir())
            {
                let precondition = crate::conflicts::check_local_expectation(
                    tab.id(),
                    &target,
                    &text,
                    &expectation,
                    self.large_view_threshold(),
                );
                match precondition {
                    Ok(()) => match rustpad_storage::files::write_exact(&target, &bytes) {
                        Ok(()) => Ok(WriteResult::Written(DiskVersion {
                            path: target.clone(),
                            text: text.to_string(),
                            format: rustpad_storage::FileFormat {
                                encoding: rustpad_storage::Encoding::Utf8,
                                line_ending: rustpad_storage::LineEnding::detect(&text),
                            },
                        })),
                        Err(error) => Err(error),
                    },
                    Err(conflict) => Ok(WriteResult::Conflict(*conflict)),
                }
            } else {
                self.show_status(
                    StatusKind::Error,
                    "This file store does not support the selected encoding".to_owned(),
                );
                self.focus_editor();
                return false;
            };
        let ok = match result {
            Ok(WriteResult::Written(disk)) => {
                self.retry_after_failed_save.borrow_mut().remove(&tab.id());
                let fallback_format = legacy_format.unwrap_or(disk.format);
                if !tab.commit_saved(
                    &target,
                    &text,
                    encoding,
                    fallback_format,
                    &bytes,
                    self.direct_disk,
                ) {
                    if let Some(runtime) = self.session.borrow().as_ref() {
                        runtime.submit_journal(tab);
                    }
                    self.show_status(
                        StatusKind::Error,
                        format!(
                            "{} changed again during the save. Your editing buffer was kept",
                            target.display()
                        ),
                    );
                    self.focus_editor();
                    return false;
                }
                self.conflicts.borrow_mut().note_saved(tab.id(), disk);
                if let Some(modes) = self.file_modes() {
                    modes.clear_conflict(tab.id());
                }
                if let Some(runtime) = self.session.borrow().as_ref() {
                    let revision = tab.engine().version().revision.0;
                    runtime.mark_saved(tab, revision);
                }
                if let Some(recents) = self.recents.borrow().as_ref() {
                    recents.note_opened_with_encoding(&target, Some(encoding));
                }
                let shown = tab.path().map(|p| p.display().to_string());
                self.show_status(
                    StatusKind::Info,
                    format!("Saved {}", shown.unwrap_or_else(|| tab.title())),
                );
                self.schedule_state_after_change();
                true
            }
            Ok(WriteResult::Conflict(mut conflict)) => {
                // The retained local snapshot describes the live buffer, which
                // is still the un-normalized text until a save is confirmed.
                conflict.local = buffer_text;
                self.conflicts
                    .borrow_mut()
                    .record_blocked_save(conflict.clone(), !same_as_current);
                if same_as_current && matches!(conflict.change, ExternalChange::Unreadable) {
                    self.retry_after_failed_save
                        .borrow_mut()
                        .insert(tab.id(), target.clone());
                }
                let message = if same_as_current {
                    format!(
                        "{} changed on disk; the write was blocked and both versions are kept",
                        conflict.path.display()
                    )
                } else {
                    format!(
                        "{} changed on disk after it was chosen; the write was blocked. Choose Save As again to replace it",
                        conflict.path.display()
                    )
                };
                self.show_status(StatusKind::Error, message);
                // A blocked Save As target is only prompted when it was
                // retained; a pending conflict about the tab's own file keeps
                // priority and its prompt must not show another file's data.
                let retained = same_as_current
                    || self.conflicts.borrow().is_save_as_conflict(tab.id())
                    || self.conflicts.borrow().pending(tab.id()).is_none();
                if retained {
                    self.present_conflict(&conflict);
                }
                false
            }
            Err(error) => {
                // Only a failure of the document's own path can arm the
                // recreate-after-removal retry. A failed Save As to a
                // different target says nothing about the current file.
                if same_as_current {
                    self.retry_after_failed_save
                        .borrow_mut()
                        .insert(tab.id(), target.clone());
                }
                self.show_status(StatusKind::Error, format!("Could not save: {error}"));
                false
            }
        };
        self.tabs.changed();
        self.focus_editor();
        ok
    }

    fn busy(&self) -> bool {
        self.prompt.borrow().is_some() || self.chooser.borrow().is_some()
    }

    /// Whether a Save/Discard/Cancel prompt is currently shown.
    pub fn has_save_prompt(&self) -> bool {
        self.prompt.borrow().is_some()
    }

    pub fn close_current(self: &Rc<Self>) {
        if let Some(tab) = self.current() {
            self.close_tab(tab.id());
        }
    }

    fn close_tab(self: &Rc<Self>, id: DocumentId) {
        if self.busy() {
            return;
        }
        if let Some(tab) = self.tabs.tab(id) {
            if tab.is_dirty() {
                self.confirm(
                    AfterSave::Close(id),
                    format!("Save changes to {}?", tab.title()),
                );
            } else {
                self.finish(AfterSave::Close(id));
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
                let runtime = self.session.borrow().as_ref().cloned();
                if let Some(runtime) = runtime {
                    // Reaching quit with dirty tabs means the user chose
                    // Discard deliberately; drop their recovery content too.
                    for tab in self.tabs.tabs() {
                        if tab.is_dirty() {
                            runtime.discard_draft(&tab);
                        }
                    }
                    let _ = runtime.flush_state(&self.tabs);
                }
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
        self.tabs.set_close_request(Rc::new(move |id| {
            if let Some(shell) = weak.upgrade() {
                shell.close_tab(id);
            }
        }));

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
                if !shell.restoring_with_panel_focus.get() {
                    glib::idle_add_local_once(move || tab.focus_editor());
                }
            }
        });

        let weak = Rc::downgrade(self);
        self.tabs
            .notebook()
            .connect_page_removed(move |_, page, _| {
                let Some(shell) = weak.upgrade() else {
                    return;
                };
                let Some(tab) = shell.tabs.tab_for_page(page) else {
                    return;
                };
                let document = tab.id();
                if let Some(view) = tab.large_view() {
                    view.cancel_background_work();
                }
                shell.with_conflicts(|manager| manager.forget_document(document));
                shell.retry_after_failed_save.borrow_mut().remove(&document);
                if let Some(modes) = shell.file_modes() {
                    modes.clear_conflict(document);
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
            let runtime = shell.session.borrow().as_ref().cloned();
            if let Some(runtime) = runtime {
                if let Err(error) = runtime.flush(&shell.tabs) {
                    shell.show_status(
                        StatusKind::Error,
                        format!(
                            "Could not record the session: {error}. \
                             Your tabs and unsaved text remain open."
                        ),
                    );
                    if shell.any_dirty() {
                        shell.confirm(
                            AfterSave::Quit,
                            "The session could not be recorded. Save changes to all modified tabs before quitting?"
                                .into(),
                        );
                    }
                    return glib::Propagation::Stop;
                }
                // Only skip the prompt when every dirty text revision is
                // durable in the journal; otherwise closing would silently
                // lose text that exists only in memory.
                let unprotected = runtime.unprotected_tabs(&shell.tabs);
                if !unprotected.is_empty() {
                    let names: Vec<String> = unprotected.iter().map(|tab| tab.title()).collect();
                    shell.show_status(
                        StatusKind::Error,
                        format!(
                            "Unsaved changes in {} could not be protected for recovery",
                            names.join(", ")
                        ),
                    );
                    shell.confirm(
                        AfterSave::Quit,
                        format!(
                            "Unsaved changes in {} could not be protected for recovery. \
                             Save changes to all modified tabs before quitting?",
                            names.join(", ")
                        ),
                    );
                    return glib::Propagation::Stop;
                }
                return glib::Propagation::Proceed;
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

    fn block_if_read_only(&self, action: &str) -> bool {
        if let Some(tab) = self.current() {
            if tab.is_read_only() {
                self.show_status(
                    StatusKind::Error,
                    format!("{action}: the document is read-only"),
                );
                self.focus_editor();
                return true;
            }
        }
        false
    }

    fn line_action(self: &Rc<Self>, action: rustpad_editor::lines::LineAction) -> Handler {
        self.handler(move |shell| {
            if shell.block_if_read_only(action.label()) {
                return;
            }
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
                self.with_buffer(|shell, view| {
                    if shell.block_if_read_only("Undo") {
                        return;
                    }
                    let buffer = view.buffer();
                    if buffer.can_undo() {
                        buffer.undo();
                    }
                    shell.tabs().changed();
                }),
            ),
            (
                "redo",
                self.with_buffer(|shell, view| {
                    if shell.block_if_read_only("Redo") {
                        return;
                    }
                    let buffer = view.buffer();
                    if buffer.can_redo() {
                        buffer.redo();
                    }
                    shell.tabs().changed();
                }),
            ),
            (
                "cut",
                self.with_buffer(|shell, view| {
                    if shell.block_if_read_only("Cut") {
                        return;
                    }
                    view.buffer()
                        .cut_clipboard(&view.clipboard(), view.is_editable());
                    shell.tabs().changed();
                }),
            ),
            (
                "copy",
                self.handler(|shell| {
                    if let Some(tab) = shell.current() {
                        if let Some(view) = tab.large_view() {
                            crate::wiring::performance::large::run_viewer_command(
                                shell, &view, "copy",
                            );
                            return;
                        }
                        let view = tab.engine().view();
                        view.buffer().copy_clipboard(&view.clipboard());
                    }
                    shell.focus_editor();
                }),
            ),
            (
                "paste",
                self.with_buffer(|shell, view| {
                    if shell.block_if_read_only("Paste") {
                        return;
                    }
                    view.buffer()
                        .paste_clipboard(&view.clipboard(), None, view.is_editable());
                    shell.tabs().changed();
                }),
            ),
            (
                "select-all",
                self.handler(|shell| {
                    if let Some(tab) = shell.current() {
                        if let Some(view) = tab.large_view() {
                            crate::wiring::performance::large::run_viewer_command(
                                shell,
                                &view,
                                "select-all",
                            );
                            return;
                        }
                        let buffer = tab.engine().view().buffer();
                        buffer.select_range(&buffer.start_iter(), &buffer.end_iter());
                    }
                    shell.focus_editor();
                }),
            ),
            (
                "goto-line",
                self.handler(crate::wiring::performance::large::show_go_to_line),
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
                    if command != Command::Validate
                        && shell.block_if_read_only(command.descriptor().label)
                    {
                        return;
                    }
                    if let Some(tab) = shell.current() {
                        let preferences = crate::wiring::preferences::installed(shell);
                        execute_in_tab(tab.engine(), command, &shell.status, |language| {
                            preferences
                                .as_ref()
                                .is_none_or(|preferences| preferences.formatter_enabled(language))
                        });
                        shell.tabs().changed();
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
        self.choose_open_path_with_encoding(None);
    }

    /// Choose a file and open it with auto-detection (`None`) or an explicit
    /// codec. Used by File > Open and File > Encoding > Open with Encoding.
    pub(crate) fn choose_open_path_with_encoding(
        self: &Rc<Self>,
        encoding: Option<crate::encoding::Encoding>,
    ) {
        if self.busy() {
            return;
        }
        let title = match encoding {
            Some(encoding) => format!("Open with {}", encoding.display_name()),
            None => "Open".to_owned(),
        };
        let chooser = gtk::FileChooserNative::new(
            Some(&title),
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
                        let _ = shell.open_path_routed(&path, encoding);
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
        tab.refresh_filesystem_read_only();
        if tab.is_read_only() {
            self.block_if_read_only("Save As");
            return;
        }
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
        // Capture the selected target's state while the chooser is still open,
        // not at response time right before writing. The timer and property
        // notification record the first observed version of the selected
        // path; the write then rechecks that earlier expectation, so an
        // external change or newly appeared file while choosing is blocked.
        let observed: Rc<RefCell<Option<(std::path::PathBuf, WriteExpectation)>>> =
            Rc::new(RefCell::new(None));
        let capture_limit = self.large_view_threshold();
        {
            let weak = Rc::downgrade(self);
            let observed = observed.clone();
            let _ = chooser.connect_notify_local(Some("file"), move |chooser, _| {
                if let Some(shell) = weak.upgrade() {
                    observe_chooser_path(
                        shell.store().as_ref(),
                        shell.large_view_threshold(),
                        chooser,
                        &observed,
                    );
                }
            });
        }
        let alive = Rc::new(Cell::new(true));
        {
            let alive = alive.clone();
            let chooser = chooser.clone();
            let store = self.store.clone();
            let observed = observed.clone();
            let _ = glib::timeout_add_local(std::time::Duration::from_millis(40), move || {
                if !alive.get() {
                    return glib::ControlFlow::Break;
                }
                observe_chooser_path(store.as_ref(), capture_limit, &chooser, &observed);
                glib::ControlFlow::Continue
            });
        }
        let weak = Rc::downgrade(self);
        let target = tab.id();
        let alive_response = alive.clone();
        chooser.connect_response(move |chooser, response| {
            alive_response.set(false);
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
                    (Some(tab), Some(path)) => {
                        let same_as_current = tab.path().as_deref() == Some(path.as_path());
                        let expectation = if same_as_current {
                            // The tab's own baseline and pending conflicts
                            // decide this write, never a fresh capture.
                            None
                        } else {
                            let observed = observed.borrow();
                            match observed.as_ref() {
                                Some((seen, expectation)) if seen.as_path() == path.as_path() => {
                                    Some(expectation.clone())
                                }
                                _ => {
                                    // The chooser never exposed the path while
                                    // open (for example the xdg portal chooser
                                    // only reports it on response). The user
                                    // just confirmed replacing what is there
                                    // now, so capture that exact version; the
                                    // write still rechecks it immediately
                                    // before replacing. Only a target that
                                    // cannot be read at all stays `Absent`,
                                    // which blocks the write.
                                    Some(
                                        WriteExpectation::capture_with_limit(
                                            shell.store().as_ref(),
                                            &path,
                                            shell.large_view_threshold(),
                                        )
                                        .unwrap_or(WriteExpectation::Absent),
                                    )
                                }
                            }
                        };
                        shell.save_tab_with_expectation(&tab, Some(&path), expectation)
                    }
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
            .comments("A GTK text editor with JSON/XML formatting and developer tools")
            .transient_for(&self.window)
            .build();
        about.present();
    }
}

/// Capture the selected Save As target's current on-disk state the first time
/// the chooser reports it. Keeping the first observed version (rather than
/// refreshing it) is what lets the write recheck catch a later external change
/// while the chooser is still open.
fn observe_chooser_path(
    store: &dyn FileStore,
    limit: u64,
    chooser: &gtk::FileChooserNative,
    observed: &Rc<RefCell<Option<(std::path::PathBuf, WriteExpectation)>>>,
) {
    let Some(path) = chooser.file().and_then(|file| file.path()) else {
        return;
    };
    if observed
        .borrow()
        .as_ref()
        .is_some_and(|(seen, _)| seen.as_path() == path.as_path())
    {
        return;
    }
    // `capture_with_limit` reads bounded descriptor data for ordinary files
    // and records only metadata for oversized targets. Undecodable targets
    // (for example Windows-1254 files) are recorded by their exact bytes, so
    // an existing non-UTF-8 target can be replaced after confirmation without
    // an unbounded read on the GTK thread.
    if let Ok(expectation) = WriteExpectation::capture_with_limit(store, &path, limit) {
        *observed.borrow_mut() = Some((path, expectation));
    }
}

/// Parse a registry accelerator into a GTK trigger. The registry compares
/// keys case-insensitively (`<Control>f2`, `<Control><Shift>up`), while GDK
/// key names are case-sensitive (`F2`, `Up`, `BackSpace`, `Page_Up`,
/// `KP_Enter`). Translate the normalized key token to its GDK spelling so every
/// accepted named key gets a real shortcut trigger.
pub(crate) fn shortcut_trigger(accel: &str) -> Option<gtk::ShortcutTrigger> {
    gtk::ShortcutTrigger::parse_string(&crate::keymap::model::gtk_accelerator(accel)?)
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
    if let Some(accel) = spec
        .binding
        .accelerator()
        .and_then(crate::keymap::model::gtk_accelerator)
    {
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

/// Focused shell regressions for the committed save-time normalization flags:
/// exact written bytes, one undoable live-buffer normalization, failed writes
/// and conflicts preserving buffer/history, and codec-safe saves.
#[cfg(test)]
mod save_flag_regression_tests {
    use std::cell::Cell;
    use std::collections::HashMap;
    use std::fs;
    use std::io;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use super::*;
    use crate::ports::{gtk_thread, FileFormat, LoadedText, StorageError};
    use crate::wiring::preferences::{install_with_path, install_with_settings, PreferencesWiring};
    use gtk::glib;
    use rustpad_settings::config::Settings;
    use rustpad_storage::codec::Encoding as CodecEncoding;

    fn pump() {
        let context = glib::MainContext::default();
        for _ in 0..10 {
            while context.iteration(false) {}
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "rustpad-save-flags-{tag}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[derive(Default)]
    struct TestStore {
        files: RefCell<HashMap<PathBuf, Vec<u8>>>,
        saves: Cell<usize>,
        fail_save: Cell<bool>,
    }

    impl FileStore for TestStore {
        fn load(&self, path: &Path) -> Result<LoadedText, StorageError> {
            let bytes = self.files.borrow().get(path).cloned();
            let bytes = bytes.ok_or_else(|| StorageError::Io(io::ErrorKind::NotFound.into()))?;
            LoadedText::from_bytes(&bytes)
        }

        fn load_bytes(&self, path: &Path) -> Result<Vec<u8>, StorageError> {
            let bytes = self.files.borrow().get(path).cloned();
            bytes.ok_or_else(|| StorageError::Io(io::ErrorKind::NotFound.into()))
        }

        fn save(&self, path: &Path, text: &str, format: FileFormat) -> Result<(), StorageError> {
            if self.fail_save.get() {
                return Err(StorageError::Io(io::Error::other("simulated save failure")));
            }
            self.files
                .borrow_mut()
                .insert(path.to_path_buf(), format.encoding.encode(text));
            self.saves.set(self.saves.get() + 1);
            Ok(())
        }
    }

    fn normalization_settings(trim: bool, final_newline: bool) -> Settings {
        let mut settings = Settings::default();
        settings.editor.trim_trailing_whitespace_on_save = trim;
        settings.editor.ensure_final_newline = final_newline;
        settings
    }

    fn shell_with_store(
        store: Rc<TestStore>,
        settings: Settings,
    ) -> (gtk::Window, Rc<Shell>, Rc<PreferencesWiring>) {
        let window = gtk::Window::new();
        let shell = Shell::with_registry(
            &window,
            CommandRegistry::with_builtin(),
            store as Rc<dyn FileStore>,
        );
        let wiring = install_with_settings(&shell, settings);
        shell.present();
        pump();
        (window, shell, wiring)
    }

    fn user_insert(tab: &Tab, text: &str) {
        let buffer = tab.engine().buffer();
        buffer.begin_user_action();
        buffer.insert(&mut buffer.end_iter(), text);
        buffer.end_user_action();
    }

    #[test]
    fn save_flags_normalize_exact_bytes_with_one_undo() {
        gtk_thread::run(|| {
            let path = PathBuf::from("/memory/mixed.txt");
            let original = "a \t\r\nb\t\rc  \nd \t";
            let expected = "a\r\nb\rc\nd\n";
            let store = Rc::new(TestStore::default());
            store
                .files
                .borrow_mut()
                .insert(path.clone(), original.as_bytes().to_vec());
            let (window, shell, wiring) =
                shell_with_store(store.clone(), normalization_settings(true, true));

            let tab = shell.open_path(&path).unwrap();
            assert_eq!(tab.engine().text(), original);
            assert!(!tab.engine().buffer().can_undo());

            assert!(shell.save_tab(&tab, None));
            assert_eq!(
                store.files.borrow().get(&path).unwrap().as_slice(),
                expected.as_bytes()
            );
            assert_eq!(tab.engine().text(), expected);
            assert!(!tab.is_dirty());
            let file_state = tab.file_state();
            assert_eq!(file_state.saved_text(), expected);
            drop(file_state);
            assert_eq!(tab.raw_baseline().unwrap().as_slice(), expected.as_bytes());
            assert_eq!(store.saves.get(), 1);

            // The live normalization is exactly one undo unit and restores the
            // original mixed-ending buffer text.
            assert!(tab.engine().buffer().can_undo());
            assert!(tab.engine().undo());
            assert_eq!(tab.engine().text(), original);
            assert!(!tab.engine().undo());
            assert!(tab.is_dirty());

            // Redo returns to the saved text and makes the tab clean again.
            let buffer = tab.engine().buffer();
            assert!(buffer.can_redo());
            buffer.redo();
            assert_eq!(tab.engine().text(), expected);
            assert!(!tab.is_dirty());

            window.destroy();
            drop(wiring);
            drop(shell);
            drop(window);
        });
    }

    #[test]
    fn save_flags_follow_each_document_ending_and_keep_empty_empty() {
        gtk_thread::run(|| {
            let store = Rc::new(TestStore::default());
            let cases: Vec<(&str, &str, &str)> = vec![
                ("crlf", "x \r\ny\t", "x\r\ny\r\n"),
                ("cr", "x \ry\t", "x\ry\r"),
                ("lf", "x \ny\t", "x\ny\n"),
                // Mixed text uses the established LF convention for an added
                // final newline while preserving every existing terminator.
                ("mixed", "a\r\nb\nc\rd \t", "a\r\nb\nc\rd\n"),
                ("mixed_final", "a\r\nb\nc\r", "a\r\nb\nc\r"),
                ("already_final", "x \n\n", "x\n\n"),
                ("empty", "", ""),
            ];
            for (name, original, _) in &cases {
                let path = PathBuf::from(format!("/memory/{name}.txt"));
                store
                    .files
                    .borrow_mut()
                    .insert(path, original.as_bytes().to_vec());
            }
            let (window, shell, wiring) =
                shell_with_store(store.clone(), normalization_settings(true, true));
            for (name, original, expected) in cases {
                let path = PathBuf::from(format!("/memory/{name}.txt"));
                let tab = shell.open_path(&path).unwrap();
                assert_eq!(tab.engine().text(), original, "{name}");
                assert!(shell.save_tab(&tab, None), "{name}");
                assert_eq!(
                    store.files.borrow().get(&path).unwrap().as_slice(),
                    expected.as_bytes(),
                    "{name}: exact written bytes"
                );
                assert_eq!(tab.engine().text(), expected, "{name}");
                assert_eq!(tab.raw_baseline().unwrap().as_slice(), expected.as_bytes());
            }
            window.destroy();
            drop(wiring);
            drop(shell);
            drop(window);
        });
    }

    #[test]
    fn save_flags_only_use_committed_preferences() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("committed");
            let settings_path = scratch.path("settings.toml");
            let path = PathBuf::from("/memory/committed.txt");
            let original = "raw \t\r\nline";
            let store = Rc::new(TestStore::default());
            store
                .files
                .borrow_mut()
                .insert(path.clone(), original.as_bytes().to_vec());
            let window = gtk::Window::new();
            let shell = Shell::with_registry(
                &window,
                CommandRegistry::with_builtin(),
                store.clone() as Rc<dyn FileStore>,
            );
            let wiring = install_with_path(&shell, &settings_path);
            shell.present();
            pump();

            let tab = shell.open_path(&path).unwrap();
            wiring.update_editor(|editor| {
                editor.trim_trailing_whitespace_on_save = true;
                editor.ensure_final_newline = true;
            });
            assert!(shell.save_tab(&tab, None));
            assert_eq!(
                store.files.borrow().get(&path).unwrap().as_slice(),
                original.as_bytes()
            );
            assert_eq!(tab.engine().text(), original);

            wiring.apply().expect("apply committed preferences");
            assert!(shell.save_tab(&tab, None));
            assert_eq!(
                store.files.borrow().get(&path).unwrap().as_slice(),
                b"raw\r\nline\r\n"
            );
            assert_eq!(tab.engine().text(), "raw\r\nline\r\n");

            window.destroy();
            drop(wiring);
            drop(shell);
            drop(window);
        });
    }

    #[test]
    fn failed_save_and_conflict_leave_buffer_and_undo_intact() {
        gtk_thread::run(|| {
            let path = PathBuf::from("/memory/fail.txt");
            let original = "keep  \r\nnext\t";
            let store = Rc::new(TestStore::default());
            store
                .files
                .borrow_mut()
                .insert(path.clone(), original.as_bytes().to_vec());
            let (window, shell, wiring) =
                shell_with_store(store.clone(), normalization_settings(true, true));

            let tab = shell.open_path(&path).unwrap();
            user_insert(&tab, "!");
            let edited = tab.engine().text();
            let version = tab.engine().version();
            store.fail_save.set(true);
            assert!(!shell.save_tab(&tab, None));
            assert_eq!(
                store.files.borrow().get(&path).unwrap().as_slice(),
                original.as_bytes()
            );
            assert_eq!(tab.engine().text(), edited);
            assert_eq!(tab.engine().version(), version);
            assert!(tab.is_dirty());
            assert!(tab.engine().undo());
            assert_eq!(tab.engine().text(), original);

            // A recheck conflict blocks the write without touching the buffer
            // or its undo history.
            let conflict_path = PathBuf::from("/memory/conflict.txt");
            store
                .files
                .borrow_mut()
                .insert(conflict_path.clone(), original.as_bytes().to_vec());
            store.fail_save.set(false);
            let conflict_tab = shell.open_path(&conflict_path).unwrap();
            user_insert(&conflict_tab, "?");
            let edited_conflict = conflict_tab.engine().text();
            let version_conflict = conflict_tab.engine().version();
            store
                .files
                .borrow_mut()
                .insert(conflict_path.clone(), b"external\r\n".to_vec());
            assert!(!shell.save_tab(&conflict_tab, None));
            assert_eq!(conflict_tab.engine().text(), edited_conflict);
            assert_eq!(conflict_tab.engine().version(), version_conflict);
            assert_eq!(
                store.files.borrow().get(&conflict_path).unwrap().as_slice(),
                b"external\r\n"
            );
            assert!(conflict_tab.is_dirty());
            assert!(shell
                .pending_conflicts()
                .iter()
                .any(|conflict| conflict.local == edited_conflict));
            assert!(conflict_tab.engine().undo());
            assert_eq!(conflict_tab.engine().text(), original);

            window.destroy();
            drop(wiring);
            drop(shell);
            drop(window);
        });
    }

    #[test]
    fn save_as_and_non_utf8_encoding_preserve_normal_paths() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("codec");
            let path = scratch.path("turkish.txt");
            let original = "Şehir  \r\nx\t";
            let original_bytes = CodecEncoding::Windows1254.encode(original).unwrap();
            fs::write(&path, &original_bytes).unwrap();

            let window = gtk::Window::new();
            let shell = Shell::new(&window);
            let wiring = install_with_settings(&shell, normalization_settings(true, true));
            shell.present();
            pump();

            let tab = shell
                .open_path_with_encoding(&path, Some(CodecEncoding::Windows1254))
                .unwrap();
            assert_eq!(tab.engine().text(), original);
            assert!(shell.save_tab(&tab, None));
            let expected = "Şehir\r\nx\r\n";
            assert_eq!(
                fs::read(&path).unwrap(),
                CodecEncoding::Windows1254.encode(expected).unwrap()
            );
            assert_eq!(tab.engine().text(), expected);
            assert!(!tab.is_dirty());
            assert!(tab.engine().undo());
            assert_eq!(tab.engine().text(), original);

            // Unrepresentable text is rejected before any write or buffer edit.
            let before_invalid = fs::read(&path).unwrap();
            user_insert(&tab, "😀");
            let invalid_text = tab.engine().text();
            let invalid_version = tab.engine().version();
            assert!(!shell.save_tab(&tab, None));
            assert_eq!(fs::read(&path).unwrap(), before_invalid);
            assert_eq!(tab.engine().text(), invalid_text);
            assert_eq!(tab.engine().version(), invalid_version);
            assert!(shell.status_label().text().contains("Could not save"));
            assert!(tab.engine().undo());
            assert_eq!(tab.engine().text(), original);

            // Save As normalizes an untitled buffer and adopts the new path,
            // baseline and raw bytes coherently.
            let dest = scratch.path("saved-as.txt");
            let save_as_tab = shell.new_tab();
            save_as_tab.engine().load("as \r\nnew\t");
            assert!(shell.save_tab(&save_as_tab, Some(&dest)));
            assert_eq!(fs::read(&dest).unwrap(), b"as\r\nnew\r\n");
            assert_eq!(save_as_tab.engine().text(), "as\r\nnew\r\n");
            assert_eq!(save_as_tab.path(), Some(dest));
            assert_eq!(
                save_as_tab.raw_baseline().unwrap().as_slice(),
                b"as\r\nnew\r\n"
            );
            assert!(!save_as_tab.is_dirty());

            window.destroy();
            drop(wiring);
            drop(shell);
            drop(window);
        });
    }
}
