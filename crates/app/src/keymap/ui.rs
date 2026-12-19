//! Live GTK integration for custom keyboard shortcuts.
//!
//! The registry (`CommandRegistry`) supplies the immutable default command
//! set. `KeymapUi` applies the current override model to the real shell:
//!
//! * the window's `GtkShortcutController` is updated in place (foreign
//!   shortcuts added by other wiring, such as syntax highlighting, are kept);
//! * old chords of explicitly cleared or rebound native text-view actions are
//!   guarded in a capture-phase window key controller, only while a normal
//!   editor view has focus, so GtkTextView and Smart Newline cannot keep
//!   acting on a chord the keymap no longer assigns to them;
//! * menu accelerator labels are refreshed while preserving dynamic submenus
//!   such as View > Language and the panel menu;
//! * toolbar tooltips and the status area show the same effective bindings.
//!
//! The shortcuts panel and dialog let the user inspect every action, type or
//! record a new shortcut, clear it, or restore one/all defaults. Rejections
//! (conflicts and desktop-reserved combinations) never change the model or the
//! settings store and are reported both in the panel and the shell status bar.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::{Rc, Weak};

use gtk::gdk;
use gtk::gio;
use gtk::glib;
use gtk::glib::variant::ToVariant;
use gtk::prelude::*;

use crate::ports::StatusKind;
use crate::shell::Shell;

use super::model::{
    parse_accelerator, ActionEntry, Keymap, KeymapChange, KeymapError, KeymapNotice,
};
use super::store::KeymapStore;

/// Install the shortcut model on `shell`, loading overrides from `store` when
/// supplied, and apply them immediately to shortcuts, menus and tooltips.
pub fn install(shell: &Rc<Shell>, store: Option<Rc<dyn KeymapStore>>) -> Rc<KeymapUi> {
    KeymapUi::new(shell, store)
}

/// Install with defaults only; useful for tests and fresh profiles.
pub fn install_default(shell: &Rc<Shell>) -> Rc<KeymapUi> {
    install(shell, None)
}

/// Live controller binding a [`Keymap`] to one shell window.
pub struct KeymapUi {
    shell: Weak<Shell>,
    keymap: RefCell<Keymap>,
    store: Option<Rc<dyn KeymapStore>>,
}

impl KeymapUi {
    pub fn new(shell: &Rc<Shell>, store: Option<Rc<dyn KeymapStore>>) -> Rc<Self> {
        let mut keymap = Keymap::from_registry(shell.registry());
        if let Some(store) = &store {
            // A broken profile leaves the defaults active and reports why.
            let _ = keymap.load_from(&**store);
        }
        let notices = keymap.notices().to_vec();
        let ui = Rc::new(Self {
            shell: Rc::downgrade(shell),
            keymap: RefCell::new(keymap),
            store,
        });
        ui.apply();
        if !notices.is_empty() {
            shell.show_status(StatusKind::Error, notices_text(&notices));
        }
        ui
    }

    pub fn shell(&self) -> Option<Rc<Shell>> {
        self.shell.upgrade()
    }

    pub fn snapshot(&self) -> Keymap {
        self.keymap.borrow().clone()
    }

    pub fn entries(&self) -> Vec<ActionEntry> {
        self.keymap.borrow().entries()
    }

    pub fn entry(&self, action: &str) -> Option<ActionEntry> {
        self.keymap.borrow().entry(action)
    }

    pub fn binding(&self, action: &str) -> Option<String> {
        self.keymap.borrow().binding(action)
    }

    pub fn notices(&self) -> Vec<KeymapNotice> {
        self.keymap.borrow().notices().to_vec()
    }

    pub fn preserved_entries(&self) -> BTreeMap<String, String> {
        self.keymap.borrow().preserved_entries().clone()
    }

    /// Show a temporary keymap in the shell without changing the committed
    /// model or the settings store. Call [`Self::revert_preview`] to restore
    /// the committed shortcuts (preferences previews are reversible).
    pub fn preview(&self, preview: &Keymap) {
        if let Some(shell) = self.shell.upgrade() {
            apply_to_shell(&shell, preview);
        }
    }

    pub fn revert_preview(&self) {
        self.apply();
    }

    /// Re-read the settings store, keeping defaults usable on failure.
    pub fn reload(&self) -> Result<(), KeymapError> {
        let mut next = match self.shell.upgrade() {
            Some(shell) => Keymap::from_registry(shell.registry()),
            None => Keymap::from_registry(&crate::shell::CommandRegistry::with_builtin()),
        };
        if let Some(store) = &self.store {
            // The notice list is refreshed; keep defaults if reading fails.
            let _ = next.load_from(&**store);
        }
        let notices = next.notices().to_vec();
        *self.keymap.borrow_mut() = next;
        self.apply();
        if let Some(shell) = self.shell.upgrade() {
            if notices.is_empty() {
                shell.show_status(StatusKind::Info, "Shortcuts reloaded");
            } else {
                shell.show_status(StatusKind::Error, notices_text(&notices));
            }
        }
        Ok(())
    }

