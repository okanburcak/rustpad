//! T098 preferences wiring: connects the preferences dialog to the live shell.
//!
//! * Preferences are loaded non-fatally from the versioned TOML store and kept
//!   in a draft.  Theme, view, shortcut and toolbar previews update the real
//!   GTK shell reversibly; only an explicit Apply writes the file and commits
//!   the draft.  Cancel restores the last applied values and Defaults resets
//!   only the draft.
//! * Shortcut editing reuses the T093 keymap controller and editor panel with
//!   an in-memory draft store, so rebinding formatting shortcuts previews
//!   immediately without writing the settings file.
//! * Themes preview through [`crate::appearance::ThemeController`]; toolbar
//!   visibility and ordering rebuild the real toolbar widget while menus and
//!   shortcuts stay intact so core commands remain reachable.
//! * Macros (recording, named library, replay with one-undo-per-run, active
//!   document guard, read-only guard and cancellation) and configured user
//!   commands (explicit action only, direct argv, bounded output/runtime and
//!   cancellation) are wired here as well.
//! * Preferences and other window-wide actions are direct `win.*` actions, so
//!   they stay reachable while a read-only large-file viewer tab is active;
//!   document actions such as macro replay still refuse that viewer's hidden
//!   editor placeholder.

mod commands;
mod custom_theme;
mod dialog;
mod macros;

#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::{Rc, Weak};

use gtk::gio;
use gtk::glib;
use gtk::glib::variant::ToVariant;
use gtk::prelude::*;
use sourceview5::prelude::{BufferExt, ViewExt};

use rustpad_settings::config::{
    default_toolbar_actions, load_from_path, Diagnostic, EditorSettings, FormatterKind, LoadStatus,
    LoadedSettings, Settings, Theme as SettingsTheme, UserCommand as SettingsUserCommand,
};

use crate::appearance::{style_scheme_for_mode, ThemeController, ThemeMode};
use crate::keymap::{
    apply_to_shell as apply_keymap_to_shell, install as install_keymap_ui, Keymap, KeymapChange,
    KeymapError, KeymapStore, KeymapUi, StoreError,
};
use crate::ports::{EditorEngine, StatusKind};
use crate::preferences::PreferencesSession;
use crate::shell::Shell;

pub use crate::keymap::{ActionEntry, KeymapNotice};
pub use crate::preferences::{ToolbarEditor, ToolbarEntry, ToolbarModel};
pub use commands::{run_limits, tool_command, UserCommandReport};
pub use custom_theme::CustomThemePanel;

pub use dialog::PreferencesDialog;

/// Action name (without `win.`) of the Preferences dialog.
pub const PREFERENCES_ACTION: &str = "preferences";
/// Action name of the explicit configured user-command launcher.
pub const USER_COMMAND_ACTION: &str = "user-command";
/// Action name for cancelling running configured commands.
pub const CANCEL_USER_COMMAND_ACTION: &str = "cancel-user-command";
/// Action names for macro recording/replay/cancellation.
pub const MACRO_RECORD_ACTION: &str = "macro-record";
pub const MACRO_REPLAY_ACTION: &str = "macro-replay";
pub const MACRO_CANCEL_ACTION: &str = "macro-cancel";

thread_local! {
    /// Strong per-shell wiring table so registered actions keep working even
    /// when the caller discards the `Rc` returned by `install`.  Entries are
    /// removed when the shell window is destroyed.
    static INSTALLED: RefCell<Vec<(usize, Rc<PreferencesWiring>)>> = const { RefCell::new(Vec::new()) };
}

fn shell_key(shell: &Shell) -> usize {
    std::ptr::from_ref(shell) as usize
}

/// The preferences wiring installed on `shell`, if any.
pub fn installed(shell: &Shell) -> Option<Rc<PreferencesWiring>> {
    let key = shell_key(shell);
    INSTALLED.with(|installed| {
        let installed = installed.borrow();
        installed
            .iter()
            .find(|(candidate, _)| *candidate == key)
            .map(|(_, wiring)| wiring.clone())
    })
}

/// Alias for [`installed`].
pub fn wiring(shell: &Rc<Shell>) -> Option<Rc<PreferencesWiring>> {
    installed(shell)
}

fn remember(shell: &Rc<Shell>, wiring: &Rc<PreferencesWiring>) {
    let key = shell_key(shell);
    INSTALLED.with(|installed| {
        let mut installed = installed.borrow_mut();
        installed.retain(|(candidate, _)| *candidate != key);
        installed.push((key, wiring.clone()));
    });
    // GTK unmaps the editor before its last GObject reference drops.
    // Close Preferences while the editor's transient parent is still valid.
    let weak = Rc::downgrade(wiring);
    shell.window().connect_unmap(move |_| {
        if let Some(dialog) = weak.upgrade().and_then(|wiring| wiring.dialog()) {
            dialog.cancel_and_close();
        }
    });
    shell.window().connect_destroy(move |_| {
        INSTALLED.with(|installed| {
            installed
                .borrow_mut()
                .retain(|(candidate, _)| *candidate != key);
        });
    });
}

struct DraftShortcutStore {
    session: Rc<RefCell<PreferencesSession>>,
}

impl KeymapStore for DraftShortcutStore {
    fn load_shortcuts(&self) -> Result<BTreeMap<String, String>, StoreError> {
        Ok(self.session.borrow().draft().keyboard.shortcuts.clone())
    }

