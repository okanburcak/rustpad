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

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

use gtk::gio;
use gtk::prelude::*;

use crate::ports::StatusKind;
use crate::session::SessionRuntime;
use crate::shell::Shell;

use super::model::{EnumerationOptions, WorkspaceError};
use super::panel::WorkspacePanel;

/// Show or hide the entire folder panel.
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
/// Choose a different folder root for the folder panel.
pub const OPEN_FOLDER_ACTION: &str = "workspace-open-folder";
/// Aliases for changing the workspace root folder.
pub const CHANGE_ROOT_ACTION: &str = "workspace-change-root";

const ALIASES: [(&str, &str); 12] = [
    ("toggle-workspace-panel", TOGGLE_ACTION),
    ("refresh-workspace", REFRESH_ACTION),
    ("workspace-reveal-active-file", REVEAL_ACTION),
    ("reveal-active-file", REVEAL_ACTION),
    ("open-workspace-selected", OPEN_SELECTED_ACTION),
    (OPEN_IN_TAB_ACTION, OPEN_SELECTED_ACTION),
    ("open-in-tab", OPEN_SELECTED_ACTION),
    ("toggle-hidden-files", HIDDEN_ACTION),
    ("workspace-toggle-hidden-files", HIDDEN_ACTION),
    ("open-folder", OPEN_FOLDER_ACTION),
    ("open-workspace-folder", OPEN_FOLDER_ACTION),
    (CHANGE_ROOT_ACTION, OPEN_FOLDER_ACTION),
];

/// Live folder panel attached to one shell window.
pub struct WorkspaceWiring {
    shell: Weak<Shell>,
    panel: WorkspacePanel,
    chooser: RefCell<Option<gtk::FileChooserNative>>,
    /// True for the default panel until the user or saved session picks a
    /// root; opening a file then roots the panel at that file's folder.
    auto_follow: Cell<bool>,
    visibility_before_restore: Cell<Option<bool>>,
}

impl WorkspaceWiring {
    pub fn panel(&self) -> &WorkspacePanel {
        &self.panel
    }