    pub fn rebind(&self, action: &str, accel: &str) -> Result<KeymapChange, KeymapError> {
        let label = action.to_owned();
        self.mutate(
            move |keymap| keymap.rebind(&label, accel),
            |change| {
                format!(
                    "Shortcut for {}: {}",
                    change.label,
                    change
                        .current
                        .as_deref()
                        .map(crate::shell::display_accel)
                        .unwrap_or_else(|| "not set".to_owned())
                )
            },
        )
    }

    pub fn clear(&self, action: &str) -> Result<KeymapChange, KeymapError> {
        let action = action.to_owned();
        self.mutate(
            move |keymap| keymap.clear(&action),
            |change| format!("Cleared shortcut for {}", change.label),
        )
    }

    pub fn reset(&self, action: &str) -> Result<KeymapChange, KeymapError> {
        let action = action.to_owned();
        self.mutate(
            move |keymap| keymap.reset(&action),
            |change| {
                format!(
                    "Restored default shortcut for {}: {}",
                    change.label,
                    change
                        .current
                        .as_deref()
                        .map(crate::shell::display_accel)
                        .unwrap_or_else(|| "not set".to_owned())
                )
            },
        )
    }

    pub fn reset_all(&self) -> Result<Vec<KeymapChange>, KeymapError> {
        let mut next = self.keymap.borrow().clone();
        let changes = next.reset_all();
        if let Some(store) = &self.store {
            if let Err(error) = next.save_to(&**store) {
                let error = KeymapError::Storage(error.to_string());
                self.report_error(&error);
                return Err(error);
            }
        }
        *self.keymap.borrow_mut() = next;
        self.apply();
        if let Some(shell) = self.shell.upgrade() {
            shell.show_status(StatusKind::Info, "Restored default keyboard shortcuts");
        }
        Ok(changes)
    }

    fn mutate(
        &self,
        run: impl FnOnce(&mut Keymap) -> Result<KeymapChange, KeymapError>,
        success: impl FnOnce(&KeymapChange) -> String,
    ) -> Result<KeymapChange, KeymapError> {
        let mut next = self.keymap.borrow().clone();
        let change = match run(&mut next) {
            Ok(change) => change,
            Err(error) => {
                self.report_error(&error);
                return Err(error);
            }
        };
        if let Some(store) = &self.store {
            // Save before committing so a write failure leaves the visible
            // shortcuts exactly as they were and the edit can be retried.
            if let Err(error) = next.save_to(&**store) {
                let error = KeymapError::Storage(error.to_string());
                self.report_error(&error);
                return Err(error);
            }
        }
        *self.keymap.borrow_mut() = next;
        self.apply();
        if let Some(shell) = self.shell.upgrade() {
            shell.show_status(StatusKind::Info, success(&change));
        }
        Ok(change)
    }

    fn report_error(&self, error: &KeymapError) {
        if let Some(shell) = self.shell.upgrade() {
            shell.show_status(StatusKind::Error, format!("Keyboard shortcut: {error}"));
        }
    }

    fn apply(&self) {
        if let Some(shell) = self.shell.upgrade() {
            apply_to_shell(&shell, &self.keymap.borrow());
        }
    }
}

fn notices_text(notices: &[KeymapNotice]) -> String {
    format!(
        "Keyboard shortcuts: {}",
        notices
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(" · ")
    )
}

/// Apply a keymap to the real shell controls.
pub fn apply_to_shell(shell: &Shell, keymap: &Keymap) {
    apply_shortcuts(shell, keymap);
    apply_native_key_capture(shell, keymap);
    refresh_menu(shell, keymap);
    refresh_toolbar(shell, keymap);
}

/// State for the early window-level guard over changed native text bindings.
#[derive(Clone, Debug, Default)]
struct NativeCaptureState {
    /// Old native chords without a new owner in the shell shortcut controller.
    unassigned: BTreeSet<String>,
    smart_newline_changed: bool,
}

thread_local! {
    /// One guard state per live shell window. The controller is installed once
    /// and updated in place for previews, reloads and resets.
    static NATIVE_KEY_CAPTURES: RefCell<HashMap<usize, Rc<RefCell<NativeCaptureState>>>> =
        RefCell::new(HashMap::new());
}

