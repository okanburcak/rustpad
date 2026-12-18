//! Encoding controls wired to the shell (T065).

use std::cell::RefCell;
use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::rc::Rc;

use gtk::prelude::*;
use rustpad_storage::files::{read_exact_bounded, BoundedRead};

use crate::encoding::{
    error_status, menu_entries, parse_encoding_label, Applied, DiskSource, DocumentEncoding,
    Encoding, EncodingCommand, MenuSection, Request, Target, ACTION_OPEN_WITH_ENCODING,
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

fn parse_action_encoding(target: &str) -> Option<Encoding> {
    let trimmed = target.trim();
    let base = trimmed.split(" (").next().unwrap_or(trimmed);
    parse_encoding_label(trimmed)
        .or_else(|| parse_encoding_label(base))
        .or_else(|| {
            Encoding::ALL.into_iter().find(|encoding| {
                encoding.display_name().eq_ignore_ascii_case(trimmed)
                    || encoding.label().eq_ignore_ascii_case(trimmed)
            })
        })
}

fn parse_command(action: &str, target: &str) -> Option<EncodingCommand> {
    if let Some(command) = EncodingCommand::parse(action, target) {
        return Some(command);
    }
    let encoding = parse_action_encoding(target)?;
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
    add_string_action(shell, ACTION_OPEN_WITH_ENCODING, move |shell, target| {
        let Some(encoding) = parse_action_encoding(target) else {
            shell.show_status(
                StatusKind::Error,
                format!("Unknown encoding target: {target}"),
            );
            return;
        };
        shell.choose_open_path_with_encoding(Some(encoding));
    });
    install_encoding_menu(shell);
}

/// Add File > Encoding with the real string targets for Reopen with
/// Encoding, Save with Encoding, Byte Order Mark and Line Endings.
fn install_encoding_menu(shell: &Shell) {
    let Some(file_menu) = super::slot_menu(shell, crate::shell::MenuSlot::File) else {
        return;
    };
    for index in 0..file_menu.n_items() {
        let present = file_menu
            .item_attribute_value(index, "label", None)
            .and_then(|value| value.str().map(str::to_owned))
            .is_some_and(|label| label.trim_start_matches('_') == "Encoding");
        if present {
            return;
        }
    }
    let encoding_menu = gtk::gio::Menu::new();
    let open_menu = gtk::gio::Menu::new();
    for encoding in Encoding::ALL {
        let detailed = format!("win.{}::{}", ACTION_OPEN_WITH_ENCODING, encoding.label());
        open_menu.append(Some(encoding.display_name()), Some(detailed.as_str()));
    }
    encoding_menu.append_submenu(Some("Open with Encoding"), &open_menu);
    let entries = menu_entries();
    for section in [
        MenuSection::ReopenWithEncoding,
        MenuSection::ConvertForSave,
        MenuSection::ByteOrderMark,
        MenuSection::LineEndings,
    ] {
        let submenu = gtk::gio::Menu::new();
        for entry in entries.iter().filter(|entry| entry.section == section) {
            let detailed = format!("win.{}::{}", entry.action, entry.target);
            submenu.append(Some(entry.label.as_str()), Some(detailed.as_str()));
        }
        encoding_menu.append_submenu(Some(section.label()), &submenu);
    }
    file_menu.append_submenu(Some("_Encoding"), &encoding_menu);
}

/// Apply an encoding command to the current tab.
pub fn apply_current(shell: &Rc<Shell>, command: EncodingCommand) {
    let Some(tab) = shell.current() else {
        return;
    };
    apply_for_tab(shell, &tab, command);
}

struct FileForEncoding {
    path: Option<PathBuf>,
    limit: u64,
}

impl DiskSource for FileForEncoding {
    fn read_bytes(&self) -> Option<io::Result<Vec<u8>>> {
        let path = self.path.as_deref()?;
        Some(match read_exact_bounded(path, self.limit) {
            Ok(BoundedRead::Bytes(bytes)) => Ok(bytes),
            Ok(BoundedRead::TooLarge(size)) => Err(io::Error::other(format!(
                "the file is {size} bytes, above the large-file viewer limit. Open it in the read-only viewer"
            ))),
            Err(error) => Err(io::Error::other(error)),
        })
    }
}

/// Apply an encoding command to one tab. Mutating commands are refused for
/// read-only documents, and errors never write or alter the undo history.
pub fn apply_for_tab(shell: &Rc<Shell>, tab: &Rc<Tab>, command: EncodingCommand) {
    if !tab.has_editor_document() {
        shell.refuse_large_view_command(&command.label());
        return;
    }
    if tab.is_read_only() && command.is_mutating() {
        let error = crate::encoding::EncodingCommandError::ReadOnly;
        let message = error_status(&error);
        shell.show_status(message.kind, message.text);
        return;
    }
    let disk = FileForEncoding {
        path: tab.path(),
        limit: shell.large_view_threshold(),
    };
    let target = Target {
        engine: tab.engine(),
        disk: &disk,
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
                let disk = FileForEncoding {
                    path: tab.path(),
                    limit: shell.large_view_threshold(),
                };
                let target = Target {
                    engine: tab.engine(),
                    disk: &disk,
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
                    // The buffer was decoded from the exact bytes the codec
                    // command validated; derive the baseline from that text
                    // instead of re-reading the path after the check.
                    let bytes = reopened
                        .encode_checked(&text)
                        .or_else(|_| reopened.encode(&text))
                        .unwrap_or_default();
                    tab.commit_reopened(*reopened, &text, &bytes);
                    if let Some(runtime) = shell.session() {
                        runtime.discard_draft(tab);
                    }
                    if let Some(path) = tab.path() {
                        // Open Recent and Reopen Closed reuse the remembered
                        // codec; a successful Reopen with Encoding replaces it.
                        if let Some(recents) = shell.recents() {
                            recents.note_opened_with_encoding(&path, Some(*reopened));
                        }
                        let _ = shell.with_conflicts(|manager| {
                            manager.track_loaded_with_encoding(
                                tab.id(),
                                shell.store().as_ref(),
                                &path,
                                Some(&bytes),
                                Some(*reopened),
                            )
                        });
                    }
                }
                Applied::ConvertedForSave { .. } | Applied::LineEndingsConverted { .. } => {}
                Applied::Unchanged | Applied::Cancelled => {}
            }
            let status = applied.status();
            shell.show_status(status.kind, status.text);
            shell.tabs().changed();
            shell.schedule_state_after_change();
            if let Some(runtime) = shell.session() {
                // Submit even when the tab became clean (for example a
                // conversion reverted back to the saved encoding); that
                // cancels or discards any stale recovery draft.
                runtime.submit_journal(tab);
            }
            shell.focus_editor();
        }
        Err(error) => {
            let message = error_status(&error);
            shell.show_status(message.kind, message.text);
        }
    }
}