    fn save_shortcuts(&self, shortcuts: &BTreeMap<String, String>) -> Result<(), StoreError> {
        self.session.borrow_mut().draft_mut().keyboard.shortcuts = shortcuts.clone();
        Ok(())
    }
}

/// Live preferences wiring attached to one shell window.
pub struct PreferencesWiring {
    shell: Weak<Shell>,
    session: Rc<RefCell<PreferencesSession>>,
    keymap_ui: Rc<KeymapUi>,
    toolbar: RefCell<ToolbarModel>,
    dialog: RefCell<Option<Rc<PreferencesDialog>>>,
    font_provider: RefCell<Option<gtk::CssProvider>>,
    custom_theme: RefCell<custom_theme::CustomThemeRuntime>,
    macros: Rc<RefCell<macros::MacroRuntime>>,
    commands: Rc<RefCell<commands::CommandRuntime>>,
}

impl Drop for PreferencesWiring {
    fn drop(&mut self) {
        if let Some(provider) = self.font_provider.borrow_mut().take() {
            if let Some(shell) = self.shell.upgrade() {
                let display = WidgetExt::display(shell.window());
                gtk::style_context_remove_provider_for_display(
                    &display,
                    provider.upcast_ref::<gtk::StyleProvider>(),
                );
            }
        }
    }
}

impl PreferencesWiring {
    pub fn shell(&self) -> Option<Rc<Shell>> {
        self.shell.upgrade()
    }

    /// The underlying draft session for read-only status inspection.
    pub fn drafts(&self) -> (Settings, Settings) {
        let session = self.session.borrow();
        (session.draft().clone(), session.committed().clone())
    }

    pub fn draft_settings(&self) -> Settings {
        self.session.borrow().draft().clone()
    }

    pub fn committed_settings(&self) -> Settings {
        self.session.borrow().committed().clone()
    }

    pub(crate) fn committed_save_flags(&self) -> (bool, bool) {
        let session = self.session.borrow();
        let editor = &session.committed().editor;
        (
            editor.trim_trailing_whitespace_on_save,
            editor.ensure_final_newline,
        )
    }

    pub fn committed_toolbar_actions(&self) -> Vec<String> {
        self.committed_settings().appearance.toolbar_actions
    }

    pub fn toolbar_model(&self) -> ToolbarModel {
        self.toolbar.borrow().clone()
    }

    pub fn toolbar_actions(&self) -> Vec<String> {
        self.toolbar.borrow().visible_actions()
    }

    pub fn show_toolbar(&self) -> bool {
        self.toolbar.borrow().show_toolbar
    }

    pub fn settings_path(&self) -> Option<PathBuf> {
        self.session.borrow().path().map(|path| path.to_path_buf())
    }

    pub fn load_status(&self) -> LoadStatus {
        self.session.borrow().status()
    }

    pub fn diagnostics(&self) -> Vec<Diagnostic> {
        self.session.borrow().diagnostics().to_vec()
    }

    pub fn diagnostics_text(&self) -> String {
        self.session.borrow().diagnostics_text()
    }

    pub fn is_dirty(&self) -> bool {
        self.session.borrow().is_dirty()
    }

    pub fn needs_repair(&self) -> bool {
        self.session.borrow().needs_repair()
    }

    pub fn keymap_ui(&self) -> Rc<KeymapUi> {
        self.keymap_ui.clone()
    }

    pub fn keymap_snapshot(&self) -> Keymap {
        self.keymap_ui.snapshot()
    }

    pub fn shortcut_binding(&self, action: &str) -> Option<String> {
        self.keymap_ui.binding(action)
    }

    pub fn shortcut_entries(&self) -> Vec<ActionEntry> {
        self.keymap_ui.entries()
    }

    pub fn shortcut_notices(&self) -> Vec<KeymapNotice> {
        self.keymap_ui.notices()
    }

    pub fn open_dialog(self: &Rc<Self>) -> Rc<PreferencesDialog> {
        show_dialog(self)
    }

    /// Reserved page selection for callers that want to open a specific tab.
    pub fn open_dialog_page(self: &Rc<Self>, page: usize) -> Rc<PreferencesDialog> {
        let dialog = self.open_dialog();
        dialog.show_page(page);
        dialog
    }

    pub fn dialog(&self) -> Option<Rc<PreferencesDialog>> {
        self.dialog.borrow().clone()
    }

    pub(super) fn notify_dialog(&self) {
        let dialog = self.dialog.borrow().clone();
        if let Some(dialog) = dialog {
            dialog.refresh_from_wiring();
        }
    }

    /// Preview and select a theme in the draft.  The live shell switches to
    /// the selected theme immediately; Cancel restores the committed theme.
    pub fn preview_theme(&self, theme: SettingsTheme) {
        self.session.borrow_mut().draft_mut().appearance.theme = theme;
        self.apply_theme_preview(theme);
        self.notify_dialog();
    }

    /// Preview a theme mode directly.
    pub fn preview_theme_mode(&self, mode: ThemeMode) {
        self.preview_theme(settings_theme_from_mode(mode));
    }

    fn apply_theme_preview(&self, theme: SettingsTheme) {
        let Some(shell) = self.shell() else {
            return;
        };
        ensure_theme_controller(&shell);
        let mode = theme_mode_from_settings(theme);
        if let Some(controller) = shell.theme_controller() {
            controller.set_mode(mode);
            apply_scheme_to_tabs(&shell, controller.effective());
        } else {
            apply_scheme_to_tabs(&shell, mode);
        }
        // An active custom theme re-installs its CSS/style scheme after the
        // built-in mode switch; no-op when only built-in themes are active.
        self.custom_theme_reapply();
    }

