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
use sourceview5::prelude::BufferExt;

use super::ui::{capture_key_for_shell, uses_default_smart_newline};
use super::*;
use crate::ports::gtk_thread;
use crate::shell::{display_accel, CommandRegistry, Shell};
use rustpad_editor::EditorEngine;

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
            if button.action_name().is_some_and(|name| name == wanted) {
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
fn t103_human_accelerator_labels_and_page_key_spelling() {
    // Named punctuation keys display the symbols used by the user guides
    // instead of raw GDK identifiers.
    for (accel, display) in [
        ("<Control>bracketright", "Ctrl+]"),
        ("<Control>bracketleft", "Ctrl+["),
        ("<Control>slash", "Ctrl+/"),
        ("<Control>period", "Ctrl+."),
        ("<Control>plus", "Ctrl++"),
        ("<Control>minus", "Ctrl+-"),
        ("<Control>comma", "Ctrl+,"),
        ("<Control>space", "Ctrl+Space"),
        ("<Control>page_up", "Ctrl+Page Up"),
        ("<Control>page_down", "Ctrl+Page Down"),
        ("<Control>kp_page_up", "Ctrl+KP Page Up"),
        ("<Control>kp_page_down", "Ctrl+KP Page Down"),
    ] {
        assert_eq!(display_accel(accel), display, "{accel}");
        assert_eq!(display_accel(display), display, "{display}");
        assert_eq!(parse_accelerator(display).as_deref(), Some(accel));
    }

    // The documented human-readable Page Up/Page Down spellings parse to the
    // same canonical accelerators as the GDK underscore forms and stay
    // classified as desktop workspace switches.
    assert_eq!(
        parse_accelerator("Ctrl+Alt+Page Up").as_deref(),
        Some("<Control><Alt>page_up")
    );
    assert_eq!(
        parse_accelerator("Ctrl+Alt+Page Down").as_deref(),
        Some("<Control><Alt>page_down")
    );
    assert_eq!(
        parse_accelerator("Ctrl+Alt+Page_Up").as_deref(),
        Some("<Control><Alt>page_up")
    );
    for input in ["Ctrl+Alt+Page Up", "Ctrl+Alt+Page Down"] {
        assert_eq!(
            desktop_reservation(input),
            Some(DesktopReservation::WorkspaceSwitch),
            "{input}"
        );
    }

    let registry = CommandRegistry::with_builtin();
    assert_eq!(
        registry.spec("indent").unwrap().tooltip(),
        "Indent (Ctrl+])"
    );
    assert_eq!(
        registry.spec("outdent").unwrap().tooltip(),
        "Outdent (Ctrl+[)"
    );
    assert_eq!(
        registry.spec("toggle-comment").unwrap().tooltip(),
        "Toggle Comment (Ctrl+/)"
    );
    assert_eq!(
        registry.spec("fold-toggle").unwrap().tooltip(),
        "Toggle Fold (Ctrl+.)"
    );
    assert_eq!(
        registry.spec("zoom-in").unwrap().tooltip(),
        "Zoom In (Ctrl++)"
    );
    assert_eq!(
        registry.spec("zoom-out").unwrap().tooltip(),
        "Zoom Out (Ctrl+-)"
    );
    assert_eq!(
        registry.spec("preferences").unwrap().tooltip(),
        "Preferences… (Ctrl+,)"
    );

    let mut keymap = Keymap::from_registry(&registry);
    let entry = keymap.entry("indent").unwrap();
    assert_eq!(entry.display_accelerator().as_deref(), Some("Ctrl+]"));
    let entry = keymap.entry("preferences").unwrap();
    assert_eq!(entry.display_accelerator().as_deref(), Some("Ctrl+,"));

    let rejected = keymap.rebind("open", "Ctrl+Alt+Page Up").unwrap_err();
    match &rejected {
        KeymapError::DesktopReserved {
            accelerator,
            reservation,
        } => {
            assert_eq!(accelerator, "<Control><Alt>page_up");
            assert_eq!(*reservation, DesktopReservation::WorkspaceSwitch);
        }
        other => panic!("expected desktop reservation, got {other:?}"),
    }
    assert!(
        rejected.to_string().contains("reserved by the desktop"),
        "{rejected}"
    );
    assert!(
        rejected.to_string().contains("Ctrl+Alt+Page Up"),
        "{rejected}"
    );
    assert_eq!(keymap.binding("open").as_deref(), Some("<Control>o"));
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
fn t093_live_changed_native_chords_release_old_gtk_bindings() {
    gtk_thread::run(|| {
        let window = gtk::Window::new();
        let shell = Shell::new(&window);
        crate::wiring::editing::install_editing(&shell);
        let store = Rc::new(MemoryKeymapStore::new());
        let store_dyn: Rc<dyn KeymapStore> = store.clone();
        let ui = install(&shell, Some(store_dyn));
        shell.present();
        pump();

        let z = gdk::Key::from_name("z").expect("z key");
        let ctrl = gdk::ModifierType::CONTROL_MASK;
        let none = gdk::ModifierType::empty();

        let tab = shell.current().unwrap();
        let view = tab.engine().view().clone();
        assert!(view.is_focus(), "editor owns keyboard focus");

        // Fresh profile: native GTK text-view chords stay with the view.
        assert_eq!(
            capture_key_for_shell(&shell, z, ctrl),
            glib::Propagation::Proceed
        );
        assert_eq!(
            capture_key_for_shell(&shell, gdk::Key::Return, none),
            glib::Propagation::Proceed
        );

        // Clearing Undo must stop the old native Ctrl+Z before GtkTextView
        // sees it, and labels/tooltips/store must all show it as cleared.
        let undo_calls = counting_handler(&shell, "undo");
        ui.clear("undo").unwrap();
        assert_eq!(ui.binding("undo"), None);
        assert_eq!(menu_accel(&shell, "undo"), Some(None));
        assert_eq!(toolbar_tooltip(&shell, "undo").as_deref(), Some("Undo"));
        assert!(!has_shortcut(&shell, "<Control>z"));
        assert_eq!(store.stored("undo").as_deref(), Some(""));
        assert_eq!(
            capture_key_for_shell(&shell, z, ctrl),
            glib::Propagation::Stop
        );
        assert_eq!(undo_calls.get(), 0);

        // Non-editor inputs keep normal GTK text editing even while the
        // native editor chord is cleared.
        let entry = gtk::Entry::new();
        shell.add_panel(&entry);
        assert!(entry.grab_focus());
        pump();
        let focused = gtk::prelude::GtkWindowExt::focus(&window).unwrap();
        assert!(
            focused == *entry.upcast_ref::<gtk::Widget>() || focused.is_ancestor(&entry),
            "panel entry owns keyboard focus"
        );
        assert_eq!(
            capture_key_for_shell(&shell, z, ctrl),
            glib::Propagation::Proceed
        );
        assert_eq!(
            capture_key_for_shell(&shell, gdk::Key::Return, none),
            glib::Propagation::Proceed
        );
        shell.focus_editor();
        pump();
        assert!(view.is_focus(), "focus returned to the editor");

        // Assigning the freed chord to another action leaves the old native
        // Undo out of the path and dispatches only the new owner.
        let new_tab_calls = counting_handler(&shell, "new-tab");
        ui.rebind("new-tab", "Ctrl+Z").unwrap();
        assert_eq!(
            menu_accel(&shell, "new-tab"),
            Some(Some("<Control>z".to_owned()))
        );
        assert_eq!(
            toolbar_tooltip(&shell, "new-tab").as_deref(),
            Some("New (Ctrl+Z)")
        );
        assert!(has_shortcut(&shell, "<Control>z"));
        assert_eq!(
            capture_key_for_shell(&shell, z, ctrl),
            glib::Propagation::Proceed
        );
        assert!(press(&shell, "<Control>z"));
        assert_eq!(new_tab_calls.get(), 1);
        assert_eq!(undo_calls.get(), 0);

        // Reset restores the untouched GTK default; rebinding Undo moves its
        // action to the new shell shortcut and consumes old Ctrl+Z.
        ui.reset_all().unwrap();
        assert_eq!(
            capture_key_for_shell(&shell, z, ctrl),
            glib::Propagation::Proceed
        );
        assert_eq!(store.stored("undo"), None);
        assert_eq!(store.stored("new-tab"), None);
        let change = ui.rebind("undo", "Ctrl+Shift+U").unwrap();
        assert_eq!(change.current.as_deref(), Some("<Control><Shift>u"));
        assert_eq!(store.stored("undo").as_deref(), Some("<Control><Shift>u"));
        assert_eq!(
            menu_accel(&shell, "undo"),
            Some(Some("<Control><Shift>u".to_owned()))
        );
        assert_eq!(
            toolbar_tooltip(&shell, "undo").as_deref(),
            Some("Undo (Ctrl+Shift+U)")
        );
        assert!(!has_shortcut(&shell, "<Control>z"));
        assert!(has_shortcut(&shell, "<Control><Shift>u"));
        assert_eq!(
            capture_key_for_shell(&shell, z, ctrl),
            glib::Propagation::Stop
        );
        assert!(press(&shell, "<Control><Shift>u"));
        assert_eq!(undo_calls.get(), 1);

        // Preview and revert update the native chord guard reversibly.
        let preview = ui.snapshot().preview_reset("undo").unwrap();
        ui.preview(&preview);
        assert_eq!(
            capture_key_for_shell(&shell, z, ctrl),
            glib::Propagation::Proceed
        );
        assert!(!has_shortcut(&shell, "<Control>z"));
        assert!(!has_shortcut(&shell, "<Control><Shift>u"));
        assert_eq!(
            menu_accel(&shell, "undo"),
            Some(Some("<Control>z".to_owned()))
        );
        assert_eq!(ui.binding("undo").as_deref(), Some("<Control><Shift>u"));
        ui.revert_preview();
        assert_eq!(
            capture_key_for_shell(&shell, z, ctrl),
            glib::Propagation::Stop
        );
        assert!(has_shortcut(&shell, "<Control><Shift>u"));
        assert!(!has_shortcut(&shell, "<Control>z"));

        // After a clear or rebind, the view leaves Return to ordinary editing.
        ui.reset_all().unwrap();
        assert!(uses_default_smart_newline(&window));
        assert_eq!(
            capture_key_for_shell(&shell, gdk::Key::Return, none),
            glib::Propagation::Proceed
        );
        ui.clear("smart-newline").unwrap();
        assert_eq!(ui.binding("smart-newline"), None);
        assert_eq!(menu_accel(&shell, "smart-newline"), Some(None));
        assert!(!uses_default_smart_newline(&window));
        assert_eq!(
            capture_key_for_shell(&shell, gdk::Key::Return, none),
            glib::Propagation::Proceed
        );
        ui.rebind("smart-newline", "Ctrl+Shift+J").unwrap();
        assert_eq!(
            menu_accel(&shell, "smart-newline"),
            Some(Some("<Control><Shift>j".to_owned()))
        );
        assert!(has_shortcut(&shell, "<Control><Shift>j"));
        assert!(!uses_default_smart_newline(&window));
        assert_eq!(
            capture_key_for_shell(&shell, gdk::Key::Return, none),
            glib::Propagation::Proceed
        );
        let tab = shell.current().unwrap();
        tab.engine().load("fn main() {");
        let end = tab.engine().text().len();
        tab.engine().select(end..end).unwrap();
        assert!(press(&shell, "<Control><Shift>j"));
        pump();
        assert_eq!(tab.engine().text(), "fn main() {\n    \n}");

        window.destroy();
    });
}

#[test]
fn t093_live_existing_profile_native_overrides_capture_old_chords() {
    gtk_thread::run(|| {
        let window = gtk::Window::new();
        let shell = Shell::new(&window);
        let store = Rc::new(MemoryKeymapStore::with_entries([
            ("undo", ""),
            ("smart-newline", "Ctrl+Shift+J"),
        ]));
        let store_dyn: Rc<dyn KeymapStore> = store.clone();
        let ui = install(&shell, Some(store_dyn));
        shell.present();
        pump();

        let z = gdk::Key::from_name("z").expect("z key");
        let ctrl = gdk::ModifierType::CONTROL_MASK;
        let none = gdk::ModifierType::empty();
        assert_eq!(ui.binding("undo"), None);
        assert_eq!(
            ui.binding("smart-newline").as_deref(),
            Some("<Control><Shift>j")
        );
        assert!(!has_shortcut(&shell, "<Control>z"));
        assert!(has_shortcut(&shell, "<Control><Shift>j"));
        assert_eq!(menu_accel(&shell, "undo"), Some(None));
        assert_eq!(
            menu_accel(&shell, "smart-newline"),
            Some(Some("<Control><Shift>j".to_owned()))
        );
        assert_eq!(
            capture_key_for_shell(&shell, z, ctrl),
            glib::Propagation::Stop
        );
        assert_eq!(
            capture_key_for_shell(&shell, gdk::Key::Return, none),
            glib::Propagation::Proceed
        );
        assert!(!uses_default_smart_newline(&window));

        // Resetting one native action restores only its own GTK chord.
        ui.reset("undo").unwrap();
        assert_eq!(
            capture_key_for_shell(&shell, z, ctrl),
            glib::Propagation::Proceed
        );
        assert_eq!(
            capture_key_for_shell(&shell, gdk::Key::Return, none),
            glib::Propagation::Proceed
        );
        assert!(!uses_default_smart_newline(&window));
        assert!(!has_shortcut(&shell, "<Control>z"));
        assert_eq!(
            menu_accel(&shell, "undo"),
            Some(Some("<Control>z".to_owned()))
        );
        assert!(has_shortcut(&shell, "<Control><Shift>j"));
        window.destroy();
    });
}

#[test]
fn t093_registry_direct_actions_and_non_reserved_tool_defaults() {
    let registry = CommandRegistry::with_builtin();
    for (action, label, accel) in [
        (
            "syntax-highlighting",
            "Syntax Highlighting",
            "<Control><Alt>h",
        ),
        ("preferences", "Preferences…", "<Control>comma"),
    ] {
        let spec = registry.spec(action).unwrap();
        assert_eq!(spec.label.trim_start_matches('_'), label);
        assert_eq!(spec.binding.accelerator(), Some(accel));
        assert_eq!(spec.binding, crate::shell::Binding::Shell(accel));
    }

    let keymap = Keymap::from_registry(&registry);
    for (action, label, accel) in [
        (
            "syntax-highlighting",
            "Syntax Highlighting",
            "<Control><Alt>h",
        ),
        ("preferences", "Preferences…", "<Control>comma"),
    ] {
        let entry = keymap.entry(action).unwrap();
        assert_eq!(entry.label, label);
        assert_eq!(entry.default_accelerator.as_deref(), Some(accel));
        assert_eq!(entry.accelerator.as_deref(), Some(accel));
        assert!(!entry.default_native);
    }
    for (action, owner, owner_label) in [
        ("open", "syntax-highlighting", "Syntax Highlighting"),
        ("save", "preferences", "Preferences…"),
    ] {
        let accel = keymap.binding(owner).unwrap();
        match keymap.check_binding(Some(action), &accel) {
            Err(KeymapError::Conflict {
                owner_action,
                owner_label: label,
                ..
            }) => {
                assert_eq!(owner_action, owner);
                assert_eq!(label, owner_label);
            }
            other => panic!("expected conflict for {action} -> {accel}, got {other:?}"),
        }
    }

    let mut seen = std::collections::HashSet::new();
    for (action, accel) in registry.shell_accelerators() {
        let normalized = crate::shell::normalize_accel(accel).unwrap();
        assert!(
            seen.insert(normalized.clone()),
            "duplicate shortcut for {action}"
        );
        assert_eq!(
            desktop_reservation(&normalized),
            None,
            "{action} uses desktop-reserved {normalized}"
        );
    }
    for old in ["<Control><Alt>t", "<Control><Alt>d", "<Control><Alt>l"] {
        assert!(registry.resolve(old).is_none(), "{old} should be unused");
    }
    for (action, accel) in [
        ("timestamp-epoch-to-timestamp", "<Control><Shift><Alt>c"),
        ("diff-tabs", "<Control><Shift><Alt>n"),
        ("filter-log", "<Control><Shift><Alt>l"),
    ] {
        assert_eq!(
            registry.spec(action).unwrap().binding.accelerator(),
            Some(accel),
            "{action}"
        );
        assert_eq!(desktop_reservation(accel), None, "{action}");
    }
}

#[test]
fn t093_profile_overrides_and_reset_keep_viable_tool_defaults() {
    let registry = CommandRegistry::with_builtin();
    let mut keymap = Keymap::from_registry(&registry);
    let defaults = [
        ("timestamp-epoch-to-timestamp", "<Control><Shift><Alt>c"),
        ("diff-tabs", "<Control><Shift><Alt>n"),
        ("filter-log", "<Control><Shift><Alt>l"),
    ];
    for (action, accel) in defaults {
        assert_eq!(keymap.binding(action).as_deref(), Some(accel), "{action}");
        assert_eq!(desktop_reservation(accel), None, "{action}");
    }

    let store = MemoryKeymapStore::with_entries([
        ("timestamp-epoch-to-timestamp", "<Control><Alt>t"),
        ("diff-tabs", "<Control><Alt><Shift>x"),
        ("filter-log", ""),
        ("syntax-highlighting", "Ctrl+Shift+Alt+H"),
        ("preferences", "Ctrl+Banana"),
        ("open", "Ctrl+Comma"),
    ]);
    keymap.load_from(&store).unwrap();

    // The old reserved historical chord is ignored; the viable default stays.
    assert_eq!(
        keymap.binding("timestamp-epoch-to-timestamp").as_deref(),
        Some(defaults[0].1)
    );
    assert!(keymap.notices().iter().any(|notice| {
        notice.action == "timestamp-epoch-to-timestamp"
            && notice.message.contains("reserved by the desktop")
    }));
    // A valid explicit override and an explicit clear are preserved.
    assert_eq!(
        keymap.binding("diff-tabs").as_deref(),
        Some("<Control><Shift><Alt>x")
    );
    assert!(keymap.is_modified("diff-tabs"));
    assert_eq!(keymap.binding("filter-log"), None);
    assert!(keymap.entry("filter-log").unwrap().cleared);
    assert_eq!(
        keymap.binding("syntax-highlighting").as_deref(),
        Some("<Control><Shift><Alt>h")
    );
    // Invalid and conflicting saved overrides keep their built-in defaults.
    assert_eq!(
        keymap.binding("preferences").as_deref(),
        Some("<Control>comma")
    );
    assert!(keymap.notices().iter().any(|notice| {
        notice.action == "preferences" && notice.message.contains("not a valid keyboard shortcut")
    }));
    assert_eq!(keymap.binding("open").as_deref(), Some("<Control>o"));
    assert!(keymap
        .notices()
        .iter()
        .any(|notice| { notice.action == "open" && notice.message.contains("Preferences") }));

    keymap.reset("diff-tabs").unwrap();
    assert_eq!(keymap.binding("diff-tabs").as_deref(), Some(defaults[1].1));
    assert!(!keymap.is_modified("diff-tabs"));

    keymap.reset_all();
    for (action, accel) in defaults {
        assert_eq!(keymap.binding(action).as_deref(), Some(accel), "{action}");
        assert!(!keymap.is_modified(action), "{action}");
    }
    assert_eq!(
        keymap.binding("syntax-highlighting").as_deref(),
        Some("<Control><Alt>h")
    );
    assert_eq!(
        keymap.binding("preferences").as_deref(),
        Some("<Control>comma")
    );
    assert!(keymap.stored_overrides().is_empty());
}

#[test]
fn t093_named_gdk_keys_resolve_to_real_gtk_triggers() {
    gtk_thread::run(|| {
        let named = [
            ("Return", "return"),
            ("Enter", "return"),
            ("Tab", "tab"),
            ("space", "space"),
            ("Up", "up"),
            ("Down", "down"),
            ("Left", "left"),
            ("Right", "right"),
            ("Home", "home"),
            ("End", "end"),
            ("Page_Up", "page_up"),
            ("Page_Down", "page_down"),
            ("Delete", "delete"),
            ("BackSpace", "backspace"),
            ("Escape", "escape"),
            ("Insert", "insert"),
            ("Print", "print"),
            ("Menu", "menu"),
            ("bracketleft", "bracketleft"),
            ("bracketright", "bracketright"),
            ("slash", "slash"),
            ("backslash", "backslash"),
            ("period", "period"),
            ("comma", "comma"),
            ("minus", "minus"),
            ("plus", "plus"),
            ("equal", "equal"),
            ("semicolon", "semicolon"),
            ("apostrophe", "apostrophe"),
            ("grave", "grave"),
            ("KP_Enter", "kp_enter"),
            ("KP_Delete", "kp_delete"),
            ("KP_Home", "kp_home"),
            ("KP_End", "kp_end"),
            ("KP_Page_Up", "kp_page_up"),
            ("KP_Page_Down", "kp_page_down"),
            ("KP_Up", "kp_up"),
            ("KP_Down", "kp_down"),
            ("KP_Left", "kp_left"),
            ("KP_Right", "kp_right"),
            ("Pause", "pause"),
            ("Scroll_Lock", "scroll_lock"),
            ("Caps_Lock", "caps_lock"),
            ("Num_Lock", "num_lock"),
            ("F1", "f1"),
            ("F12", "f12"),
            ("F35", "f35"),
        ];
        assert!(parse_accelerator("Ctrl+F36").is_none());
        assert!(parse_accelerator("Ctrl+F0").is_none());
        for (input, canonical) in named {
            assert_eq!(
                parse_accelerator(input).as_deref(),
                Some(canonical),
                "{input}"
            );
            let chord = parse_accelerator(&format!("Ctrl+{input}")).unwrap();
            assert_eq!(chord, format!("<Control>{canonical}"), "{input}");
            let trigger = crate::shell::window::shortcut_trigger(&chord)
                .unwrap_or_else(|| panic!("missing GTK trigger for {input} ({chord})"));
            assert!(!trigger.to_str().is_empty(), "{input}");
        }
    });
}

#[test]
fn t093_live_named_gdk_keys_rebind_and_trigger_actions() {
    gtk_thread::run(|| {
        let window = gtk::Window::new();
        let shell = Shell::new(&window);
        let store = Rc::new(MemoryKeymapStore::new());
        let store_dyn: Rc<dyn KeymapStore> = store.clone();
        let ui = install(&shell, Some(store_dyn));
        let finds = counting_handler(&shell, "find");
        for (input, canonical, trigger, display) in [
            (
                "Ctrl+BackSpace",
                "<Control>backspace",
                "<Control>BackSpace",
                "Ctrl+BackSpace",
            ),
            (
                "Ctrl+Page_Up",
                "<Control>page_up",
                "<Control>Page_Up",
                "Ctrl+Page Up",
            ),
            (
                "Ctrl+Page Up",
                "<Control>page_up",
                "<Control>Page_Up",
                "Ctrl+Page Up",
            ),
            (
                "Ctrl+KP_Enter",
                "<Control>kp_enter",
                "<Control>KP_Enter",
                "Ctrl+KP_Enter",
            ),
        ] {
            ui.rebind("find", input).unwrap();
            assert_eq!(ui.binding("find").as_deref(), Some(canonical), "{input}");
            assert!(has_shortcut(&shell, trigger), "{trigger}");
            assert_eq!(menu_accel(&shell, "find"), Some(Some(trigger.to_owned())));
            assert_eq!(
                ui.entry("find").unwrap().display_accelerator().as_deref(),
                Some(display)
            );
            let before = finds.get();
            assert!(press(&shell, trigger), "{trigger}");
            assert_eq!(finds.get(), before + 1, "{trigger}");
        }
        let ctrl = gdk::ModifierType::CONTROL_MASK;
        assert_eq!(
            accelerator_from_key_event(gdk::Key::BackSpace, ctrl).as_deref(),
            Some("<Control>backspace")
        );
        assert_eq!(
            accelerator_from_key_event(gdk::Key::Page_Up, ctrl).as_deref(),
            Some("<Control>page_up")
        );
        assert_eq!(
            accelerator_from_key_event(gdk::Key::KP_Enter, ctrl).as_deref(),
            Some("<Control>kp_enter")
        );
        window.destroy();
    });
}

#[test]
fn t093_live_direct_actions_follow_keymap_metadata_and_behavior() {
    gtk_thread::run(|| {
        let window = gtk::Window::new();
        let shell = Shell::new(&window);
        crate::wiring::core::install_wiring(&shell);
        let wiring = crate::wiring::preferences::install_with_settings(
            &shell,
            rustpad_settings::config::Settings::default(),
        );
        shell.present();
        pump();
        let ui = wiring.keymap_ui();

        for (action, label, accel, display) in [
            (
                "syntax-highlighting",
                "Syntax Highlighting",
                "<Control><Alt>h",
                "Ctrl+Alt+H",
            ),
            ("preferences", "Preferences…", "<Control>comma", "Ctrl+,"),
        ] {
            let entry = ui.entry(action).unwrap();
            assert_eq!(entry.label, label);
            assert_eq!(entry.default_accelerator.as_deref(), Some(accel));
            assert_eq!(entry.accelerator.as_deref(), Some(accel));
            assert_eq!(entry.display_accelerator().as_deref(), Some(display));
            assert_eq!(menu_accel(&shell, action), Some(Some(accel.to_owned())));
            assert!(has_shortcut(&shell, accel));
        }

        // Conflicts are detected against the existing stateful/direct actions.
        let syntax_conflict = ui.rebind("open", "Ctrl+Alt+H").unwrap_err();
        assert!(matches!(
            syntax_conflict,
            KeymapError::Conflict { ref owner_action, ref owner_label, .. }
                if owner_action == "syntax-highlighting" && owner_label == "Syntax Highlighting"
        ));
        let preferences_conflict = ui.rebind("save", "Ctrl+Comma").unwrap_err();
        assert!(matches!(
            preferences_conflict,
            KeymapError::Conflict { ref owner_action, ref owner_label, .. }
                if owner_action == "preferences" && owner_label == "Preferences…"
        ));

        // The stateful syntax toggle still changes editor state and the direct
        // preferences action still opens the dialog through the same shortcut.
        let tab = shell.current().unwrap();
        assert!(tab.engine().buffer().is_highlight_syntax());
        assert!(press(&shell, "<Control><Alt>h"));
        assert!(!tab.engine().buffer().is_highlight_syntax());
        assert!(press(&shell, "<Control><Alt>h"));
        assert!(tab.engine().buffer().is_highlight_syntax());
        assert!(press(&shell, "<Control>comma"));
        pump();
        assert!(wiring.dialog().is_some());
        if let Some(dialog) = wiring.dialog() {
            dialog.cancel_and_close();
        }
        pump();

        wiring
            .rebind_shortcut("syntax-highlighting", "Ctrl+Shift+Alt+H")
            .unwrap();
        assert_eq!(
            menu_accel(&shell, "syntax-highlighting"),
            Some(Some("<Control><Shift><Alt>h".to_owned()))
        );
        assert!(!has_shortcut(&shell, "<Control><Alt>h"));
        assert!(has_shortcut(&shell, "<Control><Shift><Alt>h"));
        assert!(press(&shell, "<Control><Shift><Alt>h"));
        pump();
        assert!(!tab.engine().buffer().is_highlight_syntax());

        wiring
            .rebind_shortcut("preferences", "Ctrl+Shift+Alt+P")
            .unwrap();
        assert_eq!(
            menu_accel(&shell, "preferences"),
            Some(Some("<Control><Shift><Alt>p".to_owned()))
        );
        assert!(!has_shortcut(&shell, "<Control>comma"));
        assert!(has_shortcut(&shell, "<Control><Shift><Alt>p"));
        assert!(press(&shell, "<Control><Shift><Alt>p"));
        pump();
        assert!(wiring.dialog().is_some());
        if let Some(dialog) = wiring.dialog() {
            dialog.cancel_and_close();
        }
        pump();

        wiring.clear_shortcut("syntax-highlighting").unwrap();
        assert_eq!(menu_accel(&shell, "syntax-highlighting"), Some(None));
        assert!(!has_shortcut(&shell, "<Control><Shift><Alt>h"));
        wiring.reset_shortcut("syntax-highlighting").unwrap();
        assert_eq!(
            menu_accel(&shell, "syntax-highlighting"),
            Some(Some("<Control><Alt>h".to_owned()))
        );
        assert!(has_shortcut(&shell, "<Control><Alt>h"));
        wiring.reset_shortcut("preferences").unwrap();
        assert_eq!(
            wiring.shortcut_binding("preferences").as_deref(),
            Some("<Control>comma")
        );
        assert_eq!(
            menu_accel(&shell, "preferences"),
            Some(Some("<Control>comma".to_owned()))
        );
        assert!(has_shortcut(&shell, "<Control>comma"));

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