    pub(crate) fn restore_panel_visibility(&self, hidden: bool, runtime: &SessionRuntime) {
        let hidden = self.visibility_before_restore.take().unwrap_or(hidden);
        runtime.set_folder_panel_hidden(hidden);
        self.panel.set_collapsed(hidden);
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

    /// Change the folder root without touching persisted state (used while
    /// restoring the saved session).
    pub fn apply_root(&self, root: impl AsRef<Path>) -> Result<(), WorkspaceError> {
        self.panel.set_root(root)?;
        self.auto_follow.set(false);
        if let Some(shell) = self.shell.upgrade() {
            shell.set_workspace_root(Some(self.panel.root()));
        }
        Ok(())
    }

    /// While the default panel has no chosen root, follow the folder of the
    /// first file opened in the window.
    pub fn follow_active_file(&self, path: &Path) {
        if !self.auto_follow.get() {
            return;
        }
        let Some(parent) = path.parent() else {
            return;
        };
        if self.panel.root().as_path() == parent {
            return;
        }
        if self.panel.set_root(parent).is_ok() {
            self.auto_follow.set(false);
            if let Some(shell) = self.shell.upgrade() {
                shell.set_workspace_root(Some(self.panel.root()));
            }
        }
    }

    /// Change the folder root and record it in the session state.
    pub fn set_root(&self, root: impl AsRef<Path>) -> Result<(), WorkspaceError> {
        match self.apply_root(root) {
            Ok(()) => {
                if let Some(shell) = self.shell.upgrade() {
                    shell.show_status(
                        StatusKind::Info,
                        format!("Folder workspace: {}", self.panel.root().display()),
                    );
                    shell.schedule_state_after_change();
                }
                Ok(())
            }
            Err(error) => {
                if let Some(shell) = self.shell.upgrade() {
                    shell.show_status(StatusKind::Error, format!("Could not open folder: {error}"));
                }
                Err(error)
            }
        }
    }

    /// Open the native folder chooser and make the selected folder the panel
    /// root. A selected folder is validated before the panel changes.
    pub fn choose_folder(&self) {
        if self.chooser.borrow().is_some() {
            return;
        }
        let Some(shell) = self.shell.upgrade() else {
            return;
        };
        let chooser = gtk::FileChooserNative::new(
            Some("Open Folder"),
            Some(shell.window()),
            gtk::FileChooserAction::SelectFolder,
            Some("_Open"),
            Some("_Cancel"),
        );
        chooser.set_modal(true);
        let weak_shell = self.shell.clone();
        chooser.connect_response(move |chooser, response| {
            let Some(shell) = weak_shell.upgrade() else {
                return;
            };
            if let Some(wiring) = shell.workspace() {
                wiring.chooser.borrow_mut().take();
                if response == gtk::ResponseType::Accept {
                    match chooser.file().and_then(|file| file.path()) {
                        Some(path) => {
                            let _ = wiring.set_root(&path);
                        }
                        None => shell.show_status(
                            StatusKind::Error,
                            "Choose a local folder for the folder workspace",
                        ),
                    }
                } else {
                    shell.show_status(StatusKind::Info, "Open folder cancelled");
                }
            }
            shell.focus_editor();
        });
        *self.chooser.borrow_mut() = Some(chooser.clone());
        chooser.show();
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
            OPEN_FOLDER_ACTION => self.choose_folder(),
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
            OPEN_FOLDER_ACTION,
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
    for (label, action) in [
        ("_Folder Panel", TOGGLE_ACTION),
        ("Open _Folder…", OPEN_FOLDER_ACTION),
        ("_Refresh Folder", REFRESH_ACTION),
        ("Reveal _Active File", REVEAL_ACTION),
        ("_Hidden Files", HIDDEN_ACTION),
    ] {
        let detailed = format!("win.{action}");
        let present = (0..menu.n_items()).any(|index| {
            menu.item_attribute_value(index, "action", None)
                .is_some_and(|existing| existing.str() == Some(detailed.as_str()))
        });
        if !present {
            let item = gio::MenuItem::new(Some(label), Some(detailed.as_str()));
            menu.append_item(&item);
        }
    }
}

/// Install a workspace panel rooted at the active file's folder, or at the
/// current working directory when no file tab is active. The default panel
/// follows the first file opened while no saved root has been restored.
pub fn install(shell: &Rc<Shell>) -> Rc<WorkspaceWiring> {
    let root = shell
        .current()
        .and_then(|tab| tab.path())
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    install_mode(shell, root, EnumerationOptions::default(), true)
}

/// Install a workspace panel rooted at `root` with default safeguards.
pub fn install_at(shell: &Rc<Shell>, root: impl AsRef<Path>) -> Rc<WorkspaceWiring> {
    install_with(shell, root, EnumerationOptions::default())
}

/// Install a workspace panel rooted at `root` with explicit enumeration
/// bounds. The open callback delegates to the real `Shell::open_path_routed`, so
/// opened files go through the product storage and tab host.
pub fn install_with(
    shell: &Rc<Shell>,
    root: impl AsRef<Path>,
    options: EnumerationOptions,
) -> Rc<WorkspaceWiring> {
    install_mode(shell, root, options, false)
}

fn install_mode(
    shell: &Rc<Shell>,
    root: impl AsRef<Path>,
    options: EnumerationOptions,
    auto_follow: bool,
) -> Rc<WorkspaceWiring> {
    // Production panels share the performance wiring's bounded job scheduler
    // and JobsUi activities. Direct callers without performance wiring still
    // get a bounded standalone scheduler from the panel constructor.
    let panel = match shell.performance() {
        Some(performance) => WorkspacePanel::with_scheduler_and_jobs(
            root,
            options,
            performance.scheduler().clone(),
            Some(performance.jobs_ui().clone()),
        ),
        None => WorkspacePanel::with_options(root, options),
    };
    let weak_shell = Rc::downgrade(shell);
    panel.set_open_handler(move |path| {
        let Some(shell) = weak_shell.upgrade() else {
            return Err("the window was closed".to_owned());
        };
        // Reuse the explicit encoding remembered for this path (for example a
        // Windows-1254 file opened earlier) so the folder panel does not fall
        // back to strict UTF-8 auto-detection and lose it.
        let encoding = shell
            .recents()
            .and_then(|recents| recents.encoding_for(path));
        // T091 policy: viewer for large files, background open with
        // progress/Cancel for ordinary files above the synchronous limit.
        shell.open_path_routed(path, encoding).map(|_| ())
    });
    let wiring = Rc::new(WorkspaceWiring {
        shell: Rc::downgrade(shell),
        panel,
        chooser: RefCell::default(),
        auto_follow: Cell::new(auto_follow),
        visibility_before_restore: Cell::default(),
    });
    if let Some(hidden) = shell
        .session()
        .and_then(|runtime| runtime.folder_panel_hidden())
    {
        wiring.panel.set_collapsed(hidden);
    }
    let weak = Rc::downgrade(&wiring);
    wiring.panel.widget().connect_visible_notify(move |widget| {
        let Some(wiring) = weak.upgrade() else {
            return;
        };
        let hidden = !widget.is_visible();
        let Some(shell) = wiring.shell.upgrade() else {
            return;
        };
        let Some((runtime, previous)) = shell.session().and_then(|runtime| {
            runtime
                .folder_panel_hidden()
                .map(|previous| (runtime, previous))
        }) else {
            wiring.visibility_before_restore.set(Some(hidden));
            return;
        };
        if previous != hidden {
            runtime.set_folder_panel_hidden(hidden);
            shell.schedule_state_after_change();
        }
    });
    wiring.install_handlers(shell);
    shell.attach_workspace_panel(wiring.panel.widget());
    if !auto_follow {
        shell.set_workspace_root(Some(wiring.panel.root()));
    }
    wiring
}