    /// Update editor view settings in the draft and preview them live.
    pub fn update_editor(&self, change: impl FnOnce(&mut EditorSettings)) {
        {
            let mut session = self.session.borrow_mut();
            change(&mut session.draft_mut().editor);
        }
        let settings = self.session.borrow().draft().clone();
        self.apply_view_settings(&settings);
    }

    /// Update the editor font in the draft and preview it live.
    pub fn set_font(&self, family: impl Into<String>, size: u32) {
        let family = family.into();
        {
            let mut session = self.session.borrow_mut();
            let appearance = &mut session.draft_mut().appearance;
            appearance.font_family = rustpad_settings::config::normalize_font_family(&family)
                .unwrap_or(rustpad_settings::config::DEFAULT_FONT_FAMILY)
                .to_owned();
            appearance.font_size = size;
        }
        let settings = self.session.borrow().draft().clone();
        self.apply_view_settings(&settings);
    }

    /// Enable/disable one built-in formatter in the draft.
    pub fn set_formatter_enabled(&self, kind: FormatterKind, enabled: bool) {
        self.session
            .borrow_mut()
            .draft_mut()
            .tools
            .set_formatter_enabled(kind, enabled);
        self.notify_dialog();
    }

    pub(crate) fn formatter_enabled(&self, language: rustpad_contracts::Language) -> bool {
        use rustpad_contracts::Language;
        let session = self.session.borrow();
        let tools = &session.committed().tools;
        match language {
            Language::Json => tools.formatter_enabled(FormatterKind::Json),
            Language::Xml => tools.formatter_enabled(FormatterKind::Xml),
            Language::Rust => false,
        }
    }

    /// Enable/disable toolbar visibility in the draft and preview it live.
    pub fn set_show_toolbar(&self, show: bool) {
        if self.toolbar.borrow().show_toolbar == show {
            return;
        }
        self.toolbar.borrow_mut().show_toolbar = show;
        self.commit_toolbar_model();
    }

    /// Show or hide one toolbar action in the draft and preview it live.
    pub fn toggle_toolbar_action(&self, action: &str, visible: bool) -> bool {
        let changed = self.toolbar.borrow_mut().set_visible(action, visible);
        if changed {
            self.commit_toolbar_model();
        }
        changed
    }

    /// Move one toolbar action earlier/later in the order.  Returns true when
    /// the order changed.
    pub fn move_toolbar_action(&self, action: &str, delta: isize) -> bool {
        let changed = if delta < 0 {
            self.toolbar.borrow_mut().move_up(action)
        } else if delta > 0 {
            self.toolbar.borrow_mut().move_down(action)
        } else {
            false
        };
        if changed {
            self.commit_toolbar_model();
        }
        changed
    }

    pub fn move_toolbar_action_up(&self, action: &str) -> bool {
        self.move_toolbar_action(action, -1)
    }

    pub fn move_toolbar_action_down(&self, action: &str) -> bool {
        self.move_toolbar_action(action, 1)
    }

    /// Move one action to an explicit position in the toolbar list.
    pub fn move_toolbar_action_to(&self, action: &str, index: usize) -> bool {
        let changed = self.toolbar.borrow_mut().move_to(action, index);
        if changed {
            self.commit_toolbar_model();
        }
        changed
    }

    /// Replace the visible toolbar list (draft only) preserving current
    /// visibility and applying the given order.
    pub fn set_toolbar_actions(&self, actions: Vec<String>) {
        let show = self.toolbar.borrow().show_toolbar;
        let mut settings = self.session.borrow().draft().clone();
        settings.appearance.show_toolbar = show;
        settings.appearance.toolbar_actions = actions;
        let Some(shell) = self.shell() else {
            return;
        };
        let mut model = ToolbarModel::from_settings(&settings, shell.registry());
        model.show_toolbar = show;
        *self.toolbar.borrow_mut() = model;
        self.commit_toolbar_model();
    }

    /// Reset the toolbar draft to the built-in order and visibility.
    pub fn reset_toolbar(&self) {
        self.toolbar.borrow_mut().reset();
        self.commit_toolbar_model();
    }

    fn commit_toolbar_model(&self) {
        let model = self.toolbar.borrow().clone();
        {
            let mut session = self.session.borrow_mut();
            model.apply_to_settings(session.draft_mut());
        }
        self.rebuild_toolbar();
    }

    fn rebuild_toolbar(&self) {
        let Some(shell) = self.shell() else {
            return;
        };
        let model = self.toolbar.borrow().clone();
        let toolbar = shell.toolbar();
        toolbar.set_visible(model.show_toolbar);
        while let Some(child) = toolbar.first_child() {
            toolbar.remove(&child);
        }
        let mut previous: Option<(crate::shell::MenuSlot, u8)> = None;
        for entry in model.renderable_actions() {
            let Some(spec) = shell.registry().spec(&entry.action) else {
                continue;
            };
            let key = (spec.menu, spec.group);
            if previous.is_some_and(|previous| previous != key) {
                toolbar.append(&gtk::Separator::new(gtk::Orientation::Vertical));
            }
            previous = Some(key);
            let detailed = format!("win.{}", entry.action);
            let tooltip = self
                .keymap_ui
                .entry(&entry.action)
                .map(|entry| entry.tooltip())
                .unwrap_or_else(|| spec.label.replace('_', ""));
            let icon = entry
                .icon
                .clone()
                .or_else(|| spec.toolbar_icon.map(str::to_owned))
                .unwrap_or_else(|| "image-missing".to_owned());
            let button = gtk::Button::builder()
                .icon_name(icon.as_str())
                .action_name(detailed)
                .tooltip_text(tooltip)
                .has_frame(false)
                .focus_on_click(false)
                .build();
            button.set_widget_name(&entry.action);
            toolbar.append(&button);
        }
    }

