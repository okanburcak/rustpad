//! Optional shell integration for the folder workspace panel (T062).
//!
//! [`install`] derives a root from the active file's folder (or the current
//! directory), [`install_at`] takes an explicit folder, and [`install_with`]
//! accepts enumeration options for tests. The panel is placed beside the tab
//! host in a horizontal `GtkPaned` when the shell's root layout allows it, and
//! falls back to `Shell::add_panel` otherwise. Actions are registered as plain
//! `win.*` actions when the shared registry does not already know them, so the
//! coordinator can later move them into the common registry without changing
//! the panel.

use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

use gtk::gio;
use gtk::prelude::*;

use crate::ports::StatusKind;
use crate::shell::Shell;

use super::model::{EnumerationOptions, WorkspaceError};
use super::panel::WorkspacePanel;

/// Toggle the collapsible folder panel.
pub const TOGGLE_ACTION: &str = "workspace-toggle";
/// Reload the root and expanded directories.
pub const REFRESH_ACTION: &str = "workspace-refresh";
/// Expand and select the active tab's file in the folder tree.
pub const REVEAL_ACTION: &str = "workspace-reveal-active";
/// Open the selected tree row in a tab.
pub const OPEN_SELECTED_ACTION: &str = "workspace-open-selected";
/// Alias wording for opening the selected tree row.
pub const OPEN_IN_TAB_ACTION: &str = "workspace-open-in-tab";
/// Toggle hidden dot-files in the tree.
pub const HIDDEN_ACTION: &str = "workspace-toggle-hidden";

const ALIASES: [(&str, &str); 9] = [
    ("toggle-workspace-panel", TOGGLE_ACTION),
    ("refresh-workspace", REFRESH_ACTION),
    ("workspace-reveal-active-file", REVEAL_ACTION),
    ("reveal-active-file", REVEAL_ACTION),
    ("open-workspace-selected", OPEN_SELECTED_ACTION),
    (OPEN_IN_TAB_ACTION, OPEN_SELECTED_ACTION),
    ("open-in-tab", OPEN_SELECTED_ACTION),
    ("toggle-hidden-files", HIDDEN_ACTION),
    ("workspace-toggle-hidden-files", HIDDEN_ACTION),
];

/// Live folder panel attached to one shell window.
pub struct WorkspaceWiring {
    shell: Weak<Shell>,
    panel: WorkspacePanel,
}

impl WorkspaceWiring {
    pub fn panel(&self) -> &WorkspacePanel {
        &self.panel
    }

    pub fn set_open_handler(&self, handler: impl Fn(&Path) -> Result<(), String> + 'static) {
        self.panel.set_open_handler(handler);
    }

    pub fn refresh(&self) {
        self.panel.refresh();
    }

    pub fn toggle_hidden(&self) {
        self.panel.toggle_hidden();
    }

    /// Reveal the current tab's file. Reporting goes to both the panel status
    /// and the shell status line.
    pub fn reveal_active(&self) -> Result<(), WorkspaceError> {
        let Some(shell) = self.shell.upgrade() else {
            return Err(WorkspaceError::NoActiveFile);
        };
        let Some(path) = shell.current().and_then(|tab| tab.path()) else {
            shell.show_status(StatusKind::Error, "No active file to reveal");
            return Err(WorkspaceError::NoActiveFile);
        };
        match self.panel.reveal_active_file(&path) {
            Ok(()) => {
                shell.show_status(StatusKind::Info, format!("Revealed {}", path.display()));
                Ok(())
            }
            Err(error) => {
                shell.show_status(
                    StatusKind::Error,
                    format!("Could not reveal {}: {error}", path.display()),
                );
                Err(error)
            }
        }
    }

    pub fn open_selected(&self) -> Result<(), String> {
        let result = self.panel.open_selected();
        if let Err(error) = &result {
            if let Some(shell) = self.shell.upgrade() {
                shell.show_status(StatusKind::Error, error.clone());
            }
        }
        result
    }

    /// Validate and open one path through the real shell, reporting failures
    /// on both the panel and the shell status line.
    pub fn open_in_tab(&self, path: &Path) -> Result<(), String> {
        let result = self.panel.open_in_tab(path);
        if let Err(error) = &result {
            if let Some(shell) = self.shell.upgrade() {
                shell.show_status(StatusKind::Error, error.clone());
            }
        }
        result
    }

    /// Alias for [`WorkspaceWiring::reveal_active`].
    pub fn reveal_active_file(&self) -> Result<(), WorkspaceError> {
        self.reveal_active()
    }

