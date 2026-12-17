//! Split-view actions and read-only guards for the file-mode wiring.

use std::rc::Rc;

use gtk::prelude::MenuModelExt;
use rustpad_editor::split::SplitOrientation;

use crate::ports::StatusKind;
use crate::shell::Shell;

use super::add_action;

/// Split the current document horizontally (side by side).
pub const SPLIT_HORIZONTAL: &str = "split-horizontal";
/// Split the current document vertically (top and bottom).
pub const SPLIT_VERTICAL: &str = "split-vertical";
/// Close the secondary pane (alias of unsplit).
pub const CLOSE_SPLIT: &str = "close-split";
/// Close the focused pane when split.
pub const CLOSE_PANE: &str = "close-pane";
/// Toggle horizontal split.
pub const TOGGLE_SPLIT_HORIZONTAL: &str = "toggle-split-horizontal";
/// Toggle vertical split.
pub const TOGGLE_SPLIT_VERTICAL: &str = "toggle-split-vertical";

pub fn install_views(shell: &Rc<Shell>) {
    add_action(shell, SPLIT_HORIZONTAL, |shell| {
        split_current(shell, SplitOrientation::Horizontal)
    });
    add_action(shell, SPLIT_VERTICAL, |shell| {
        split_current(shell, SplitOrientation::Vertical)
    });
    add_action(shell, TOGGLE_SPLIT_HORIZONTAL, |shell| {
        if shell.current().is_some_and(|tab| tab.is_split()) {
            unsplit_current(shell);
        } else {
            split_current(shell, SplitOrientation::Horizontal);
        }
    });
    add_action(shell, TOGGLE_SPLIT_VERTICAL, |shell| {
        if shell.current().is_some_and(|tab| tab.is_split()) {
            unsplit_current(shell);
        } else {
            split_current(shell, SplitOrientation::Vertical);
        }
    });
    add_action(shell, CLOSE_SPLIT, unsplit_current);
    add_action(shell, "unsplit", unsplit_current);
    add_action(shell, "split-toggle", |shell| {
        if shell.current().is_some_and(|tab| tab.is_split()) {
            unsplit_current(shell);
        } else {
            split_current(shell, SplitOrientation::Horizontal);
        }
    });
    add_action(shell, CLOSE_PANE, |shell| {
        let Some(tab) = shell.current() else {
            return;
        };
        if tab.close_focused_pane() {
            shell.show_status(StatusKind::Info, "Closed split pane");
            shell.tabs().changed();
            shell.schedule_state_after_change();
            shell.focus_editor();
        } else {
            shell.show_status(StatusKind::Info, "The view is not split");
        }
    });
    install_view_menu(shell);
}

/// Add View > Split with the real split/close actions.
fn install_view_menu(shell: &Shell) {
    let Some(view_menu) = super::slot_menu(shell, crate::shell::MenuSlot::View) else {
        return;
    };
    for index in 0..view_menu.n_items() {
        let present = view_menu
            .item_attribute_value(index, "label", None)
            .and_then(|value| value.str().map(str::to_owned))
            .is_some_and(|label| label.trim_start_matches('_') == "Split");
        if present {
            return;
        }
    }
    let split_menu = gtk::gio::Menu::new();
    let horizontal = format!("win.{SPLIT_HORIZONTAL}");
    let vertical = format!("win.{SPLIT_VERTICAL}");
    let close_split = format!("win.{CLOSE_SPLIT}");
    let close_pane = format!("win.{CLOSE_PANE}");
    split_menu.append(Some("Split _Horizontally"), Some(horizontal.as_str()));
    split_menu.append(Some("Split _Vertically"), Some(vertical.as_str()));
    split_menu.append(Some("_Close Split"), Some(close_split.as_str()));
    split_menu.append(Some("Close _Pane"), Some(close_pane.as_str()));
    view_menu.append_submenu(Some("_Split"), &split_menu);
}

fn split_current(shell: &Rc<Shell>, orientation: SplitOrientation) {
    let Some(tab) = shell.current() else {
        return;
    };
    match tab.split(orientation) {
        Ok(()) => {
            shell.show_status(StatusKind::Info, "Split view opened");
            shell.tabs().changed();
            shell.schedule_state_after_change();
            shell.focus_editor();
        }
        Err(error) => shell.show_status(StatusKind::Error, error),
    }
}

fn unsplit_current(shell: &Rc<Shell>) {
    let Some(tab) = shell.current() else {
        return;
    };
    if tab.unsplit() {
        shell.show_status(StatusKind::Info, "Split view closed");
        shell.tabs().changed();
        shell.schedule_state_after_change();
        shell.focus_editor();
    } else {
        shell.show_status(StatusKind::Info, "The view is not split");
    }
}