    /// Rebind one action.  The change updates the draft and previews on the
    /// live shell; it is persisted only by Apply.
    pub fn rebind_shortcut(&self, action: &str, accel: &str) -> Result<KeymapChange, KeymapError> {
        let result = self.keymap_ui.rebind(action, accel);
        if result.is_ok() {
            self.rebuild_toolbar();
            self.notify_dialog();
        }
        result
    }

    pub fn clear_shortcut(&self, action: &str) -> Result<KeymapChange, KeymapError> {
        let result = self.keymap_ui.clear(action);
        if result.is_ok() {
            self.rebuild_toolbar();
            self.notify_dialog();
        }
        result
    }

    pub fn reset_shortcut(&self, action: &str) -> Result<KeymapChange, KeymapError> {
        let result = self.keymap_ui.reset(action);
        if result.is_ok() {
            self.rebuild_toolbar();
            self.notify_dialog();
        }
        result
    }

    pub fn reset_all_shortcuts(&self) -> Result<Vec<KeymapChange>, KeymapError> {
        let result = self.keymap_ui.reset_all();
        if result.is_ok() {
            self.rebuild_toolbar();
            self.notify_dialog();
        }
        result
    }

    /// Persist the draft settings (and any pending macro library) and commit
    /// them as the new baseline. Settings and macros have independent atomic
    /// saves. A macro failure leaves the draft library available for retry.
    pub fn apply(&self) -> Result<(), String> {
        let result = {
            let mut session = self.session.borrow_mut();
            session.apply()
        };
        if let Err(error) = result {
            let message = format!("Preferences could not be saved: {error}");
            if let Some(shell) = self.shell() {
                shell.show_status(StatusKind::Error, message.clone());
            }
            self.notify_dialog();
            return Err(message);
        }
        let macro_result = self.commit_macros_on_apply().map_err(|error| {
            format!("Preferences saved. The macro library could not be saved: {error}")
        });
        let settings = self.session.borrow().draft().clone();
        if let Some(shell) = self.shell() {
            shell
                .tabs()
                .set_untitled_language(&settings.editor.default_language);
            let model = ToolbarModel::from_settings(&settings, shell.registry());
            *self.toolbar.borrow_mut() = model;
            self.rebuild_toolbar();
            self.apply_theme_preview(settings.appearance.theme);
            self.apply_view_settings(&settings);
            self.refresh_user_command_menu();
            match &macro_result {
                Ok(()) => shell.show_status(StatusKind::Info, "Preferences applied"),
                Err(message) => shell.show_status(StatusKind::Error, message.clone()),
            }
        }
        self.notify_dialog();
        macro_result
    }

    /// Alias for [`Self::apply`].
    pub fn apply_draft(&self) -> Result<(), String> {
        self.apply()
    }

    /// Revert unapplied draft changes, previews and macro draft edits.
    pub fn cancel(&self) {
        {
            let mut session = self.session.borrow_mut();
            session.cancel();
        }
        self.cancel_macro_draft();
        let settings = self.session.borrow().draft().clone();
        let _ = self.keymap_ui.reload();
        if let Some(shell) = self.shell() {
            let model = ToolbarModel::from_settings(&settings, shell.registry());
            *self.toolbar.borrow_mut() = model;
            self.rebuild_toolbar();
            self.apply_theme_preview(settings.appearance.theme);
            self.apply_view_settings(&settings);
            self.refresh_user_command_menu();
            shell.show_status(StatusKind::Info, "Preferences changes discarded");
        }
        self.notify_dialog();
    }

    /// Alias for [`Self::cancel`].
    pub fn cancel_draft(&self) {
        self.cancel();
    }

    /// Reset all preference drafts to documented defaults without writing to
    /// disk.  The user still has to Apply to persist the reset.
    pub fn reset_defaults(&self) {
        let preserved_toolbar = self
            .toolbar
            .borrow()
            .entries()
            .iter()
            .filter(|entry| !entry.known)
            .map(|entry| entry.action.clone())
            .collect::<Vec<_>>();
        let preserved_shortcuts = self.keymap_ui.preserved_entries();
        {
            let mut session = self.session.borrow_mut();
            let version = session.draft().version;
            session.reset_to_defaults();
            let draft = session.draft_mut();
            draft.version = version;
            for action in preserved_toolbar {
                if !draft.appearance.toolbar_actions.contains(&action) {
                    draft.appearance.toolbar_actions.push(action);
                }
            }
            draft.keyboard.shortcuts.extend(preserved_shortcuts);
        }
        let settings = self.session.borrow().draft().clone();
        let _ = self.keymap_ui.reload();
        if let Some(shell) = self.shell() {
            let model = ToolbarModel::from_settings(&settings, shell.registry());
            *self.toolbar.borrow_mut() = model;
            self.rebuild_toolbar();
            self.apply_theme_preview(settings.appearance.theme);
            self.apply_view_settings(&settings);
            self.refresh_user_command_menu();
            shell.show_status(
                StatusKind::Info,
                "Defaults restored in the draft; Apply to save",
            );
        }
        self.notify_dialog();
    }