fn native_capture_state(keymap: &Keymap) -> NativeCaptureState {
    let entries = keymap.entries();
    let mut state = NativeCaptureState::default();
    for entry in &entries {
        if !entry.default_native || !entry.modified {
            continue;
        }
        if entry.action == "smart-newline" {
            // Return can still insert a plain newline when it has no new owner.
            state.smart_newline_changed = true;
            continue;
        }
        let Some(old) = entry.default_accelerator.as_deref() else {
            continue;
        };
        if entry.accelerator.as_deref() == Some(old) {
            continue;
        }
        // Mirror apply_shortcuts: default native bindings stay owned by GTK,
        // while every other enabled binding is registered on the shell
        // shortcut controller and consumes its chord on the way to the view.
        let owned_by_shell = entries.iter().any(|candidate| {
            candidate.accelerator.as_deref() == Some(old)
                && !(candidate.default_native && !candidate.modified)
        });
        if !owned_by_shell {
            state.unassigned.insert(old.to_owned());
        }
    }
    state
}

fn apply_native_key_capture(shell: &Shell, keymap: &Keymap) {
    let window = shell.window();
    let key = window.as_ptr() as usize;
    let next = native_capture_state(keymap);
    let installed = NATIVE_KEY_CAPTURES.with(|captures| {
        let mut captures = captures.borrow_mut();
        if let Some(state) = captures.get(&key) {
            *state.borrow_mut() = next;
            return None;
        }
        let state = Rc::new(RefCell::new(next));
        captures.insert(key, state.clone());
        Some(state)
    });
    let Some(state) = installed else {
        return;
    };

    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let window_weak = window.downgrade();
    keys.connect_key_pressed(move |_, keyval, _, modifiers| {
        let Some(window) = window_weak.upgrade() else {
            return glib::Propagation::Proceed;
        };
        let state = state.borrow();
        changed_native_key(&window, &state, keyval, modifiers)
    });
    window.add_controller(keys);
    window.connect_destroy(move |_| {
        NATIVE_KEY_CAPTURES.with(|captures| {
            captures.borrow_mut().remove(&key);
        });
    });
}

fn editor_view_has_focus(window: &gtk::Window) -> bool {
    let Some(widget) = gtk::prelude::GtkWindowExt::focus(window) else {
        return false;
    };
    if widget.downcast_ref::<sourceview5::View>().is_some() {
        return true;
    }
    let mut parent = widget.parent();
    while let Some(current) = parent {
        if current.downcast_ref::<sourceview5::View>().is_some() {
            return true;
        }
        parent = current.parent();
    }
    false
}

pub(crate) fn uses_default_smart_newline(window: &gtk::Window) -> bool {
    let key = window.as_ptr() as usize;
    NATIVE_KEY_CAPTURES.with(|captures| {
        captures
            .borrow()
            .get(&key)
            .is_none_or(|state| !state.borrow().smart_newline_changed)
    })
}

fn changed_native_key(
    window: &gtk::Window,
    state: &NativeCaptureState,
    keyval: gdk::Key,
    modifiers: gdk::ModifierType,
) -> glib::Propagation {
    if state.unassigned.is_empty() || !editor_view_has_focus(window) {
        return glib::Propagation::Proceed;
    }
    let Some(accel) = accelerator_from_key_event(keyval, modifiers) else {
        return glib::Propagation::Proceed;
    };
    if state.unassigned.contains(&accel) {
        glib::Propagation::Stop
    } else {
        glib::Propagation::Proceed
    }
}

#[cfg(test)]
pub(super) fn capture_key_for_shell(
    shell: &Shell,
    keyval: gdk::Key,
    modifiers: gdk::ModifierType,
) -> glib::Propagation {
    let key = shell.window().as_ptr() as usize;
    let state = NATIVE_KEY_CAPTURES.with(|captures| captures.borrow().get(&key).cloned());
    match state {
        Some(state) => changed_native_key(shell.window(), &state.borrow(), keyval, modifiers),
        None => glib::Propagation::Proceed,
    }
}

