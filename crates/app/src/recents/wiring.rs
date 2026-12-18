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

use crate::encoding::Encoding;
use crate::ports::StatusKind;
use crate::shell::{Shell, Tab};

use super::{
    display_label, is_available, recent_file_action, recent_file_index, Recents, ReopenError,
    CLEAR_RECENTS_ACTION, REMOVE_MISSING_RECENTS_ACTION, REOPEN_CLOSED_ACTION,
};

/// Live recent-files state attached to one shell window.
pub struct RecentsWiring {
    shell: Weak<Shell>,
    recents: RefCell<Recents>,
    /// File > Open Recent submenu, refreshed from the current list.
    recent_menu: RefCell<Option<gio::Menu>>,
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
    /// persists the list, preserving any remembered encoding.
    pub fn note_opened(&self, path: &Path) -> bool {
        let recorded = self.recents.borrow_mut().record(path);
        self.refresh_recent_menu();
        recorded
    }

    /// Note a successful open / Save As with the codec encoding used.
    /// Auto-detected BOM codecs are not remembered as explicit codecs.
    pub fn note_opened_with_encoding(&self, path: &Path, encoding: Option<Encoding>) -> bool {
        let recorded = self
            .recents
            .borrow_mut()
            .record_with_encoding(path, encoding);
        self.refresh_recent_menu();
        recorded
    }

    /// The codec encoding remembered for `path`, if any.
    pub fn encoding_for(&self, path: &Path) -> Option<Encoding> {
        self.recents.borrow().encoding_for(path)
    }

    /// Remember a file before/when its tab is closed for Reopen Closed.
    pub fn note_closed(&self, path: &Path) -> bool {
        let encoding = self.recents.borrow().encoding_for(path);
        self.note_closed_with_encoding(path, encoding)
    }

    /// Remember a closed tab together with the encoding it was decoded with.
    pub fn note_closed_with_encoding(&self, path: &Path, encoding: Option<Encoding>) -> bool {
        let recorded = self
            .recents
            .borrow_mut()
            .record_closed_with_encoding(path, encoding);
        self.refresh_recent_menu();
        recorded
    }

    /// Open a path through the real shell, recording it only after success and
    /// reusing the encoding remembered for it when available.
    pub fn open_path(&self, path: &Path) -> Result<Rc<Tab>, String> {
        let shell = self
            .shell
            .upgrade()
            .ok_or_else(|| "the window was closed".to_owned())?;
        let encoding = self.recents.borrow().encoding_for(path);
        let tab = shell.open_path_routed(path, encoding)?;
        shell.show_tab(&tab);
        shell.focus_editor();
        self.note_routed_open(&shell, &tab, path);
        Ok(tab)
    }

    /// Record a successful open. A background open is recorded by the shell
    /// when its decoded document is installed (with the real encoding); a
    /// failed or cancelled background open is never recorded.
    fn note_routed_open(&self, shell: &Shell, tab: &Tab, path: &Path) {
        if shell.is_open_pending(tab) {
            return;
        }
        self.note_opened_with_encoding(path, Some(tab.document_encoding().decoded_as()));
    }

    /// Open the recent entry at `index`, moving it to the front on success.
    pub fn open_recent(&self, index: usize) -> Result<Rc<Tab>, String> {
        let entry = {
            let recents = self.recents.borrow();
            recents
                .entries()
                .into_iter()
                .nth(index)
                .map(|path| (recents.encoding_for(&path), path))
        };
        let Some((encoding, path)) = entry else {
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
        let tab = shell.open_path_routed(&path, encoding)?;
        shell.show_tab(&tab);
        shell.focus_editor();
        self.note_routed_open(&shell, &tab, &path);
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
            match shell.open_path_routed(&closed.path, closed.encoding) {
                Ok(tab) => {
                    shell.show_tab(&tab);
                    shell.focus_editor();
                    // A background open records the file when installed.
                    if !shell.is_open_pending(&tab) {
                        self.recents.borrow_mut().record_with_encoding(
                            &closed.path,
                            Some(tab.document_encoding().decoded_as()),
                        );
                    }
                    break Ok(closed.path);
                }
                Err(error) => {
                    // Opening failed: keep the closed entry recoverable so the
                    // user can retry after fixing the file.
                    let path = closed.path.clone();
                    self.recents.borrow_mut().restore_closed(closed);
                    break Err(ReopenError::OpenFailed { path, error });
                }
            }
        };
        self.refresh_recent_menu();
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
        self.refresh_recent_menu();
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
        self.refresh_recent_menu();
        if let Some(shell) = self.shell.upgrade() {
            shell.show_status(StatusKind::Info, "Recent files cleared");
        }
    }

    /// Rebuild the File > Open Recent submenu from the current persisted list.
    pub fn refresh_recent_menu(&self) {
        let Some(menu) = self.recent_menu.borrow().clone() else {
            return;
        };
        menu.remove_all();
        let entries = self.recents.borrow().entries();
        if entries.is_empty() {
            menu.append(Some("No Recent Files"), None);
            return;
        }
        for (index, path) in entries.iter().enumerate() {
            let label = display_label(path);
            let action = format!("win.{}", recent_file_action(index));
            menu.append(Some(&label), Some(&action));
        }
    }

    fn install_recent_menu(self: &Rc<Self>, shell: &Rc<Shell>) {
        let Some(file_menu) =
            crate::wiring::session::slot_menu(shell, crate::shell::MenuSlot::File)
        else {
            return;
        };
        for index in 0..file_menu.n_items() {
            let present = file_menu
                .item_attribute_value(index, "label", None)
                .and_then(|value| value.str().map(str::to_owned))
                .is_some_and(|label| label.replace('_', "") == "Open Recent");
            if present {
                return;
            }
        }
        let recent_menu = gio::Menu::new();
        *self.recent_menu.borrow_mut() = Some(recent_menu.clone());
        file_menu.append_submenu(Some("Open _Recent"), &recent_menu);
        self.refresh_recent_menu();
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
        self.install_recent_menu(shell);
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
        recent_menu: RefCell::default(),
    });
    wiring.install_handlers(shell);
    wiring
}