    /// Alias for [`Self::reset_defaults`].
    pub fn restore_defaults(&self) {
        self.reset_defaults();
    }

    fn apply_view_settings(&self, settings: &Settings) {
        let Some(shell) = self.shell() else {
            return;
        };
        for tab in shell.tabs().tabs() {
            apply_settings_to_tab(&tab, settings);
        }
        apply_font_provider(&shell, &self.font_provider, settings);
        if let Some(action) = shell
            .actions()
            .lookup_action("syntax-highlighting")
            .filter(|action| action.state_type().as_deref() == Some(glib::VariantTy::BOOLEAN))
        {
            action.change_state(&settings.editor.syntax_highlighting.to_variant());
        }
    }
}

/// Install preferences wiring using the default per-user settings location.
pub fn install(shell: &Rc<Shell>) -> Rc<PreferencesWiring> {
    if let Some(existing) = installed(shell) {
        return existing;
    }
    let loaded = rustpad_settings::config::load_default();
    install_with_loaded(shell, loaded)
}

/// Alias for [`install`].
pub fn install_preferences(shell: &Rc<Shell>) -> Rc<PreferencesWiring> {
    install(shell)
}

/// Alias for [`install`] matching the keymap wiring naming convention.
pub fn install_default(shell: &Rc<Shell>) -> Rc<PreferencesWiring> {
    install(shell)
}

/// Install preferences wiring bound to an explicit settings file path.  The
/// file is loaded read-only; nothing is written until Apply.
pub fn install_with_path(shell: &Rc<Shell>, path: impl Into<PathBuf>) -> Rc<PreferencesWiring> {
    if let Some(existing) = installed(shell) {
        return existing;
    }
    let path = path.into();
    install_with_loaded(shell, load_from_path(&path))
}

/// Install preferences wiring using a caller-supplied settings snapshot.
pub fn install_with_loaded(shell: &Rc<Shell>, loaded: LoadedSettings) -> Rc<PreferencesWiring> {
    if let Some(existing) = installed(shell) {
        return existing;
    }
    let session = Rc::new(RefCell::new(PreferencesSession::from_loaded(loaded)));
    let keymap_store = Rc::new(DraftShortcutStore {
        session: session.clone(),
    });
    let keymap_ui = install_keymap_ui(shell, Some(keymap_store.clone() as Rc<dyn KeymapStore>));
    let model = ToolbarModel::from_settings(session.borrow().draft(), shell.registry());
    let macro_path = session
        .borrow()
        .path()
        .map(|path| path.with_file_name("macros.txt"));
    let command_menu = find_slot_menu(shell, crate::shell::MenuSlot::Tools).map(|tools_menu| {
        let menu = gio::Menu::new();
        tools_menu.append_submenu(Some("_User Commands"), &menu);
        menu
    });
    let custom_theme_path = session
        .borrow()
        .path()
        .map(|path| path.with_file_name("theme.toml"));
    let custom_theme = RefCell::new(custom_theme::CustomThemeRuntime::new(
        shell,
        custom_theme_path,
    ));
    let wiring = Rc::new(PreferencesWiring {
        shell: Rc::downgrade(shell),
        session,
        keymap_ui,
        toolbar: RefCell::new(model),
        dialog: RefCell::new(None),
        font_provider: RefCell::new(None),
        custom_theme,
        macros: Rc::new(RefCell::new(macros::MacroRuntime::load(macro_path))),
        commands: Rc::new(RefCell::new(commands::CommandRuntime::new(command_menu))),
    });
    remember(shell, &wiring);

    // Record supported editor actions through the existing dispatch gate while
    // preserving the shell's large-file viewer guard.
    {
        let weak_shell = Rc::downgrade(shell);
        let weak_wiring = Rc::downgrade(&wiring);
        shell.registry().set_dispatch_gate(Rc::new(move |action| {
            let allowed = weak_shell
                .upgrade()
                .is_none_or(|shell| shell.guard_large_view_action(action));
            if allowed {
                if let Some(wiring) = weak_wiring.upgrade() {
                    wiring.record_macro_action(action);
                }
            }
            allowed
        }));
    }

    ensure_theme_controller(shell);
    install_actions(shell, &wiring);
    install_menus(shell, &wiring);
    hook_cancel_button(shell, &wiring);

    // Connect page-added so new tabs receive view settings and the active
    // style scheme immediately.
    {
        let weak_wiring = Rc::downgrade(&wiring);
        shell
            .tabs()
            .notebook()
            .connect_page_added(move |_, page, _| {
                let (Some(wiring), Some(shell)) = (
                    weak_wiring.upgrade(),
                    weak_wiring.upgrade().and_then(|w| w.shell()),
                ) else {
                    return;
                };
                let _ = &wiring;
                if let Some(tab) = shell.tabs().tab_for_page(page) {
                    let settings = wiring.session.borrow().draft().clone();
                    apply_settings_to_tab(&tab, &settings);
                    if let Some(controller) = shell.theme_controller() {
                        apply_scheme_to_one_tab(&tab, controller.effective());
                    }
                    wiring.register_custom_theme_tab(&tab);
                }
            });
    }

    let settings = wiring.session.borrow().draft().clone();
    shell
        .tabs()
        .set_untitled_language(&settings.editor.default_language);
    if let Some(tab) = shell.current().filter(|tab| {
        shell.tabs().tabs().len() == 1 && tab.is_pristine() && tab.language_override().is_none()
    }) {
        shell.tabs().apply_untitled_language(&tab);
        crate::wiring::core::update_language_state(shell, tab.engine().language());
    }
    wiring.rebuild_toolbar();
    wiring.apply_theme_preview(settings.appearance.theme);
    wiring.apply_view_settings(&settings);
    wiring.refresh_user_command_menu();
    wiring
}