fn apply_shortcuts(shell: &Shell, keymap: &Keymap) {
    let controller = shell.shortcuts();
    let mut remove = Vec::new();
    for index in 0..controller.n_items() {
        let Some(item) = controller.item(index) else {
            continue;
        };
        let Ok(shortcut) = item.downcast::<gtk::Shortcut>() else {
            continue;
        };
        let managed = shortcut
            .action()
            .and_then(|action| action.downcast::<gtk::NamedAction>().ok())
            .and_then(|named| {
                let name = named.action_name().to_string();
                name.strip_prefix("win.").map(str::to_owned)
            })
            .is_some_and(|action| keymap.contains(&action));
        if managed {
            remove.push(shortcut);
        }
    }
    for shortcut in remove {
        controller.remove_shortcut(&shortcut);
    }

    for entry in keymap.entries() {
        let Some(accel) = entry.accelerator else {
            continue;
        };
        // Native defaults stay owned by GtkTextView. Once customised, the new
        // binding is registered by the shell as an ordinary command shortcut;
        // the window capture guard suppresses the old native chord.
        if entry.default_native && !entry.modified {
            continue;
        }
        if let Some(trigger) = shortcut_trigger(&accel) {
            controller.add_shortcut(gtk::Shortcut::new(
                Some(trigger),
                Some(gtk::NamedAction::new(&format!("win.{}", entry.action))),
            ));
        }
    }
}

fn shortcut_trigger(accel: &str) -> Option<gtk::ShortcutTrigger> {
    crate::shell::window::shortcut_trigger(accel)
}

fn refresh_toolbar(shell: &Shell, keymap: &Keymap) {
    let root: &gtk::Widget = shell.toolbar().upcast_ref();
    walk_widgets(root, &mut |widget| {
        let Some(button) = widget.downcast_ref::<gtk::Button>() else {
            return;
        };
        let Some(action_name) = button.action_name() else {
            return;
        };
        let action_name = action_name.to_string();
        let Some(action) = action_name.strip_prefix("win.") else {
            return;
        };
        if let Some(entry) = keymap.entry(action) {
            button.set_tooltip_text(Some(&entry.tooltip()));
        }
    });
}

fn walk_widgets(widget: &gtk::Widget, visit: &mut impl FnMut(&gtk::Widget)) {
    visit(widget);
    let mut child = widget.first_child();
    while let Some(current) = child {
        child = current.next_sibling();
        walk_widgets(&current, visit);
    }
}

// ---------------------------------------------------------------------------
// Menu refresh preserving dynamic submenus (Language, Panels, Theme, ...)
// ---------------------------------------------------------------------------

const EXTRA_MENU_ATTRIBUTES: [&str; 5] = ["role", "icon", "text-direction", "verb-icon", "n-cols"];

enum MenuEntrySpec {
    Entry {
        label: Option<String>,
        action: Option<String>,
        target: Option<glib::Variant>,
        accel: Option<String>,
        extras: Vec<(String, glib::Variant)>,
    },
    Submenu {
        label: Option<String>,
        child: MenuSpec,
        original: Option<gio::Menu>,
    },
    Section {
        label: Option<String>,
        child: MenuSpec,
        original: Option<gio::Menu>,
    },
}

struct MenuSpec {
    entries: Vec<MenuEntrySpec>,
}

fn refresh_menu(shell: &Shell, keymap: &Keymap) {
    let model = shell.menu_model();
    let spec = read_menu(model.upcast_ref::<gio::MenuModel>(), keymap);
    write_menu(model, &spec);
}

fn read_menu(model: &gio::MenuModel, keymap: &Keymap) -> MenuSpec {
    let mut entries = Vec::new();
    for index in 0..model.n_items() {
        let label = model
            .item_attribute_value(index, "label", None)
            .and_then(|value| value.str().map(str::to_owned));
        if let Some(link) = model.item_link(index, "section") {
            let original = link.clone().downcast::<gio::Menu>().ok();
            let child = match &original {
                Some(menu) => read_menu(menu.upcast_ref::<gio::MenuModel>(), keymap),
                None => read_menu(&link, keymap),
            };
            entries.push(MenuEntrySpec::Section {
                label,
                child,
                original,
            });
            continue;
        }
        if let Some(link) = model.item_link(index, "submenu") {
            let original = link.clone().downcast::<gio::Menu>().ok();
            let child = match &original {
                Some(menu) => read_menu(menu.upcast_ref::<gio::MenuModel>(), keymap),
                None => read_menu(&link, keymap),
            };
            entries.push(MenuEntrySpec::Submenu {
                label,
                child,
                original,
            });
            continue;
        }
        let action = model
            .item_attribute_value(index, "action", None)
            .and_then(|value| value.str().map(str::to_owned));
        let target = model.item_attribute_value(index, "target", None);
        let mut accel = model
            .item_attribute_value(index, "accel", None)
            .and_then(|value| value.str().map(str::to_owned));
        if let Some(action_name) = &action {
            if let Some(action) = action_name.strip_prefix("win.") {
                if let Some(entry) = keymap.entry(action) {
                    accel = entry
                        .accelerator
                        .as_deref()
                        .and_then(super::model::gtk_accelerator);
                }
            }
        }
        let mut extras = Vec::new();
        for attribute in EXTRA_MENU_ATTRIBUTES {
            if let Some(value) = model.item_attribute_value(index, attribute, None) {
                extras.push((attribute.to_owned(), value));
            }
        }
        entries.push(MenuEntrySpec::Entry {
            label,
            action,
            target,
            accel,
            extras,
        });
    }
    MenuSpec { entries }
}

