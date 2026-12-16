//! Encoding controls wired to the shell (T065).

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use gtk::prelude::*;

use crate::encoding::{
    error_status, Applied, DiskSource, DocumentEncoding, Encoding, EncodingCommand, Request, Target,
};
use crate::ports::{DocumentId, EditorEngine, StatusKind};
use crate::shell::{Shell, Tab};

use super::add_string_action;

thread_local! {
    /// One confirmation dialog per document prevents duplicate prompts when
    /// the same action is triggered twice.
    static ENCODING_PROMPTS: RefCell<HashMap<DocumentId, gtk::MessageDialog>> =
        RefCell::new(HashMap::new());
}

// `crate::encoding` exports the action constants at module level.
const REOPEN_ACTION: &str = "reopen-with-encoding";
const CONVERT_ACTION: &str = "convert-encoding";
const BOM_ACTION: &str = "set-bom";
const LINE_ENDING_ACTION: &str = "set-line-ending";

fn parse_command(action: &str, target: &str) -> Option<EncodingCommand> {
    if let Some(command) = EncodingCommand::parse(action, target) {
        return Some(command);
    }
    let trimmed = target.trim();
    let base = trimmed.split(" (").next().unwrap_or(trimmed);
    let encoding = Encoding::from_label(trimmed)
        .or_else(|| Encoding::from_label(base))
        .or_else(|| {
            Encoding::ALL.into_iter().find(|encoding| {
                encoding.display_name().eq_ignore_ascii_case(trimmed)
                    || encoding.label().eq_ignore_ascii_case(trimmed)
            })
        })?;
    match action {
        REOPEN_ACTION => Some(EncodingCommand::ReopenWith(encoding)),
        CONVERT_ACTION => Some(EncodingCommand::ConvertForSave(encoding)),
        _ => None,
    }
}

pub fn install_encoding(shell: &Rc<Shell>) {
    for action in [
        REOPEN_ACTION,
        CONVERT_ACTION,
        BOM_ACTION,
        LINE_ENDING_ACTION,
    ] {
        add_string_action(shell, action, move |shell, target| {
            let Some(command) = parse_command(action, target) else {
                shell.show_status(
                    StatusKind::Error,
                    format!("Unknown encoding command target: {target}"),
                );
                return;
            };
            apply_current(shell, command);
        });
    }
}

/// Apply an encoding command to the current tab.
pub fn apply_current(shell: &Rc<Shell>, command: EncodingCommand) {
    let Some(tab) = shell.current() else {
        return;
    };
    apply_for_tab(shell, &tab, command);
}

/// Apply an encoding command to one tab. Mutating commands are refused for
/// read-only documents, and errors never write or alter the undo history.
pub fn apply_for_tab(shell: &Rc<Shell>, tab: &Rc<Tab>, command: EncodingCommand) {
    if tab.is_read_only() && command.is_mutating() {
        let error = crate::encoding::EncodingCommandError::ReadOnly;
        let message = error_status(&error);
        shell.show_status(message.kind, message.text);
        return;
    }
    let disk = tab.path();
    let target = Target {
        engine: tab.engine(),
        disk: &disk as &dyn DiskSource,
        text_dirty: tab.file_state().is_dirty(&tab.engine().text()),
        read_only: tab.is_read_only(),
    };
    let mut encoding = tab.document_encoding();
    let request = match encoding.request(command, &target) {
        Ok(request) => request,
        Err(error) => {
            let message = error_status(&error);
            shell.show_status(message.kind, message.text);
            return;
        }
    };
    match request {
        Request::Unchanged => {
            let applied = Applied::Unchanged;
            let status = applied.status();
            shell.show_status(status.kind, status.text);
        }
        Request::Ready(change) => {
            let result = encoding.apply(change, &target);
            finish_applied(shell, tab, encoding, result);
        }
        Request::NeedsConfirmation(confirmation) => {
            let document = tab.id();
            let existing =
                ENCODING_PROMPTS.with(|prompts| prompts.borrow().get(&document).cloned());
            if let Some(dialog) = existing {
                dialog.present();
                return;
            }
            let dialog = gtk::MessageDialog::builder()
                .transient_for(shell.window())
                .modal(true)
                .destroy_with_parent(true)
                .text(confirmation.title.as_str())
                .secondary_text(confirmation.message.as_str())
                .build();
            dialog.add_button("_Cancel", gtk::ResponseType::Cancel);
            dialog.add_button(confirmation.accept_label, gtk::ResponseType::Accept);
            dialog.set_default_response(gtk::ResponseType::Cancel);
            ENCODING_PROMPTS.with(|prompts| {
                prompts.borrow_mut().insert(document, dialog.clone());
            });
            let pending = RefCell::new(Some((confirmation, encoding)));
            let weak = Rc::downgrade(shell);
            dialog.connect_response(move |dialog, response| {
                let registered = ENCODING_PROMPTS.with(|prompts| {
                    let mut prompts = prompts.borrow_mut();
                    if prompts.get(&document) == Some(dialog) {
                        prompts.remove(&document);
                        true
                    } else {
                        false
                    }
                });
                if !registered {
                    return;
                }
                let Some((confirmation, mut encoding)) = pending.borrow_mut().take() else {
                    return;
                };
                dialog.destroy();
                let Some(shell) = weak.upgrade() else {
                    return;
                };
                if response != gtk::ResponseType::Accept {
                    let applied = confirmation.cancel();
                    let status = applied.status();
                    shell.show_status(status.kind, status.text);
                    return;
                }
                let Some(tab) = shell.tabs().tab(document) else {
                    return;
                };
                let disk = tab.path();
                let target = Target {
                    engine: tab.engine(),
                    disk: &disk as &dyn DiskSource,
                    text_dirty: tab.file_state().is_dirty(&tab.engine().text()),
                    read_only: tab.is_read_only(),
                };
                let result = encoding.apply(confirmation.accept(), &target);
                finish_applied(&shell, &tab, encoding, result);
            });
            dialog.present();
        }
    }
}

fn finish_applied(
    shell: &Rc<Shell>,
    tab: &Rc<Tab>,
    encoding: DocumentEncoding,
    result: Result<Applied, crate::encoding::EncodingCommandError>,
) {
    match result {
        Ok(applied) => {
            tab.set_document_encoding(encoding);
            match &applied {
                Applied::Reopened {
                    encoding: reopened, ..
                } => {
                    let text = tab.engine().text();
                    let bytes = tab
                        .path()
                        .map(|path| {
                            std::fs::read(&path).unwrap_or_else(|_| {
                                reopened.encode_checked(&text).unwrap_or_default()
                            })
                        })
                        .unwrap_or_default();
                    tab.commit_reopened(*reopened, &text, &bytes);
                    if let Some(path) = tab.path() {
                        let _ = shell.with_conflicts(|manager| {
                            manager.track_opened(tab.id(), shell.store().as_ref(), &path)
                        });
                    }
                    tab.refresh_watcher();
                }
                Applied::ConvertedForSave { .. } | Applied::LineEndingsConverted { .. } => {}
                Applied::Unchanged | Applied::Cancelled => {}
            }
            let status = applied.status();
            shell.show_status(status.kind, status.text);
            shell.tabs().changed();
            shell.schedule_state_after_change();
            if let Some(runtime) = shell.session() {
                if tab.is_dirty() {
                    runtime.submit_journal(tab);
                }
            }
            shell.focus_editor();
        }
        Err(error) => {
            let message = error_status(&error);
            shell.show_status(message.kind, message.text);
        }
    }
}