/// Install with a caller-supplied settings value and explicit path.
pub fn install_with_path_and_settings(
    shell: &Rc<Shell>,
    path: impl Into<PathBuf>,
    settings: Settings,
) -> Rc<PreferencesWiring> {
    if let Some(existing) = installed(shell) {
        return existing;
    }
    let mut loaded = load_from_path(&path.into());
    loaded.settings = settings;
    install_with_loaded(shell, loaded)
}

/// Install with a caller-supplied settings value in memory (no file path).
pub fn install_with_settings(shell: &Rc<Shell>, settings: Settings) -> Rc<PreferencesWiring> {
    if let Some(existing) = installed(shell) {
        return existing;
    }
    let mut loaded = LoadedSettings::fresh();
    loaded.settings = settings;
    install_with_loaded(shell, loaded)
}

/// Show the preferences dialog for the wiring installed on a shell.
pub fn show_dialog(wiring: &Rc<PreferencesWiring>) -> Rc<PreferencesDialog> {
    dialog::show_dialog(wiring)
}

/// Show the preferences dialog for the wiring currently installed on `shell`.
pub fn show_dialog_for_shell(shell: &Rc<Shell>) -> Option<Rc<PreferencesDialog>> {
    installed(shell).map(|wiring| show_dialog(&wiring))
}

/// Alias for [`show_dialog_for_shell`].
pub fn open_preferences(shell: &Rc<Shell>) -> Option<Rc<PreferencesDialog>> {
    show_dialog_for_shell(shell)
}

fn ensure_theme_controller(shell: &Rc<Shell>) {
    let controller = if let Some(controller) = shell.theme_controller() {
        controller
    } else {
        let controller = ThemeController::new(&WidgetExt::display(shell.window()));
        shell.set_theme_controller(controller.clone());
        controller
    };
    let weak = Rc::downgrade(shell);
    controller.set_listener(Rc::new(move |effective| {
        if let Some(shell) = weak.upgrade() {
            apply_scheme_to_tabs(&shell, effective);
            // Re-install an active custom theme after any built-in mode change.
            if let Some(wiring) = installed(&shell) {
                wiring.custom_theme_reapply();
            }
        }
    }));
}

fn theme_mode_from_settings(theme: SettingsTheme) -> ThemeMode {
    match theme {
        SettingsTheme::Light => ThemeMode::Light,
        SettingsTheme::Dark => ThemeMode::Dark,
        SettingsTheme::FollowSystem => ThemeMode::FollowSystem,
    }
}

fn settings_theme_from_mode(mode: ThemeMode) -> SettingsTheme {
    match mode {
        ThemeMode::Light => SettingsTheme::Light,
        ThemeMode::Dark => SettingsTheme::Dark,
        ThemeMode::FollowSystem => SettingsTheme::FollowSystem,
    }
}

fn apply_scheme_to_tabs(shell: &Shell, mode: ThemeMode) {
    for tab in shell.tabs().tabs() {
        apply_scheme_to_one_tab(&tab, mode);
    }
}

fn apply_scheme_to_one_tab(tab: &crate::shell::Tab, mode: ThemeMode) {
    if !tab.has_editor_document() {
        return;
    }
    if let Some(scheme) = style_scheme_for_mode(mode) {
        tab.engine().buffer().set_style_scheme(Some(&scheme));
    }
}

fn apply_settings_to_tab(tab: &crate::shell::Tab, settings: &Settings) {
    if !tab.has_editor_document() {
        return;
    }
    let editor = &settings.editor;
    let engine = tab.engine();
    let buffer = engine.buffer();
    buffer.set_highlight_syntax(editor.syntax_highlighting);
    rustpad_editor::markers::set_bracket_matching(buffer, editor.bracket_matching);
    apply_settings_to_view(engine.view(), editor);
    if let Some(workspace) = tab.split_workspace() {
        for pane in workspace.panes() {
            apply_settings_to_view(pane.view(), editor);
        }
    }
}

fn apply_settings_to_view(view: &sourceview5::View, editor: &EditorSettings) {
    let smart_home_end = if editor.smart_home {
        sourceview5::SmartHomeEndType::Before
    } else {
        sourceview5::SmartHomeEndType::Disabled
    };
    view.set_show_line_numbers(editor.show_line_numbers);
    rustpad_editor::display::set_wrap(view, editor.word_wrap);
    view.set_tab_width(editor.tab_size.min(u16::MAX as usize) as u32);
    view.set_insert_spaces_instead_of_tabs(editor.insert_spaces);
    view.set_auto_indent(editor.auto_indent);
    view.set_smart_home_end(smart_home_end);
    view.set_highlight_current_line(editor.highlight_current_line);
    rustpad_editor::markers::set_whitespace_visible(view, editor.show_whitespace);
    view.add_css_class("rustpad-editor-font");
}