fn write_menu(target: &gio::Menu, spec: &MenuSpec) {
    target.remove_all();
    for entry in &spec.entries {
        match entry {
            MenuEntrySpec::Entry {
                label,
                action,
                target: target_value,
                accel,
                extras,
            } => {
                let item = gio::MenuItem::new(label.as_deref(), action.as_deref());
                if let Some(value) = target_value {
                    item.set_attribute_value("target", Some(value));
                }
                if let Some(accel) = accel {
                    item.set_attribute_value("accel", Some(&accel.as_str().to_variant()));
                }
                for (attribute, value) in extras {
                    item.set_attribute_value(attribute, Some(value));
                }
                target.append_item(&item);
            }
            MenuEntrySpec::Submenu {
                label,
                child,
                original,
            } => match original {
                Some(menu) => {
                    write_menu(menu, child);
                    target.append_submenu(label.as_deref(), menu);
                }
                None => {
                    let menu = gio::Menu::new();
                    write_menu(&menu, child);
                    target.append_submenu(label.as_deref(), &menu);
                }
            },
            MenuEntrySpec::Section {
                label,
                child,
                original,
            } => match original {
                Some(menu) => {
                    write_menu(menu, child);
                    target.append_section(label.as_deref(), menu);
                }
                None => {
                    let menu = gio::Menu::new();
                    write_menu(&menu, child);
                    target.append_section(label.as_deref(), &menu);
                }
            },
        }
    }
}

// ---------------------------------------------------------------------------
// Key event -> accelerator conversion
// ---------------------------------------------------------------------------

/// Convert a GTK key press into a canonical accelerator. Returns `None` for
/// modifier-only keys or keys without a usable GDK name.
pub fn accelerator_from_key_event(keyval: gdk::Key, state: gdk::ModifierType) -> Option<String> {
    let key = key_name(keyval)?;
    let mut raw = String::new();
    if state.contains(gdk::ModifierType::CONTROL_MASK) {
        raw.push_str("<Control>");
    }
    if state.contains(gdk::ModifierType::SHIFT_MASK) {
        raw.push_str("<Shift>");
    }
    if state.contains(gdk::ModifierType::ALT_MASK) {
        raw.push_str("<Alt>");
    }
    if state.contains(gdk::ModifierType::SUPER_MASK) {
        raw.push_str("<Super>");
    }
    raw.push_str(&key);
    parse_accelerator(&raw)
}

fn key_name(keyval: gdk::Key) -> Option<String> {
    if let Some(name) = keyval.name() {
        let key = match name.as_str() {
            "ISO_Enter" => "Return",
            "Prior" => "Page_Up",
            "Next" => "Page_Down",
            "KP_Prior" => "KP_Page_Up",
            "KP_Next" => "KP_Page_Down",
            name => name,
        };
        let key = key.to_lowercase();
        if super::model::gdk_key_name(&key).is_some() {
            return Some(key);
        }
    }
    let ch = keyval.to_unicode()?;
    (!ch.is_control()).then(|| ch.to_lowercase().to_string())
}

// ---------------------------------------------------------------------------
// Shortcuts panel / dialog
// ---------------------------------------------------------------------------

/// Embeddable keyboard-shortcuts editor used by preferences and the standalone
/// dialog. It lists every action with its effective and default shortcuts and
/// offers bind, record, clear, reset and reset-all controls.
pub struct ShortcutsPanel {
    root: gtk::Box,
    list: gtk::ListBox,
    entry: gtk::Entry,
    message: gtk::Label,
    actions: RefCell<Vec<String>>,
    selected: RefCell<Option<String>>,
    ui: Rc<KeymapUi>,
}

