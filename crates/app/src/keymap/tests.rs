//! T093 acceptance tests: shortcut model, mock settings store, conflicts
//! (including the three formatter shortcuts), desktop-reserved chords, live
//! shell shortcut/menu/toolbar agreement and the shortcuts editor panel.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use gtk::gdk;
use gtk::gio;
use gtk::glib;
use gtk::prelude::*;

use super::*;
use crate::ports::gtk_thread;
use crate::shell::{CommandRegistry, Shell};

fn pump() {
    let context = glib::MainContext::default();
    for _ in 0..8 {
        for _ in 0..500 {
            if !context.iteration(false) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn shortcut_for(shell: &Shell, accel: &str) -> Option<gtk::Shortcut> {
    let wanted = gtk::ShortcutTrigger::parse_string(accel)?.to_str();
    let controller = shell.shortcuts();
    (0..controller.n_items())
        .filter_map(|i| controller.item(i)?.downcast::<gtk::Shortcut>().ok())
        .find(|shortcut| {
            shortcut
                .trigger()
                .is_some_and(|trigger| trigger.to_str() == wanted)
        })
}

fn has_shortcut(shell: &Shell, accel: &str) -> bool {
    shortcut_for(shell, accel).is_some()
}

fn press(shell: &Shell, accel: &str) -> bool {
    let Some(shortcut) = shortcut_for(shell, accel) else {
        return false;
    };
    shortcut
        .action()
        .unwrap()
        .activate(gtk::ShortcutActionFlags::empty(), shell.window(), None)
}

fn collect_menu(model: &gio::MenuModel, out: &mut Vec<(String, Option<String>)>) {
    for index in 0..model.n_items() {
        if let Some(action) = model
            .item_attribute_value(index, "action", None)
            .and_then(|value| value.str().map(str::to_owned))
        {
            let accel = model
                .item_attribute_value(index, "accel", None)
                .and_then(|value| value.str().map(str::to_owned));
            out.push((action, accel));
        }
        for link in ["submenu", "section"] {
            if let Some(child) = model.item_link(index, link) {
                collect_menu(&child, out);
            }
        }
    }
}

/// `Some(accel)` when the menu item exists (with the optional accelerator),
/// `None` when no menu item names the action.
fn menu_accel(shell: &Shell, action: &str) -> Option<Option<String>> {
    let mut items = Vec::new();
    collect_menu(
        shell.menu_model().upcast_ref::<gio::MenuModel>(),
        &mut items,
    );
    let wanted = format!("win.{action}");
    items
        .into_iter()
        .find(|(candidate, _)| candidate == &wanted)
        .map(|(_, accel)| accel)
}

fn toolbar_tooltip(shell: &Shell, action: &str) -> Option<String> {
    let wanted = format!("win.{action}");
    let mut child = shell.toolbar().first_child();
    while let Some(widget) = child {
        child = widget.next_sibling();
        if let Some(button) = widget.downcast_ref::<gtk::Button>() {
            if button
                .action_name()
                .is_some_and(|name| name.to_string() == wanted)
            {
                return button.tooltip_text().map(|text| text.to_string());
            }
        }
    }
    None
}

fn counting_handler(shell: &Shell, action: &str) -> Rc<Cell<usize>> {
    let count = Rc::new(Cell::new(0));
    let calls = count.clone();
    shell
        .registry()
        .set_handler(action, Rc::new(move || calls.set(calls.get() + 1)))
        .unwrap();
    count
}

#[test]
fn t093_parse_accelerators_and_desktop_reservations() {
    assert_eq!(
        parse_accelerator("<Control><Shift>s").as_deref(),
        Some("<Control><Shift>s")
    );
    assert_eq!(
        parse_accelerator("Ctrl+Alt+F").as_deref(),
        Some("<Control><Alt>f")
    );
    assert_eq!(
        parse_accelerator("Ctrl+]").as_deref(),
        Some("<Control>bracketright")
    );
    assert_eq!(parse_accelerator("F3").as_deref(), Some("f3"));
    assert_eq!(
        parse_accelerator("Ctrl++").as_deref(),
        Some("<Control>plus")
    );
    assert_eq!(parse_accelerator("   "), None);
    assert_eq!(parse_accelerator("Ctrl+Banana"), None);
    assert_eq!(parse_accelerator("<Hyper>x"), None);

    // The three formatter shortcuts are ordinary bindings, not desktop keys.
    for accel in ["<Control><Alt>f", "<Control><Alt>m", "<Control><Alt>v"] {
        assert_eq!(desktop_reservation(accel), None, "{accel}");
    }
    assert_eq!(
        desktop_reservation("<Control><Alt>t"),
        Some(DesktopReservation::Terminal)
    );
    assert_eq!(
        desktop_reservation("Ctrl+Alt+T"),
        Some(DesktopReservation::Terminal)
    );
    assert_eq!(
        desktop_reservation("<Super>n"),
        Some(DesktopReservation::SuperKey)
    );
    assert_eq!(
        desktop_reservation("<Alt>F4"),
        Some(DesktopReservation::AltF4)
    );
    assert_eq!(
        desktop_reservation("<Alt>Tab"),
        Some(DesktopReservation::AltTab)
    );
    assert_eq!(
        desktop_reservation("<Control><Alt>Delete"),
        Some(DesktopReservation::CtrlAltDelete)
    );
    assert_eq!(
        desktop_reservation("<Control><Alt>Left"),
        Some(DesktopReservation::WorkspaceSwitch)
    );
    assert_eq!(
        desktop_reservation("<Control><Alt>F2"),
        Some(DesktopReservation::TtySwitch)
    );
}

#[test]
fn t093_model_rebind_conflict_clear_and_reset_defaults() {
    let registry = CommandRegistry::with_builtin();
    let mut keymap = Keymap::from_registry(&registry);

    // Inspect actions, including the three formatting shortcuts.
    for (action, label, accel) in [
        ("pretty-print", "Format", "<Control><Alt>f"),
        ("minify", "Minify", "<Control><Alt>m"),
        ("validate", "Validate", "<Control><Alt>v"),
    ] {
        let entry = keymap.entry(action).unwrap();
        assert_eq!(entry.label, label);
        assert_eq!(entry.accelerator.as_deref(), Some(accel));
        assert_eq!(entry.default_accelerator.as_deref(), Some(accel));
        assert!(!entry.modified);
    }

    // Rebind a normal action.
    let change = keymap.rebind("save", "Ctrl+Shift+K").unwrap();
    assert!(change.changed);
    assert_eq!(change.current.as_deref(), Some("<Control><Shift>k"));
    assert_eq!(keymap.binding("save").as_deref(), Some("<Control><Shift>k"));
    assert!(keymap.is_modified("save"));

    // Conflicts against the three formatting shortcuts are rejected.
    for (action, accel, owner, owner_label) in [
        ("new-tab", "Ctrl+Alt+F", "pretty-print", "Format"),
        ("open", "Ctrl+Alt+M", "minify", "Minify"),
        ("find", "Ctrl+Alt+V", "validate", "Validate"),
    ] {
        match keymap.rebind(action, accel) {
            Err(KeymapError::Conflict {
                accelerator,
                owner_action,
                owner_label: label,
            }) => {
                assert_eq!(accelerator, parse_accelerator(accel).unwrap());
                assert_eq!(owner_action, owner);
                assert_eq!(label, owner_label);
            }
            other => panic!("expected conflict for {action} -> {accel}, got {other:?}"),
        }
    }
    // Native text-view bindings are protected from shadowing too.
    assert!(matches!(
        keymap.rebind("new-tab", "Ctrl+Z"),
        Err(KeymapError::Conflict { owner_action, .. }) if owner_action == "undo"
    ));
    assert!(matches!(
        keymap.rebind("new-tab", "Return"),
        Err(KeymapError::Conflict { owner_action, .. }) if owner_action == "smart-newline"
    ));
    // Desktop-reserved combinations are rejected with a typed reason.
    assert!(matches!(
        keymap.rebind("open", "Ctrl+Alt+T"),
        Err(KeymapError::DesktopReserved {
            reservation: DesktopReservation::Terminal,
            ..
        })
    ));
    assert!(matches!(
        keymap.rebind("open", "Super+O"),
        Err(KeymapError::DesktopReserved {
            reservation: DesktopReservation::SuperKey,
            ..
        })
    ));
    assert_eq!(keymap.binding("open").as_deref(), Some("<Control>o"));

    // Clearing records an explicit cleared override.
    let cleared = keymap.clear("save").unwrap();
    assert!(cleared.changed);
    assert_eq!(cleared.current, None);
    assert_eq!(
        keymap.entry("save").unwrap().default_accelerator.as_deref(),
        Some("<Control>s")
    );
    assert!(keymap.entry("save").unwrap().cleared);
    assert_eq!(
        keymap.stored_overrides().get("save").map(String::as_str),
        Some("")
    );

    // Resetting restores the built-in binding and drops the override.
    keymap.reset("save").unwrap();
    assert_eq!(keymap.binding("save").as_deref(), Some("<Control>s"));
    assert!(!keymap.is_modified("save"));
    assert!(keymap.stored_overrides().is_empty());

    // Rebinding to the default directly also removes the override.
    keymap.rebind("open", "Ctrl+Shift+O").unwrap();
    assert!(keymap.is_modified("open"));
    keymap.rebind("open", "Ctrl+O").unwrap();
    assert!(!keymap.is_modified("open"));

    // Reversible preview leaves the committed model untouched.
    keymap.rebind("find", "Ctrl+Shift+L").unwrap();
    let preview = keymap.preview_rebind("find", "Ctrl+Shift+J").unwrap();
    assert_eq!(
        preview.binding("find").as_deref(),
        Some("<Control><Shift>j")
    );
    assert_eq!(keymap.binding("find").as_deref(), Some("<Control><Shift>l"));

    // Resetting one action cannot steal another action's custom key.
    keymap.clear("undo").unwrap();
    keymap.rebind("new-tab", "Ctrl+Z").unwrap();
    assert!(matches!(
        keymap.reset("undo"),
        Err(KeymapError::Conflict { owner_action, .. }) if owner_action == "new-tab"
    ));
    // Reset All restores every default conflict-free in one step.
    keymap.reset_all();
    for (action, accel) in [
        ("new-tab", "<Control>n"),
        ("undo", "<Control>z"),
        ("save", "<Control>s"),
        ("pretty-print", "<Control><Alt>f"),
        ("minify", "<Control><Alt>m"),
        ("validate", "<Control><Alt>v"),
    ] {
        assert_eq!(keymap.binding(action).as_deref(), Some(accel), "{action}");
        assert!(!keymap.is_modified(action));
    }
    assert!(keymap.stored_overrides().is_empty());
    assert!(matches!(
        keymap.rebind("missing-action", "Ctrl+Shift+M"),
        Err(KeymapError::UnknownAction(_))
    ));
}

#[test]
fn t093_load_restores_reverse_order_transfer_without_losing_clear() {
    let registry = CommandRegistry::with_builtin();
    // `save` appears after `new-tab` in the registry, so loading `new-tab`'s
    // saved transfer must see that `save` is cleared in the same profile.
    let store = MemoryKeymapStore::with_entries([("new-tab", "<Control>s"), ("save", "")]);
    let mut keymap = Keymap::from_registry(&registry);
    keymap.load_from(&store).unwrap();

    assert!(keymap.notices().is_empty(), "{:?}", keymap.notices());
    assert_eq!(keymap.binding("new-tab").as_deref(), Some("<Control>s"));
    assert!(keymap.is_modified("new-tab"));
    assert!(!keymap.entry("new-tab").unwrap().cleared);
    assert_eq!(keymap.binding("save"), None);
    let save = keymap.entry("save").unwrap();
    assert!(save.modified);
    assert!(save.cleared);
    assert_eq!(save.default_accelerator.as_deref(), Some("<Control>s"));
    assert_eq!(keymap.binding("open").as_deref(), Some("<Control>o"));
    assert_eq!(keymap.stored_overrides(), store.entries());
}

#[test]
fn t093_load_restores_swapped_accelerators_together() {
    let registry = CommandRegistry::with_builtin();
    let store = MemoryKeymapStore::with_entries([("open", "<Control>s"), ("save", "<Control>o")]);
    let mut keymap = Keymap::from_registry(&registry);
    keymap.load_from(&store).unwrap();

    assert!(keymap.notices().is_empty(), "{:?}", keymap.notices());
    assert_eq!(keymap.binding("open").as_deref(), Some("<Control>s"));
    assert_eq!(keymap.binding("save").as_deref(), Some("<Control>o"));
    for action in ["open", "save"] {
        let entry = keymap.entry(action).unwrap();
        assert!(entry.modified, "{action}");
        assert!(!entry.cleared, "{action}");
    }
    let mut visible = std::collections::BTreeSet::new();
    for entry in keymap.entries() {
        if let Some(accel) = entry.accelerator {
            assert!(visible.insert(accel.clone()), "duplicate {accel}");
        }
    }
    assert_eq!(keymap.stored_overrides(), store.entries());

    // Reloading the saved profile is stable across another restart.
    let mut reloaded = Keymap::from_registry(&registry);
    reloaded.load_from(&store).unwrap();
    assert_eq!(reloaded.binding("open").as_deref(), Some("<Control>s"));
    assert_eq!(reloaded.binding("save").as_deref(), Some("<Control>o"));
    assert_eq!(reloaded.entries(), keymap.entries());
}

#[test]
fn t093_load_duplicate_diagnostics_preserve_invalid_defaults_and_unknown_keys() {
    let registry = CommandRegistry::with_builtin();
    let store = MemoryKeymapStore::with_entries([
        ("find", "Ctrl+Shift+K"),
        ("replace", "Ctrl+Shift+K"),
        ("open", "Ctrl+Banana"),
        ("future-action", "<Control><F9>"),
    ]);
    let mut keymap = Keymap::from_registry(&registry);
    keymap.load_from(&store).unwrap();

    // Registry order gives the first duplicate claim the key; the loser and the
    // invalid entry retain their built-in defaults.
    assert_eq!(keymap.binding("find").as_deref(), Some("<Control><Shift>k"));
    assert_eq!(keymap.binding("replace").as_deref(), Some("<Control>h"));
    assert_eq!(keymap.binding("open").as_deref(), Some("<Control>o"));
    assert!(keymap.is_modified("find"));
    assert!(!keymap.is_modified("replace"));
    assert!(!keymap.is_modified("open"));
    assert_eq!(
        keymap
            .preserved_entries()
            .get("future-action")
            .map(String::as_str),
        Some("<Control><F9>")
    );

    let notices = keymap.notices();
    assert_eq!(notices.len(), 2, "{notices:?}");
    assert_eq!(notices[0].action, "open");
    assert!(notices[0].message.contains("not a valid keyboard shortcut"));
    assert_eq!(notices[1].action, "replace");
    assert!(notices[1].message.contains("(find)"));

    let mut visible = std::collections::BTreeSet::new();
    for entry in keymap.entries() {
        if let Some(accel) = entry.accelerator {
            assert!(visible.insert(accel.clone()), "duplicate {accel}");
        }
    }
}

#[test]
fn t093_live_rebind_with_mock_store_conflicts_and_restore_defaults() {
    gtk_thread::run(|| {
        let window = gtk::Window::new();
        let shell = Shell::new(&window);
        let saves = counting_handler(&shell, "save");
        let store = Rc::new(MemoryKeymapStore::new());
        let store_dyn: Rc<dyn KeymapStore> = store.clone();
        let ui = install(&shell, Some(store_dyn));
        pump();

        // All three formatting shortcuts are inspectable with their defaults.
        for (action, label, accel, display) in [
            ("pretty-print", "Format", "<Control><Alt>f", "Ctrl+Alt+F"),
            ("minify", "Minify", "<Control><Alt>m", "Ctrl+Alt+M"),
            ("validate", "Validate", "<Control><Alt>v", "Ctrl+Alt+V"),
        ] {
            let entry = ui.entry(action).unwrap();
            assert_eq!(entry.label, label);
            assert_eq!(entry.accelerator.as_deref(), Some(accel));
            assert_eq!(entry.display_accelerator().as_deref(), Some(display));
            assert_eq!(menu_accel(&shell, action), Some(Some(accel.to_owned())));
        }

        // Rebind Save through the mock settings store.
        let change = ui.rebind("save", "Ctrl+Shift+K").unwrap();
        assert_eq!(change.current.as_deref(), Some("<Control><Shift>k"));
        assert_eq!(store.stored("save").as_deref(), Some("<Control><Shift>k"));
        assert_eq!(
            menu_accel(&shell, "save"),
            Some(Some("<Control><Shift>k".to_owned()))
        );
        assert_eq!(
            toolbar_tooltip(&shell, "save").as_deref(),
            Some("Save (Ctrl+Shift+K)")
        );
        assert!(!has_shortcut(&shell, "<Control>s"));
        assert!(has_shortcut(&shell, "<Control><Shift>k"));
        assert!(press(&shell, "<Control><Shift>k"));
        assert_eq!(saves.get(), 1);
        assert!(!press(&shell, "<Control>s"));
        assert_eq!(saves.get(), 1);

        // A conflicting binding is rejected, visible in the status area, and
        // leaves the store, menus, tooltips and keys untouched.
        let conflict = ui.rebind("new-tab", "Ctrl+Alt+F").unwrap_err();
        assert!(matches!(
            conflict,
            KeymapError::Conflict {
                ref owner_action,
                ref owner_label,
                ..
            } if owner_action == "pretty-print" && owner_label == "Format"
        ));
        assert!(shell.status_label().text().contains("Format"));
        assert!(shell.status_label().text().contains("Ctrl+Alt+F"));
        assert_eq!(ui.binding("new-tab").as_deref(), Some("<Control>n"));
        assert_eq!(store.stored("new-tab"), None);
        assert_eq!(
            menu_accel(&shell, "new-tab"),
            Some(Some("<Control>n".to_owned()))
        );
        // The formatter shortcuts conflict with each other too.
        let minify_conflict = ui.rebind("minify", "Ctrl+Alt+V").unwrap_err();
        assert!(matches!(
            minify_conflict,
            KeymapError::Conflict { ref owner_action, ref owner_label, .. }
                if owner_action == "validate" && owner_label == "Validate"
        ));
        assert_eq!(ui.binding("minify").as_deref(), Some("<Control><Alt>m"));
        // Native text shortcuts remain protected in the live window.
        assert!(matches!(
            ui.rebind("open", "Ctrl+Z"),
            Err(KeymapError::Conflict { owner_action, .. }) if owner_action == "undo"
        ));

        // Desktop-reserved combinations are visibly refused.
        let reserved = ui.rebind("open", "Ctrl+Alt+T").unwrap_err();
        assert!(matches!(
            reserved,
            KeymapError::DesktopReserved {
                reservation: DesktopReservation::Terminal,
                ..
            }
        ));
        assert!(shell
            .status_label()
            .text()
            .contains("reserved by the desktop"));
        assert!(shell.status_label().has_css_class("error"));
        assert_eq!(ui.binding("open").as_deref(), Some("<Control>o"));
        assert!(has_shortcut(&shell, "<Control>o"));
        assert_eq!(
            menu_accel(&shell, "open"),
            Some(Some("<Control>o".to_owned()))
        );
        assert_eq!(
            toolbar_tooltip(&shell, "open").as_deref(),
            Some("Open (Ctrl+O)")
        );

        // A formatter shortcut itself can be rebound and stays in agreement
        // with its menu label, toolbar tooltip and real key handling.
        let formats = counting_handler(&shell, "pretty-print");
        ui.rebind("pretty-print", "Ctrl+Shift+Alt+F").unwrap();
        assert_eq!(
            menu_accel(&shell, "pretty-print"),
            Some(Some("<Control><Shift><Alt>f".to_owned()))
        );
        assert_eq!(
            toolbar_tooltip(&shell, "pretty-print").as_deref(),
            Some("Format (Ctrl+Shift+Alt+F)")
        );
        assert!(!has_shortcut(&shell, "<Control><Alt>f"));
        assert!(has_shortcut(&shell, "<Control><Shift><Alt>f"));
        assert!(press(&shell, "<Control><Shift><Alt>f"));
        assert_eq!(formats.get(), 1);

        // Clear removes the shortcut/menu label/tooltip and persists "".
        ui.clear("save").unwrap();
        assert_eq!(ui.binding("save"), None);
        assert_eq!(store.stored("save").as_deref(), Some(""));
        assert_eq!(menu_accel(&shell, "save"), Some(None));
        assert_eq!(toolbar_tooltip(&shell, "save").as_deref(), Some("Save"));
        assert!(!has_shortcut(&shell, "<Control>s"));
        assert!(!has_shortcut(&shell, "<Control><Shift>k"));

        // Restore defaults in one step: store empty, menu/label/shortcut agree.
        ui.reset_all().unwrap();
        assert!(store.entries().is_empty());
        assert_eq!(ui.binding("save").as_deref(), Some("<Control>s"));
        assert_eq!(
            menu_accel(&shell, "save"),
            Some(Some("<Control>s".to_owned()))
        );
        assert_eq!(
            toolbar_tooltip(&shell, "save").as_deref(),
            Some("Save (Ctrl+S)")
        );
        assert!(has_shortcut(&shell, "<Control>s"));
        assert!(!has_shortcut(&shell, "<Control><Shift>k"));
        assert!(press(&shell, "<Control>s"));
        assert_eq!(saves.get(), 2);

        window.destroy();
    });
}

#[test]
fn t093_live_rebind_persists_across_restart_with_mock_store() {
    gtk_thread::run(|| {
        let store = Rc::new(MemoryKeymapStore::new());
        {
            let window = gtk::Window::new();
            let shell = Shell::new(&window);
            let store_dyn: Rc<dyn KeymapStore> = store.clone();
            let ui = install(&shell, Some(store_dyn));
            ui.rebind("save", "Ctrl+Shift+K").unwrap();
            ui.clear("quit").unwrap();
            assert_eq!(store.stored("save").as_deref(), Some("<Control><Shift>k"));
            assert_eq!(store.stored("quit").as_deref(), Some(""));
            window.destroy();
        }
        {
            let window = gtk::Window::new();
            let shell = Shell::new(&window);
            let saves = counting_handler(&shell, "save");
            let store_dyn: Rc<dyn KeymapStore> = store.clone();
            let ui = install(&shell, Some(store_dyn));
            assert_eq!(ui.binding("save").as_deref(), Some("<Control><Shift>k"));
            assert_eq!(
                menu_accel(&shell, "save"),
                Some(Some("<Control><Shift>k".to_owned()))
            );
            assert_eq!(
                toolbar_tooltip(&shell, "save").as_deref(),
                Some("Save (Ctrl+Shift+K)")
            );
            assert!(has_shortcut(&shell, "<Control><Shift>k"));
            assert!(!has_shortcut(&shell, "<Control>s"));
            assert!(press(&shell, "<Control><Shift>k"));
            assert_eq!(saves.get(), 1);
            // The cleared shortcut came back cleared, not as its default.
            assert_eq!(ui.binding("quit"), None);
            assert_eq!(menu_accel(&shell, "quit"), Some(None));
            assert!(!has_shortcut(&shell, "<Control>q"));
            window.destroy();
        }
    });
}

#[test]
fn t093_live_partial_or_invalid_profile_keeps_defaults_and_unknown_entries() {
    gtk_thread::run(|| {
        let window = gtk::Window::new();
        let shell = Shell::new(&window);
        let store = Rc::new(MemoryKeymapStore::with_entries([
            ("new-tab", "<Control><Alt>t"),     // desktop-reserved
            ("open", "<Control><Alt>f"),        // conflicts with pretty-print
            ("save", "Ctrl+Banana"),            // invalid
            ("quit", ""),                       // explicitly cleared
            ("future-action", "<Control><F9>"), // unknown compatible action
        ]));
        let store_dyn: Rc<dyn KeymapStore> = store.clone();
        let ui = install(&shell, Some(store_dyn));

        // Built-in shortcuts survive the bad profile load.
        assert_eq!(ui.binding("new-tab").as_deref(), Some("<Control>n"));
        assert_eq!(ui.binding("open").as_deref(), Some("<Control>o"));
        assert_eq!(ui.binding("save").as_deref(), Some("<Control>s"));
        assert!(has_shortcut(&shell, "<Control>n"));
        assert!(has_shortcut(&shell, "<Control>o"));
        assert!(has_shortcut(&shell, "<Control>s"));
        assert_eq!(
            menu_accel(&shell, "new-tab"),
            Some(Some("<Control>n".to_owned()))
        );

        // The valid cleared entry is honoured.
        assert_eq!(ui.binding("quit"), None);
        assert_eq!(menu_accel(&shell, "quit"), Some(None));
        assert!(!has_shortcut(&shell, "<Control>q"));

        // Problems are visible and unknown compatible entries are preserved.
        assert!(!ui.notices().is_empty());
        assert!(shell.status_label().has_css_class("error"));
        assert!(
            shell
                .status_label()
                .text()
                .contains("reserved by the desktop")
                || shell.status_label().text().contains("Format")
        );
        assert_eq!(
            ui.preserved_entries()
                .get("future-action")
                .map(String::as_str),
            Some("<Control><F9>")
        );

        // A deliberate later save keeps compatible unknown entries untouched.
        ui.rebind("find", "Ctrl+Shift+J").unwrap();
        assert_eq!(
            store.stored("future-action").as_deref(),
            Some("<Control><F9>")
        );
        assert_eq!(store.stored("find").as_deref(), Some("<Control><Shift>j"));
        window.destroy();
    });
}

#[test]
fn t093_live_store_failure_rolls_back_and_retry_succeeds() {
    gtk_thread::run(|| {
        let window = gtk::Window::new();
        let shell = Shell::new(&window);
        let store = Rc::new(MemoryKeymapStore::new());
        let store_dyn: Rc<dyn KeymapStore> = store.clone();
        let ui = install(&shell, Some(store_dyn));

        ui.rebind("save", "Ctrl+Shift+K").unwrap();
        assert_eq!(store.saves(), 1);

        store.fail_saves("disk full");
        let error = ui.rebind("save", "Ctrl+Shift+J").unwrap_err();
        assert!(
            matches!(error, KeymapError::Storage(ref message) if message.contains("disk full"))
        );
        // Visible state and store stay at the previous successful binding.
        assert_eq!(ui.binding("save").as_deref(), Some("<Control><Shift>k"));
        assert_eq!(
            menu_accel(&shell, "save"),
            Some(Some("<Control><Shift>k".to_owned()))
        );
        assert_eq!(
            toolbar_tooltip(&shell, "save").as_deref(),
            Some("Save (Ctrl+Shift+K)")
        );
        assert!(has_shortcut(&shell, "<Control><Shift>k"));
        assert!(!has_shortcut(&shell, "<Control><Shift>j"));
        assert_eq!(store.stored("save").as_deref(), Some("<Control><Shift>k"));
        assert_eq!(store.saves(), 1);
        assert!(shell.status_label().text().contains("disk full"));
        assert!(shell.status_label().has_css_class("error"));

        // Retrying after the store recovers succeeds and updates everything.
        store.clear_save_failure();
        ui.rebind("save", "Ctrl+Shift+J").unwrap();
        assert_eq!(store.saves(), 2);
        assert_eq!(ui.binding("save").as_deref(), Some("<Control><Shift>j"));
        assert_eq!(store.stored("save").as_deref(), Some("<Control><Shift>j"));
        assert_eq!(
            menu_accel(&shell, "save"),
            Some(Some("<Control><Shift>j".to_owned()))
        );
        assert!(has_shortcut(&shell, "<Control><Shift>j"));
        window.destroy();
    });
}

#[test]
fn t093_live_load_failure_keeps_defaults_visible() {
    gtk_thread::run(|| {
        let window = gtk::Window::new();
        let shell = Shell::new(&window);
        let store = Rc::new(MemoryKeymapStore::new());
        store.fail_loads("corrupt settings file");
        let store_dyn: Rc<dyn KeymapStore> = store.clone();
        let ui = install(&shell, Some(store_dyn));

        // Base shortcuts remain usable and the failure is visible.
        assert_eq!(ui.binding("new-tab").as_deref(), Some("<Control>n"));
        assert!(has_shortcut(&shell, "<Control>n"));
        assert_eq!(
            menu_accel(&shell, "new-tab"),
            Some(Some("<Control>n".to_owned()))
        );
        assert!(shell
            .status_label()
            .text()
            .contains("corrupt settings file"));
        assert!(shell.status_label().has_css_class("error"));
        assert!(!ui.notices().is_empty());
        window.destroy();
    });
}

#[test]
fn t093_live_menu_refresh_preserves_dynamic_submenus_and_native_actions() {
    gtk_thread::run(|| {
        let window = gtk::Window::new();
        let shell = Shell::new(&window);
        // Dynamic menus attached after shell construction must survive the
        // in-place accelerator refresh (Language and Panels are stored by the
        // shell and populated later by wiring).
        shell
            .language_menu()
            .append(Some("_Language Marker"), Some("win.marker-language"));
        shell
            .panels_menu()
            .append(Some("_Panel Marker"), Some("win.marker-panel"));

        let store = Rc::new(MemoryKeymapStore::new());
        let store_dyn: Rc<dyn KeymapStore> = store.clone();
        let ui = install(&shell, Some(store_dyn));
        assert!(menu_accel(&shell, "marker-language").is_some());
        assert!(menu_accel(&shell, "marker-panel").is_some());

        ui.rebind("save", "Ctrl+Shift+K").unwrap();
        ui.clear("save").unwrap();
        assert_eq!(menu_accel(&shell, "save"), Some(None));
        assert!(menu_accel(&shell, "marker-language").is_some());
        assert!(menu_accel(&shell, "marker-panel").is_some());

        // A native action can be inspected and rebound; the new shell shortcut
        // activates the same registry handler and the menu label follows.
        let undos = counting_handler(&shell, "undo");
        let change = ui.rebind("undo", "Ctrl+Shift+U").unwrap();
        assert_eq!(change.current.as_deref(), Some("<Control><Shift>u"));
        assert_eq!(
            menu_accel(&shell, "undo"),
            Some(Some("<Control><Shift>u".to_owned()))
        );
        assert!(has_shortcut(&shell, "<Control><Shift>u"));
        assert!(press(&shell, "<Control><Shift>u"));
        assert_eq!(undos.get(), 1);
        // Ctrl+Z remains owned by GtkTextView and is not shell-registered.
        assert!(!has_shortcut(&shell, "<Control>z"));
        window.destroy();
    });
}

#[test]
fn t093_live_shortcuts_panel_inspects_and_edits() {
    gtk_thread::run(|| {
        let window = gtk::Window::new();
        let shell = Shell::new(&window);
        let store = Rc::new(MemoryKeymapStore::new());
        let store_dyn: Rc<dyn KeymapStore> = store.clone();
        let ui = install(&shell, Some(store_dyn));
        let panel = ShortcutsPanel::new(ui.clone());

        assert_eq!(panel.row_count(), ui.entries().len());
        assert_eq!(
            panel.row_text("pretty-print"),
            Some((
                "Format".to_owned(),
                "Ctrl+Alt+F".to_owned(),
                "Default".to_owned()
            ))
        );
        assert_eq!(
            panel.row_text("minify"),
            Some((
                "Minify".to_owned(),
                "Ctrl+Alt+M".to_owned(),
                "Default".to_owned()
            ))
        );
        assert_eq!(
            panel.row_text("validate"),
            Some((
                "Validate".to_owned(),
                "Ctrl+Alt+V".to_owned(),
                "Default".to_owned()
            ))
        );

        assert!(panel.select_action("save"));
        assert_eq!(panel.entry().text().as_str(), "Ctrl+S");
        panel.entry().set_text("Ctrl+Shift+K");
        panel.apply_entry().unwrap();
        assert_eq!(
            panel.row_text("save"),
            Some((
                "Save".to_owned(),
                "Ctrl+Shift+K".to_owned(),
                "Custom".to_owned()
            ))
        );
        assert_eq!(store.stored("save").as_deref(), Some("<Control><Shift>k"));
        assert!(!panel.message_label().has_css_class("error"));

        // Conflict message is visible in the panel and binding is unchanged.
        panel.entry().set_text("Ctrl+Alt+F");
        assert!(matches!(
            panel.apply_entry(),
            Err(KeymapError::Conflict { .. })
        ));
        assert!(panel.message_label().text().contains("Format"));
        assert!(panel.message_label().has_css_class("error"));
        assert_eq!(
            panel.row_text("save"),
            Some((
                "Save".to_owned(),
                "Ctrl+Shift+K".to_owned(),
                "Custom".to_owned()
            ))
        );

        // Desktop-reserved chord is visibly refused in the panel.
        panel.entry().set_text("Ctrl+Alt+T");
        assert!(matches!(
            panel.apply_entry(),
            Err(KeymapError::DesktopReserved { .. })
        ));
        assert!(panel
            .message_label()
            .text()
            .contains("reserved by the desktop"));

        // Clear and reset controls update the row and store.
        panel.clear_selected().unwrap();
        assert_eq!(
            panel.row_text("save"),
            Some((
                "Save".to_owned(),
                "Not set".to_owned(),
                "Cleared".to_owned()
            ))
        );
        panel.reset_selected().unwrap();
        assert_eq!(
            panel.row_text("save"),
            Some(("Save".to_owned(), "Ctrl+S".to_owned(), "Default".to_owned()))
        );
        assert!(store.entries().is_empty());

        window.destroy();
    });
}

#[test]
fn t093_live_preview_is_reversible_without_touching_store() {
    gtk_thread::run(|| {
        let window = gtk::Window::new();
        let shell = Shell::new(&window);
        let store = Rc::new(MemoryKeymapStore::new());
        let store_dyn: Rc<dyn KeymapStore> = store.clone();
        let ui = install(&shell, Some(store_dyn));

        let preview = ui
            .snapshot()
            .preview_rebind("save", "Ctrl+Shift+K")
            .unwrap();
        ui.preview(&preview);
        // The shell previews the candidate binding while committed state and
        // the settings store stay untouched.
        assert_eq!(ui.binding("save").as_deref(), Some("<Control>s"));
        assert_eq!(
            menu_accel(&shell, "save"),
            Some(Some("<Control><Shift>k".to_owned()))
        );
        assert!(has_shortcut(&shell, "<Control><Shift>k"));
        assert!(!has_shortcut(&shell, "<Control>s"));
        assert!(store.entries().is_empty());

        ui.revert_preview();
        assert_eq!(
            menu_accel(&shell, "save"),
            Some(Some("<Control>s".to_owned()))
        );
        assert!(has_shortcut(&shell, "<Control>s"));
        assert!(!has_shortcut(&shell, "<Control><Shift>k"));
        assert!(store.entries().is_empty());
        window.destroy();
    });
}

#[test]
fn t093_key_events_convert_to_accelerators() {
    gtk_thread::run(|| {
        let s = gdk::Key::from_name("s").expect("s key");
        assert_eq!(
            accelerator_from_key_event(
                s,
                gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::SHIFT_MASK
            )
            .as_deref(),
            Some("<Control><Shift>s")
        );
        assert_eq!(
            accelerator_from_key_event(gdk::Key::F3, gdk::ModifierType::empty()).as_deref(),
            Some("f3")
        );
        assert_eq!(
            accelerator_from_key_event(gdk::Key::Escape, gdk::ModifierType::empty()).as_deref(),
            Some("escape")
        );
        // Modifier-only presses never produce a shortcut.
        assert_eq!(
            accelerator_from_key_event(gdk::Key::Control_L, gdk::ModifierType::CONTROL_MASK),
            None
        );
    });
}