fn css_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' | '\r' => out.push(' '),
            other => out.push(other),
        }
    }
    out
}

fn apply_font_provider(
    shell: &Shell,
    slot: &RefCell<Option<gtk::CssProvider>>,
    settings: &Settings,
) {
    let family = css_escape(&settings.appearance.font_family);
    let size = settings.appearance.font_size.clamp(6, 72);
    let css = format!(
        "textview.rustpad-editor-font {{ font-family: \"{family}\"; font-size: {size}pt; }}"
    );
    let provider = gtk::CssProvider::new();
    provider.load_from_data(&css);
    let display = WidgetExt::display(shell.window());
    let old = slot.borrow_mut().replace(provider.clone());
    gtk::style_context_add_provider_for_display(
        &display,
        provider.upcast_ref::<gtk::StyleProvider>(),
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
    );
    if let Some(old) = old {
        gtk::style_context_remove_provider_for_display(
            &display,
            old.upcast_ref::<gtk::StyleProvider>(),
        );
    }
}

fn find_slot_menu(shell: &Shell, slot: crate::shell::MenuSlot) -> Option<gio::Menu> {
    let model = shell.menu_model();
    let wanted = slot.label();
    let bare = wanted.trim_start_matches('_');
    for index in 0..model.n_items() {
        let matches = model
            .item_attribute_value(index, "label", None)
            .and_then(|value| value.str().map(str::to_owned))
            .is_some_and(|label| label == wanted || label.trim_start_matches('_') == bare);
        if matches {
            return model
                .item_link(index, "submenu")
                .and_then(|link| link.downcast::<gio::Menu>().ok());
        }
    }
    None
}

fn add_direct_action(shell: &Rc<Shell>, name: &'static str, run: impl Fn(&Rc<Shell>) + 'static) {
    if shell.actions().lookup_action(name).is_some() {
        return;
    }
    let action = gio::SimpleAction::new(name, None);
    let weak = Rc::downgrade(shell);
    action.connect_activate(move |_, _| {
        if let Some(shell) = weak.upgrade() {
            run(&shell);
        }
    });
    shell.actions().add_action(&action);
}

fn add_string_direct_action(
    shell: &Rc<Shell>,
    name: &'static str,
    run: impl Fn(&Rc<Shell>, &str) + 'static,
) {
    if shell.actions().lookup_action(name).is_some() {
        return;
    }
    let action = gio::SimpleAction::new(name, Some(glib::VariantTy::STRING));
    let weak = Rc::downgrade(shell);
    action.connect_activate(move |_, parameter| {
        let Some(shell) = weak.upgrade() else {
            return;
        };
        let target = parameter
            .and_then(|value| value.get::<String>())
            .unwrap_or_default();
        run(&shell, &target);
    });
    shell.actions().add_action(&action);
}

fn wiring_for_action(shell: &Rc<Shell>) -> Option<Rc<PreferencesWiring>> {
    installed(shell)
}