impl ShortcutsPanel {
    pub fn new(ui: Rc<KeymapUi>) -> Rc<Self> {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
        root.set_margin_top(10);
        root.set_margin_bottom(10);
        root.set_margin_start(10);
        root.set_margin_end(10);

        let heading = gtk::Label::new(Some("Keyboard Shortcuts"));
        heading.set_xalign(0.0);
        heading.add_css_class("rustpad-tool-heading");
        root.append(&heading);

        let hint = gtk::Label::new(Some(
            "Select an action, type a shortcut (for example Ctrl+Shift+S) or record one, then Bind. Conflict and desktop-reserved keys are rejected visibly.",
        ));
        hint.set_xalign(0.0);
        hint.set_wrap(true);
        root.append(&hint);

        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::Single);
        list.set_activate_on_single_click(false);
        let scrolled = gtk::ScrolledWindow::new();
        scrolled.set_hexpand(true);
        scrolled.set_vexpand(true);
        scrolled.set_min_content_height(280);
        scrolled.set_child(Some(&list));
        root.append(&scrolled);

        let controls = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let entry = gtk::Entry::new();
        entry.set_hexpand(true);
        entry.set_placeholder_text(Some("Ctrl+Shift+S"));
        entry.set_tooltip_text(Some("Type a shortcut such as Ctrl+Shift+S or F3"));
        controls.append(&entry);

        let bind_button = gtk::Button::with_label("Bind");
        bind_button.set_tooltip_text(Some(
            "Assign the shortcut in the field to the selected action",
        ));
        controls.append(&bind_button);
        let record_button = gtk::Button::with_label("Record…");
        record_button.set_tooltip_text(Some("Capture the next key combination as the shortcut"));
        controls.append(&record_button);
        let clear_button = gtk::Button::with_label("Clear");
        clear_button.set_tooltip_text(Some("Remove the selected action's shortcut"));
        controls.append(&clear_button);
        let reset_button = gtk::Button::with_label("Reset");
        reset_button.set_tooltip_text(Some("Restore the selected action's default shortcut"));
        controls.append(&reset_button);
        let reset_all_button = gtk::Button::with_label("Reset All");
        reset_all_button.set_tooltip_text(Some("Restore every built-in shortcut"));
        controls.append(&reset_all_button);
        root.append(&controls);

        let message = gtk::Label::new(None);
        message.set_xalign(0.0);
        message.set_wrap(true);
        message.set_selectable(true);
        root.append(&message);

        let panel = Rc::new(Self {
            root,
            list,
            entry,
            message,
            actions: RefCell::new(Vec::new()),
            selected: RefCell::new(None),
            ui,
        });

        {
            let weak = Rc::downgrade(&panel);
            panel.list.connect_row_selected(move |_, row| {
                let Some(panel) = weak.upgrade() else {
                    return;
                };
                let Some(row) = row else {
                    return;
                };
                let index = row.index();
                if index < 0 {
                    return;
                }
                let action = panel.actions.borrow().get(index as usize).cloned();
                if let Some(action) = action {
                    *panel.selected.borrow_mut() = Some(action.clone());
                    let text = panel
                        .ui
                        .entry(&action)
                        .and_then(|entry| entry.display_accelerator())
                        .unwrap_or_default();
                    panel.entry.set_text(&text);
                }
            });
        }
        {
            let weak = Rc::downgrade(&panel);
            bind_button.connect_clicked(move |_| {
                if let Some(panel) = weak.upgrade() {
                    let _ = panel.apply_entry();
                }
            });
        }
        {
            let weak = Rc::downgrade(&panel);
            record_button.connect_clicked(move |_| {
                if let Some(panel) = weak.upgrade() {
                    let _ = panel.record_shortcut();
                }
            });
        }
        {
            let weak = Rc::downgrade(&panel);
            clear_button.connect_clicked(move |_| {
                if let Some(panel) = weak.upgrade() {
                    let _ = panel.clear_selected();
                }
            });
        }
        {
            let weak = Rc::downgrade(&panel);
            reset_button.connect_clicked(move |_| {
                if let Some(panel) = weak.upgrade() {
                    let _ = panel.reset_selected();
                }
            });
        }
        {
            let weak = Rc::downgrade(&panel);
            reset_all_button.connect_clicked(move |_| {
                if let Some(panel) = weak.upgrade() {
                    let _ = panel.reset_all();
                }
            });
        }

