//! Optional shell integration for recent files and Reopen Closed (T057).
//!
//! [`install`] attaches the persisted default recent-file list to a live
//! [`Shell`]. For existing registry commands it installs handlers; for actions
//! the shared registry does not yet know about it adds plain `gio::SimpleAction`
//! actions directly to the shell's `win` action group, so
//! `window.activate_action("win.reopen-closed", None)` works even before the
//! coordinator adds the static menu/shortcut specs. [`install_with`] accepts
//! an injected [`Recents`] (used by tests with a temporary store path).

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

use gtk::gio;
use gtk::prelude::*;

use crate::ports::StatusKind;
use crate::shell::{Shell, Tab};

use super::{
    is_available, recent_file_action, recent_file_index, Recents, ReopenError,
    CLEAR_RECENTS_ACTION, REMOVE_MISSING_RECENTS_ACTION, REOPEN_CLOSED_ACTION,
};

/// Live recent-files state attached to one shell window.
pub struct RecentsWiring {
    shell: Weak<Shell>,
    recents: RefCell<Recents>,
}

impl RecentsWiring {
    /// Load the default persisted list and install the command handlers.
    pub fn install(shell: &Rc<Shell>) -> Rc<Self> {
        install_with(shell, Recents::load_default())
    }

    /// Snapshot of the current recent-files state.
    pub fn recents(&self) -> Recents {
        self.recents.borrow().clone()
    }

    pub fn entries(&self) -> Vec<PathBuf> {
        self.recents.borrow().entries()
    }

    pub fn store_path(&self) -> Option<PathBuf> {
        self.recents
            .borrow()
            .recent()
            .store_path()
            .map(Path::to_path_buf)
    }

    /// Note a successful open / Save As. Moves the path to the front and
    /// persists the list.
    pub fn note_opened(&self, path: &Path) -> bool {
        self.recents.borrow_mut().record(path)
    }

    /// Remember a file before/when its tab is closed for Reopen Closed.
    pub fn note_closed(&self, path: &Path) -> bool {
        self.recents.borrow_mut().record_closed(path)
    }

    /// Open a path through the real shell, recording it only after success.
    pub fn open_path(&self, path: &Path) -> Result<Rc<Tab>, String> {
        let shell = self
            .shell
            .upgrade()
            .ok_or_else(|| "the window was closed".to_owned())?;
        let tab = shell.open_path(path)?;
        self.note_opened(path);
        Ok(tab)
    }

    /// Open the recent entry at `index`, moving it to the front on success.
    pub fn open_recent(&self, index: usize) -> Result<Rc<Tab>, String> {
        let path = self.recents.borrow().entries().get(index).cloned();
        let Some(path) = path else {
            let message = "No such recent file".to_owned();
            if let Some(shell) = self.shell.upgrade() {
                shell.show_status(StatusKind::Error, message.clone());
            }
            return Err(message);
        };
        let shell = self
            .shell
            .upgrade()
            .ok_or_else(|| "the window was closed".to_owned())?;
        let tab = shell.open_path(&path)?;
        self.note_opened(&path);
        Ok(tab)
    }

    /// Reopen the newest available closed file. Unavailable closed entries are
    /// skipped; opening failures are reported without losing the recent list.
    pub fn reopen_closed(&self) -> Result<PathBuf, ReopenError> {
        let Some(shell) = self.shell.upgrade() else {
            return Err(ReopenError::NothingToReopen {
                skipped: Vec::new(),
            });
        };
        let mut skipped = Vec::new();
        let result = loop {
            let closed = self.recents.borrow_mut().take_closed();
            let Some(closed) = closed else {
                break Err(ReopenError::NothingToReopen { skipped });
            };
            if !is_available(&closed.path) {
                skipped.push(closed.path);
                continue;
            }
            match shell.open_path(&closed.path) {
                Ok(_) => {
                    self.recents.borrow_mut().record(&closed.path);
                    break Ok(closed.path);
                }
                Err(error) => {
                    break Err(ReopenError::OpenFailed {
                        path: closed.path,
                        error,
                    });
                }
            }
        };
        match &result {
            Ok(path) => {
                shell.show_status(StatusKind::Info, format!("Reopened {}", path.display()));
            }
            Err(ReopenError::NothingToReopen { skipped }) if skipped.is_empty() => {
                shell.show_status(StatusKind::Info, "No closed files to reopen");
            }
            Err(ReopenError::NothingToReopen { skipped }) => {
                shell.show_status(
                    StatusKind::Info,
                    format!(
                        "No available closed files to reopen ({} skipped)",
                        skipped.len()
                    ),
                );
            }
            Err(ReopenError::OpenFailed { path, error }) => {
                shell.show_status(
                    StatusKind::Error,
                    format!("Could not reopen {}: {error}", path.display()),
                );
            }
        }
        result
    }

    /// Forget recent entries whose files are unavailable.
    pub fn remove_missing(&self) -> Vec<PathBuf> {
        let removed = self.recents.borrow_mut().remove_missing();
        if let Some(shell) = self.shell.upgrade() {
            let message = match removed.len() {
                0 => "No missing recent files".to_owned(),
                1 => "Removed 1 missing recent file".to_owned(),
                count => format!("Removed {count} missing recent files"),
            };
            shell.show_status(StatusKind::Info, message);
        }
        removed
    }

    /// Forget every recent file and persist the empty history.
    pub fn clear_recent_files(&self) {
        self.recents.borrow_mut().clear();
        if let Some(shell) = self.shell.upgrade() {
            shell.show_status(StatusKind::Info, "Recent files cleared");
        }
    }

    /// Run one of the recent/reopen actions by its registry name.
    pub fn run_action(&self, action: &str) {
        if action == REOPEN_CLOSED_ACTION {
            let _ = self.reopen_closed();
        } else if action == CLEAR_RECENTS_ACTION {
            self.clear_recent_files();
        } else if action == REMOVE_MISSING_RECENTS_ACTION {
            let _ = self.remove_missing();
        } else if let Some(index) = recent_file_index(action) {
            let _ = self.open_recent(index);
        }
    }

    fn install_handlers(self: &Rc<Self>, shell: &Rc<Shell>) {
        let mut actions: Vec<String> = vec![
            REOPEN_CLOSED_ACTION.to_owned(),
            CLEAR_RECENTS_ACTION.to_owned(),
            REMOVE_MISSING_RECENTS_ACTION.to_owned(),
        ];
        let limit = self.recents.borrow().limit();
        for index in 0..limit {
            actions.push(recent_file_action(index));
        }
        for action in actions {
            let wiring = Rc::clone(self);
            let name = action.clone();
            if shell.registry().spec(&action).is_some() {
                let handler = Rc::new(move || wiring.run_action(&name));
                let _ = shell.registry().set_handler(&action, handler);
            } else if shell.actions().lookup_action(&action).is_none() {
                let gio_action = gio::SimpleAction::new(action.as_str(), None);
                gio_action.connect_activate(move |_, _| wiring.run_action(&name));
                shell.actions().add_action(&gio_action);
            }
        }
    }
}

/// Install the default persisted recent list into `shell`.
pub fn install(shell: &Rc<Shell>) -> Rc<RecentsWiring> {
    install_with(shell, Recents::load_default())
}

/// Install an injected [`Recents`] into `shell`. Useful for tests or for the
/// coordinator's session wiring.
pub fn install_with(shell: &Rc<Shell>, recents: Recents) -> Rc<RecentsWiring> {
    let wiring = Rc::new(RecentsWiring {
        shell: Rc::downgrade(shell),
        recents: RefCell::new(recents),
    });
    wiring.install_handlers(shell);
    wiring
}