    /// Run one of this module's actions by name (with or without `win.`).
    pub fn run_action(&self, action: &str) {
        let action = action.strip_prefix("win.").unwrap_or(action);
        let canonical = ALIASES
            .iter()
            .find(|(alias, _)| *alias == action)
            .map(|(_, canonical)| *canonical)
            .unwrap_or(action);
        match canonical {
            TOGGLE_ACTION => self.panel.toggle_collapsed(),
            REFRESH_ACTION => self.panel.refresh(),
            REVEAL_ACTION => {
                let _ = self.reveal_active();
            }
            OPEN_SELECTED_ACTION => {
                let _ = self.open_selected();
            }
            HIDDEN_ACTION => self.panel.toggle_hidden(),
            _ => {}
        }
    }

    fn install_handlers(self: &Rc<Self>, shell: &Rc<Shell>) {
        let mut names: Vec<&'static str> = vec![
            TOGGLE_ACTION,
            REFRESH_ACTION,
            REVEAL_ACTION,
            OPEN_SELECTED_ACTION,
            HIDDEN_ACTION,
        ];
        for (alias, _) in ALIASES {
            names.push(alias);
        }
        for name in names {
            if shell.registry().spec(name).is_some() {
                let wiring = Rc::clone(self);
                let action = name.to_owned();
                let handler = Rc::new(move || wiring.run_action(&action));
                let _ = shell.registry().set_handler(name, handler);
            } else if shell.actions().lookup_action(name).is_none() {
                let gio_action = gio::SimpleAction::new(name, None);
                let wiring = Rc::clone(self);
                let action = name.to_owned();
                gio_action.connect_activate(move |_, _| wiring.run_action(&action));
                shell.actions().add_action(&gio_action);
            }
        }
        add_panel_menu_item(shell);
    }
}

fn add_panel_menu_item(shell: &Shell) {
    let menu = shell.panels_menu();
    let action = format!("win.{TOGGLE_ACTION}");
    for index in 0..menu.n_items() {
        let present = menu
            .item_attribute_value(index, "action", None)
            .is_some_and(|existing| existing.str() == Some(action.as_str()));
        if present {
            return;
        }
    }
    let item = gio::MenuItem::new(Some("_Folder Panel"), Some(action.as_str()));
    menu.append_item(&item);
}

fn attach_side_panel(shell: &Shell, panel: &WorkspacePanel) {
    let Some(root) = shell
        .window()
        .child()
        .and_then(|child| child.downcast::<gtk::Box>().ok())
    else {
        shell.add_panel(panel.widget());
        return;
    };
    let notebook: gtk::Widget = shell.tabs().notebook().clone().upcast();
    let mut children = Vec::new();
    let mut child = root.first_child();
    while let Some(widget) = child {
        child = widget.next_sibling();
        children.push(widget);
    }
    if !children.iter().any(|widget| *widget == notebook) {
        shell.add_panel(panel.widget());
        return;
    }
    for widget in &children {
        root.remove(widget);
    }
    let paned = gtk::Paned::new(gtk::Orientation::Horizontal);
    paned.set_start_child(Some(panel.widget()));
    paned.set_end_child(Some(&notebook));
    paned.set_position(240);
    paned.set_vexpand(true);
    for widget in children {
        if widget == notebook {
            root.append(&paned);
        } else {
            root.append(&widget);
        }
    }
}

/// Install a workspace panel rooted at the active file's folder, or at the
/// current working directory when no file tab is active.
pub fn install(shell: &Rc<Shell>) -> Rc<WorkspaceWiring> {
    let root = shell
        .current()
        .and_then(|tab| tab.path())
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    install_at(shell, root)
}

/// Install a workspace panel rooted at `root` with default safeguards.
pub fn install_at(shell: &Rc<Shell>, root: impl AsRef<Path>) -> Rc<WorkspaceWiring> {
    install_with(shell, root, EnumerationOptions::default())
}

/// Install a workspace panel rooted at `root` with explicit enumeration
/// bounds. The open callback delegates to the real `Shell::open_path`, so
/// opened files go through the product storage and tab host.
pub fn install_with(
    shell: &Rc<Shell>,
    root: impl AsRef<Path>,
    options: EnumerationOptions,
) -> Rc<WorkspaceWiring> {
    let panel = WorkspacePanel::with_options(root, options);
    let weak_shell = Rc::downgrade(shell);
    panel.set_open_handler(move |path| {
        let Some(shell) = weak_shell.upgrade() else {
            return Err("the window was closed".to_owned());
        };
        shell.open_path(path).map(|_| ())
    });
    let wiring = Rc::new(WorkspaceWiring {
        shell: Rc::downgrade(shell),
        panel,
    });
    wiring.install_handlers(shell);
    attach_side_panel(shell, &wiring.panel);
    wiring
}