        panel.refresh();
        panel
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.root
    }

    pub fn list(&self) -> &gtk::ListBox {
        &self.list
    }

    pub fn entry(&self) -> &gtk::Entry {
        &self.entry
    }

    pub fn message_label(&self) -> &gtk::Label {
        &self.message
    }

    pub fn selected_action(&self) -> Option<String> {
        self.selected.borrow().clone()
    }

    /// Select an action by its stable name (e.g. `save`).
    pub fn select_action(&self, action: &str) -> bool {
        let index = self
            .actions
            .borrow()
            .iter()
            .position(|candidate| candidate == action);
        let Some(index) = index else {
            return false;
        };
        if let Some(row) = self.list.row_at_index(index as i32) {
            self.list.select_row(Some(&row));
            // select_row emits row-selected synchronously; make the state
            // deterministic even if the widget is not realized yet.
            *self.selected.borrow_mut() = Some(action.to_owned());
            let text = self
                .ui
                .entry(action)
                .and_then(|entry| entry.display_accelerator())
                .unwrap_or_default();
            self.entry.set_text(&text);
            return true;
        }
        false
    }

    pub fn row_count(&self) -> usize {
        self.actions.borrow().len()
    }

    /// The visible text of one action row: `(label, current, origin)`.
    pub fn row_text(&self, action: &str) -> Option<(String, String, String)> {
        let entry = self.ui.entry(action)?;
        let current = entry
            .display_accelerator()
            .unwrap_or_else(|| "Not set".to_owned());
        let origin = if entry.cleared {
            "Cleared".to_owned()
        } else if entry.modified {
            "Custom".to_owned()
        } else {
            "Default".to_owned()
        };
        Some((entry.label, current, origin))
    }

    /// Rebuild the action rows, preserving the current selection.
    pub fn refresh(&self) {
        let entries = self.ui.entries();
        *self.actions.borrow_mut() = entries.iter().map(|entry| entry.action.clone()).collect();
        let mut child = self.list.first_child();
        while let Some(current) = child {
            child = current.next_sibling();
            self.list.remove(&current);
        }
        for entry in &entries {
            let row_box = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            row_box.set_margin_top(4);
            row_box.set_margin_bottom(4);
            row_box.set_margin_start(6);
            row_box.set_margin_end(6);

            let label = gtk::Label::new(Some(&entry.label));
            label.set_xalign(0.0);
            label.set_hexpand(true);
            row_box.append(&label);

            let keys = gtk::Label::new(Some(
                &entry
                    .display_accelerator()
                    .unwrap_or_else(|| "Not set".to_owned()),
            ));
            keys.set_xalign(1.0);
            keys.set_width_chars(18);
            row_box.append(&keys);

            let origin = if entry.cleared {
                "Cleared"
            } else if entry.modified {
                "Custom"
            } else {
                "Default"
            };
            let badge = gtk::Label::new(Some(origin));
            badge.set_xalign(1.0);
            badge.set_width_chars(8);
            row_box.append(&badge);

            let row = gtk::ListBoxRow::new();
            row.set_widget_name(&entry.action);
            row.set_child(Some(&row_box));
            self.list.append(&row);
        }

        let selected = self.selected.borrow().clone();
        if let Some(action) = selected {
            if let Some(index) = self
                .actions
                .borrow()
                .iter()
                .position(|candidate| candidate == &action)
            {
                if let Some(row) = self.list.row_at_index(index as i32) {
                    self.list.select_row(Some(&row));
                }
                if let Some(entry) = self.ui.entry(&action) {
                    self.entry
                        .set_text(&entry.display_accelerator().unwrap_or_default());
                }
            } else {
                *self.selected.borrow_mut() = None;
                self.entry.set_text("");
            }
        }
    }

    fn selected_or_error(&self) -> Result<String, KeymapError> {
        self.selected
            .borrow()
            .clone()
            .ok_or(KeymapError::NoActionSelected)
    }

    fn show_success(&self, message: impl Into<String>) {
        let message = message.into();
        self.message.set_text(&message);
        self.message.remove_css_class("error");
        self.refresh();
    }

    fn show_error(&self, error: &KeymapError) {
        self.message.set_text(&error.to_string());
        self.message.add_css_class("error");
    }

    /// Apply the text currently in the shortcut field to the selected action.
    pub fn apply_entry(&self) -> Result<KeymapChange, KeymapError> {
        let action = match self.selected_or_error() {
            Ok(action) => action,
            Err(error) => {
                self.show_error(&error);
                return Err(error);
            }
        };
        let text = self.entry.text().to_string();
        match self.ui.rebind(&action, &text) {
            Ok(change) => {
                self.show_success(format!(
                    "Shortcut for {}: {}",
                    change.label,
                    change
                        .current
                        .as_deref()
                        .map(crate::shell::display_accel)
                        .unwrap_or_else(|| "not set".to_owned())
                ));
                Ok(change)
            }
            Err(error) => {
                self.show_error(&error);
                Err(error)
            }
        }
    }

    pub fn clear_selected(&self) -> Result<KeymapChange, KeymapError> {
        let action = match self.selected_or_error() {
            Ok(action) => action,
            Err(error) => {
                self.show_error(&error);
                return Err(error);
            }
        };
        match self.ui.clear(&action) {
            Ok(change) => {
                self.show_success(format!("Cleared shortcut for {}", change.label));
                Ok(change)
            }
            Err(error) => {
                self.show_error(&error);
                Err(error)
            }
        }
    }

    pub fn reset_selected(&self) -> Result<KeymapChange, KeymapError> {
        let action = match self.selected_or_error() {
            Ok(action) => action,
            Err(error) => {
                self.show_error(&error);
                return Err(error);
            }
        };
        match self.ui.reset(&action) {
            Ok(change) => {
                self.show_success(format!(
                    "Restored default shortcut for {}: {}",
                    change.label,
                    change
                        .current
                        .as_deref()
                        .map(crate::shell::display_accel)
                        .unwrap_or_else(|| "not set".to_owned())
                ));
                Ok(change)
            }
            Err(error) => {
                self.show_error(&error);
                Err(error)
            }
        }
    }

    pub fn reset_all(&self) -> Result<Vec<KeymapChange>, KeymapError> {
        match self.ui.reset_all() {
            Ok(changes) => {
                self.show_success("Restored default keyboard shortcuts");
                Ok(changes)
            }
            Err(error) => {
                self.show_error(&error);
                Err(error)
            }
        }
    }

    /// Open a small transient window that captures the next key combination.
    pub fn record_shortcut(self: &Rc<Self>) -> Option<gtk::Window> {
        let action = self.selected_action()?;
        let dialog = gtk::Window::builder()
            .title("Record Shortcut")
            .modal(true)
            .default_width(360)
            .default_height(120)
            .build();
        if let Some(shell) = self.ui.shell() {
            dialog.set_transient_for(Some(shell.window()));
        }
        let label = gtk::Label::new(Some("Press the new key combination… (Esc cancels)"));
        label.set_margin_top(24);
        label.set_margin_bottom(24);
        label.set_margin_start(16);
        label.set_margin_end(16);
        label.set_wrap(true);
        dialog.set_child(Some(&label));

        let controller = gtk::EventControllerKey::new();
        controller.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        let dialog_weak = dialog.downgrade();
        let display_label = label.clone();
        controller.connect_key_pressed(move |_, keyval, _, state| {
            if keyval == gdk::Key::Escape {
                if let Some(dialog) = dialog_weak.upgrade() {
                    dialog.close();
                }
                return glib::Propagation::Stop;
            }
            let Some(accel) = accelerator_from_key_event(keyval, state) else {
                return glib::Propagation::Stop;
            };
            let Some(panel) = weak.upgrade() else {
                return glib::Propagation::Stop;
            };
            match panel.ui.rebind(&action, &accel) {
                Ok(change) => {
                    let display = change
                        .current
                        .as_deref()
                        .map(crate::shell::display_accel)
                        .unwrap_or_else(|| "not set".to_owned());
                    panel.entry.set_text(&display);
                    panel
                        .message
                        .set_text(&format!("Shortcut for {}: {display}", change.label));
                    panel.message.remove_css_class("error");
                    panel.refresh();
                    if let Some(dialog) = dialog_weak.upgrade() {
                        dialog.close();
                    }
                }
                Err(error) => {
                    // Keep the capture window open so the user can see why the
                    // chord was rejected and try another combination or Esc.
                    panel.show_error(&error);
                    display_label.set_text(&error.to_string());
                    display_label.add_css_class("error");
                }
            }
            glib::Propagation::Stop
        });
        dialog.add_controller(controller);
        dialog.present();
        Some(dialog)
    }
}

/// Standalone shortcuts dialog. Keep the returned handle alive for as long as
/// the window is open.
pub struct KeymapDialog {
    pub window: gtk::Window,
    pub panel: Rc<ShortcutsPanel>,
}

/// Open the keyboard-shortcuts editor in a modal window.
pub fn show_dialog(shell: &Rc<Shell>, ui: &Rc<KeymapUi>) -> KeymapDialog {
    let window = gtk::Window::builder()
        .title("Keyboard Shortcuts")
        .transient_for(shell.window())
        .modal(true)
        .destroy_with_parent(true)
        .default_width(680)
        .default_height(560)
        .build();
    let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let panel = ShortcutsPanel::new(ui.clone());
    panel.widget().set_vexpand(true);
    root.append(panel.widget());
    let close = gtk::Button::with_label("Close");
    close.set_halign(gtk::Align::End);
    close.set_margin_bottom(10);
    close.set_margin_end(10);
    let window_weak = window.downgrade();
    close.connect_clicked(move |_| {
        if let Some(window) = window_weak.upgrade() {
            window.close();
        }
    });
    root.append(&close);
    window.set_child(Some(&root));
    window.present();
    KeymapDialog { window, panel }
}