fn install_actions(shell: &Rc<Shell>, wiring: &Rc<PreferencesWiring>) {
    let weak_wiring = Rc::downgrade(wiring);
    // The registry supplies the shortcut and menu. Replace its placeholder
    // with the window-wide dialog action.
    shell.actions().remove_action(PREFERENCES_ACTION);
    add_direct_action(shell, PREFERENCES_ACTION, move |shell| {
        if let Some(wiring) = weak_wiring.upgrade() {
            let _ = shell;
            wiring.open_dialog();
        }
    });
    let weak_wiring = Rc::downgrade(wiring);
    add_direct_action(shell, "show-preferences", move |_shell| {
        if let Some(wiring) = weak_wiring.upgrade() {
            wiring.open_dialog();
        }
    });
    let weak_wiring = Rc::downgrade(wiring);
    add_direct_action(shell, "open-preferences", move |_shell| {
        if let Some(wiring) = weak_wiring.upgrade() {
            wiring.open_dialog();
        }
    });

    // Register each explicit user-command action alias separately.
    {
        let weak_wiring = Rc::downgrade(wiring);
        add_string_direct_action(shell, USER_COMMAND_ACTION, move |shell, id| {
            let wiring = weak_wiring.upgrade().or_else(|| wiring_for_action(shell));
            if let Some(wiring) = wiring {
                let _ = wiring.start_user_command(id);
            }
        });
    }
    {
        let weak_wiring = Rc::downgrade(wiring);
        add_string_direct_action(shell, "run-user-command", move |shell, id| {
            let wiring = weak_wiring.upgrade().or_else(|| wiring_for_action(shell));
            if let Some(wiring) = wiring {
                let _ = wiring.start_user_command(id);
            }
        });
    }
    {
        let weak_wiring = Rc::downgrade(wiring);
        add_string_direct_action(shell, "external-command", move |shell, id| {
            let wiring = weak_wiring.upgrade().or_else(|| wiring_for_action(shell));
            if let Some(wiring) = wiring {
                let _ = wiring.start_user_command(id);
            }
        });
    }
    let weak_wiring = Rc::downgrade(wiring);
    add_direct_action(shell, CANCEL_USER_COMMAND_ACTION, move |shell| {
        if let Some(wiring) = weak_wiring.upgrade() {
            let count = wiring.cancel_user_commands();
            if count == 0 {
                shell.show_status(StatusKind::Info, "No running user command to cancel");
            } else {
                shell.show_status(
                    StatusKind::Info,
                    format!("Cancelling {count} running user command(s)"),
                );
            }
        }
    });

    for action in [MACRO_RECORD_ACTION, "macro-toggle-recording"] {
        let weak_wiring = Rc::downgrade(wiring);
        add_direct_action(shell, action, move |shell| {
            let Some(wiring) = weak_wiring.upgrade() else {
                return;
            };
            let result = wiring.toggle_macro_recording().and_then(|recorded| {
                recorded
                    .as_ref()
                    .map_or(Ok(()), |macro_| wiring.save_recorded_macro_now(macro_))
            });
            if let Err(error) = result {
                shell.show_status(StatusKind::Error, format!("Macro: {error}"));
            }
        });
    }
    let weak_wiring = Rc::downgrade(wiring);
    add_direct_action(shell, MACRO_REPLAY_ACTION, move |shell| {
        let Some(wiring) = weak_wiring.upgrade() else {
            return;
        };
        if let Some(tab) = shell.current() {
            if !tab.has_editor_document() {
                shell.refuse_large_view_command("Macro Replay");
                return;
            }
        }
        let Some(name) = wiring.last_macro_name() else {
            shell.show_status(StatusKind::Error, "No macro is saved");
            return;
        };
        if let Err(error) = wiring.start_macro_replay(&name, 1) {
            shell.show_status(StatusKind::Error, format!("Macro: {error}"));
        }
    });
    {
        let weak_wiring = Rc::downgrade(wiring);
        add_string_direct_action(shell, "macro-run", move |shell, name| {
            let Some(wiring) = weak_wiring.upgrade() else {
                return;
            };
            if shell
                .current()
                .is_some_and(|tab| !tab.has_editor_document())
            {
                shell.refuse_large_view_command("Macro Replay");
                return;
            }
            if let Err(error) = wiring.start_macro_replay(name, 1) {
                shell.show_status(StatusKind::Error, format!("Macro: {error}"));
            }
        });
    }
    {
        let weak_wiring = Rc::downgrade(wiring);
        add_string_direct_action(shell, "macro-replay-name", move |shell, name| {
            let Some(wiring) = weak_wiring.upgrade() else {
                return;
            };
            if shell
                .current()
                .is_some_and(|tab| !tab.has_editor_document())
            {
                shell.refuse_large_view_command("Macro Replay");
                return;
            }
            if let Err(error) = wiring.start_macro_replay(name, 1) {
                shell.show_status(StatusKind::Error, format!("Macro: {error}"));
            }
        });
    }
    let weak_wiring = Rc::downgrade(wiring);
    add_direct_action(shell, MACRO_CANCEL_ACTION, move |shell| {
        if let Some(wiring) = weak_wiring.upgrade() {
            if wiring.cancel_macro() {
                shell.show_status(StatusKind::Info, "Macro cancelled");
            } else {
                shell.show_status(StatusKind::Info, "No macro is running");
            }
        }
    });
}

fn install_menus(shell: &Rc<Shell>, wiring: &Rc<PreferencesWiring>) {
    if let Some(tools_menu) = find_slot_menu(shell, crate::shell::MenuSlot::Tools) {
        let macros = gio::Menu::new();
        macros.append(Some("_Record / Stop Macro"), Some("win.macro-record"));
        macros.append(Some("_Replay Last Macro"), Some("win.macro-replay"));
        macros.append(
            Some("Cancel Macro Recording/Replay"),
            Some("win.macro-cancel"),
        );
        tools_menu.append_submenu(Some("_Macros"), &macros);
    }
    let _ = wiring;
}

fn hook_cancel_button(shell: &Rc<Shell>, wiring: &Rc<PreferencesWiring>) {
    if let Some(ui) = shell.jobs_ui() {
        let weak = Rc::downgrade(wiring);
        ui.cancel_button().connect_clicked(move |_| {
            if let Some(wiring) = weak.upgrade() {
                wiring.cancel_user_commands();
                wiring.cancel_macro_replay();
            }
        });
    }
}

// Re-exported helpers for callers that want to drive the same live paths.
/// Map a settings theme to the GTK theme controller mode.
pub fn theme_mode(theme: SettingsTheme) -> ThemeMode {
    theme_mode_from_settings(theme)
}

/// Map a GTK theme controller mode back to the settings theme enum.
pub fn settings_theme(mode: ThemeMode) -> SettingsTheme {
    settings_theme_from_mode(mode)
}

/// Apply a keymap preview to the live shell without persisting it.
pub fn preview_keymap(shell: &Shell, keymap: &Keymap) {
    apply_keymap_to_shell(shell, keymap);
}

/// Default toolbar action names exported for the editor/tests.
pub fn default_toolbar() -> Vec<String> {
    default_toolbar_actions()
}

/// Read-only helper returning `true` when `settings` is the documented default
/// toolbar list.
pub fn is_default_toolbar(actions: &[String]) -> bool {
    actions == default_toolbar_actions()
}

/// Convenience alias used by the dialog to construct a settings command.
pub fn user_command(
    id: impl Into<String>,
    label: impl Into<String>,
    program: impl Into<String>,
    args: Vec<String>,
    timeout_ms: u64,
    max_output_bytes: u64,
) -> SettingsUserCommand {
    SettingsUserCommand {
        id: id.into(),
        label: label.into(),
        program: program.into(),
        args,
        timeout_ms,
        max_output_bytes,
    }
}
