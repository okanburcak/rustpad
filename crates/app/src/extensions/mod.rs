//! Optional extension-host wiring for the GTK shell (T103).
//!
//! Extensions are strictly opt-in: installing this wiring discovers extensions
//! from the user's extensions directory without spawning or granting anything.
//! User actions explicitly enable an extension with a selected capability set,
//! invoke one of its versioned commands, cancel a running call, or disable it.
//!
//! Every host operation (handshake, invocation, shutdown and status refresh)
//! runs on a worker thread and is polled from the GTK loop, so slow, crashed or
//! failed extensions never block the editor. Document snapshots are revision
//! tagged; an edit proposal is rechecked against the live document immediately
//! before it is applied as one editor undo unit. Large-file viewer placeholders
//! and read-only documents refuse extension edits, while the window-wide
//! extension controls remain reachable.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::Duration;

use gtk::gio;
use gtk::glib;
use gtk::glib::variant::ToVariant;
use gtk::prelude::*;

use rustpad_contracts::{Edit, Version};
use rustpad_extensions::api::{
    Capability, CapabilitySet, DocumentSnapshot, EditProposal, ExtensionError, InvokeOutcome,
    TextRange, Timeout, VersionedCommand,
};
use rustpad_extensions::host::{
    ExtensionStatus, HostCommand, HostJob, PluginHostConfig, SharedPluginHost,
};
use rustpad_extensions::serde_json::Value;

use crate::ports::{DocumentId, EditorEngine, StatusKind};
use crate::shell::{Shell, Tab};

/// Action name (without `win.`) for explicitly enabling an extension with
/// capabilities encoded as `id` or `id|document.read,document.edit`.
pub const EXTENSION_ENABLE_ACTION: &str = "extension-enable";
/// Action name for disabling and stopping one extension.
pub const EXTENSION_DISABLE_ACTION: &str = "extension-disable";
/// Action name for invoking one versioned extension command.
pub const EXTENSION_INVOKE_ACTION: &str = "extension-invoke";
/// Action name for cancelling all in-flight extension invocations.
pub const EXTENSION_CANCEL_ACTION: &str = "extension-cancel";

/// Resolve the per-user extension directory:
/// `$XDG_DATA_HOME/rustpad/extensions` or `~/.local/share/rustpad/extensions`.
pub fn default_extensions_dir() -> Option<PathBuf> {
    if let Some(base) = std::env::var_os("XDG_DATA_HOME").filter(|value| !value.is_empty()) {
        let base = PathBuf::from(base);
        if base.is_absolute() {
            return Some(base.join("rustpad").join("extensions"));
        }
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
        .map(|home| home.join(".local/share/rustpad/extensions"))
}

/// Default plugin host configuration: discover from the user extension
/// directory, but enable no extension and grant no capability.
pub fn default_config() -> PluginHostConfig {
    match default_extensions_dir() {
        Some(dir) => PluginHostConfig::new().with_extensions_dir(dir),
        None => PluginHostConfig::new(),
    }
}

/// Result of one explicit extension invocation, retained for application
/// status and tests.
#[derive(Clone, Debug, PartialEq)]
pub enum ExtensionInvocationOutcome {
    Completed {
        message: Option<String>,
    },
    EditCommitted {
        document: DocumentId,
        version: Version,
    },
}

/// One extension invocation result.
#[derive(Clone, Debug)]
pub struct ExtensionInvocationReport {
    pub extension_id: String,
    pub command: String,
    pub result: Result<ExtensionInvocationOutcome, ExtensionError>,
}

impl ExtensionInvocationReport {
    pub fn is_success(&self) -> bool {
        self.result.is_ok()
    }

    pub fn message(&self) -> Option<&str> {
        match &self.result {
            Ok(ExtensionInvocationOutcome::Completed { message }) => message.as_deref(),
            Ok(ExtensionInvocationOutcome::EditCommitted { .. }) => None,
            Err(_) => None,
        }
    }

    pub fn error(&self) -> Option<&ExtensionError> {
        self.result.as_ref().err()
    }
}

/// Result of one explicit enable/disable operation.
#[derive(Clone, Debug)]
pub struct ExtensionControlReport {
    pub extension_id: String,
    pub enabled: bool,
    pub result: Result<(), ExtensionError>,
}

#[derive(Clone, Debug)]
enum OperationKind {
    Enable {
        id: String,
        capabilities: CapabilitySet,
    },
    Disable {
        id: String,
    },
    Refresh {
        epoch: u64,
    },
}

struct ControlCompletion {
    result: Result<(), ExtensionError>,
    statuses: Vec<ExtensionStatus>,
    declared_commands: Vec<HostCommand>,
    running_commands: Vec<HostCommand>,
}

struct PendingOperation {
    kind: OperationKind,
    receiver: Receiver<ControlCompletion>,
}

struct ActiveInvocation {
    extension_id: String,
    command: String,
    descriptor: HostCommand,
    job: HostJob,
}

enum PollState {
    Pending,
    Finished,
}

/// Live extension-host wiring attached to one shell window.
pub struct ExtensionWiring {
    shell: Weak<Shell>,
    host: SharedPluginHost,
    extensions_dir: Option<PathBuf>,
    statuses: RefCell<Vec<ExtensionStatus>>,
    declared_commands: RefCell<Vec<HostCommand>>,
    running_commands: RefCell<Vec<HostCommand>>,
    menu: RefCell<Option<gio::Menu>>,
    next_operation: Cell<u64>,
    operations: RefCell<HashMap<u64, PendingOperation>>,
    status_revision: Cell<u64>,
    next_invocation: Cell<u64>,
    invocations: RefCell<HashMap<u64, ActiveInvocation>>,
    last_control: RefCell<Option<ExtensionControlReport>>,
    last_invocation: RefCell<Option<ExtensionInvocationReport>>,
    closed: Cell<bool>,
}

impl Drop for ExtensionWiring {
    fn drop(&mut self) {
        self.cancel_invocation_jobs();
    }
}

impl ExtensionWiring {
    pub fn shell(&self) -> Option<Rc<Shell>> {
        self.shell.upgrade()
    }

    /// Directory scanned for extensions, when one is configured.
    pub fn extensions_dir(&self) -> Option<&Path> {
        self.extensions_dir.as_deref()
    }

    /// Last discovered status snapshot (never blocks on the extension host).
    pub fn statuses(&self) -> Vec<ExtensionStatus> {
        self.statuses.borrow().clone()
    }

    pub fn extension_status(&self, id: &str) -> Option<ExtensionStatus> {
        self.statuses
            .borrow()
            .iter()
            .find(|st| st.id == id)
            .cloned()
    }

    /// Every command declared by discovered extensions.
    pub fn commands(&self) -> Vec<HostCommand> {
        self.declared_commands.borrow().clone()
    }

    /// Commands belonging to currently running extensions.
    pub fn running_commands(&self) -> Vec<HostCommand> {
        self.running_commands.borrow().clone()
    }

    pub fn last_control_report(&self) -> Option<ExtensionControlReport> {
        self.last_control.borrow().clone()
    }

    pub fn last_invocation_report(&self) -> Option<ExtensionInvocationReport> {
        self.last_invocation.borrow().clone()
    }

    pub fn is_busy(&self) -> bool {
        !self.operations.borrow().is_empty() || !self.invocations.borrow().is_empty()
    }

    pub fn has_running_invocation(&self) -> bool {
        !self.invocations.borrow().is_empty()
    }

    /// Explicitly enable `id` with the given capability grants. The handshake
    /// and status refresh run off the GTK thread.
    pub fn enable_extension(self: &Rc<Self>, id: &str, capabilities: &[Capability]) -> bool {
        if self.closed.get() {
            return false;
        }
        let id = id.trim();
        if id.is_empty() {
            if let Some(shell) = self.shell() {
                shell.show_status(StatusKind::Error, "Extension id cannot be empty");
            }
            return false;
        }
        if self.control_in_progress() {
            return false;
        }
        let caps: CapabilitySet = capabilities.iter().copied().collect();
        if let Some(shell) = self.shell() {
            let names = capability_names(&caps);
            if names.is_empty() {
                shell.show_status(StatusKind::Info, format!("Enabling extension {id}…"));
            } else {
                shell.show_status(
                    StatusKind::Info,
                    format!("Enabling extension {id} with {names}…"),
                );
            }
        }
        self.start_control_operation(OperationKind::Enable {
            id: id.to_owned(),
            capabilities: caps,
        });
        true
    }

    /// Disable one extension and terminate its process off the GTK thread.
    pub fn disable_extension(self: &Rc<Self>, id: &str) -> bool {
        if self.closed.get() {
            return false;
        }
        let id = id.trim();
        if id.is_empty() {
            if let Some(shell) = self.shell() {
                shell.show_status(StatusKind::Error, "Extension id cannot be empty");
            }
            return false;
        }
        if self.control_in_progress() {
            return false;
        }
        self.cancel_extension_invocations(id);
        if let Some(shell) = self.shell() {
            shell.show_status(StatusKind::Info, format!("Disabling extension {id}…"));
        }
        self.start_control_operation(OperationKind::Disable { id: id.to_owned() });
        true
    }

    /// Invoke an exact declared command with default host timeout/arguments.
    pub fn invoke_extension(
        self: &Rc<Self>,
        extension_id: &str,
        command_name: &str,
        arguments: Value,
    ) -> Option<u64> {
        self.invoke_extension_with_timeout(extension_id, command_name, arguments, None)
    }

    /// Invoke an extension command with an optional bounded timeout. The host
    /// call runs on a worker thread; the returned id can be polled/cancelled
    /// through the wiring or the explicit Cancel action.
    pub fn invoke_extension_with_timeout(
        self: &Rc<Self>,
        extension_id: &str,
        command_name: &str,
        arguments: Value,
        timeout: Option<Timeout>,
    ) -> Option<u64> {
        let shell = self.shell()?;
        if self.control_in_progress() {
            return None;
        }
        let descriptor = self
            .declared_commands
            .borrow()
            .iter()
            .find(|command| command.extension_id == extension_id && command.name == command_name)
            .cloned();
        let Some(descriptor) = descriptor else {
            let error = ExtensionError::UnknownCommand {
                command: command_name.to_owned(),
            };
            self.finish_invocation_error(&shell, extension_id, command_name, error);
            return None;
        };

        let needs_snapshot = descriptor.requires.contains(Capability::DocumentRead)
            || descriptor.requires.contains(Capability::SelectionRead)
            || descriptor.mutates_document;
        let snapshot = if needs_snapshot {
            let Some(tab) = shell.current() else {
                let error = ExtensionError::InvalidSnapshot {
                    reason: "extension command requires an active document".to_owned(),
                };
                self.finish_invocation_error(&shell, extension_id, command_name, error);
                return None;
            };
            if !tab.has_editor_document() {
                shell.refuse_large_view_command(&format!("Extension {}", descriptor.title));
                let error = ExtensionError::ReadOnlyDocument {
                    document: tab.id().0,
                };
                *self.last_invocation.borrow_mut() = Some(ExtensionInvocationReport {
                    extension_id: extension_id.to_owned(),
                    command: command_name.to_owned(),
                    result: Err(error),
                });
                return None;
            }
            Some(snapshot_for_tab(&tab))
        } else {
            None
        };

        let versioned = VersionedCommand::new(command_name.to_owned(), descriptor.version);
        let job = self.host.spawn_invoke(
            extension_id.to_owned(),
            versioned,
            snapshot,
            arguments,
            timeout,
        );
        let id = self.next_invocation.get().max(1);
        self.next_invocation.set(id.saturating_add(1));
        self.invocations.borrow_mut().insert(
            id,
            ActiveInvocation {
                extension_id: extension_id.to_owned(),
                command: command_name.to_owned(),
                descriptor,
                job,
            },
        );
        let weak = Rc::downgrade(self);
        let _ = glib::timeout_add_local(Duration::from_millis(10), move || {
            let Some(wiring) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            match wiring.poll_invocation(id) {
                PollState::Pending => glib::ControlFlow::Continue,
                PollState::Finished => glib::ControlFlow::Break,
            }
        });
        Some(id)
    }

    /// Invoke the command named `command_name` on the first running extension
    /// that declares it.
    pub fn invoke_named(self: &Rc<Self>, command_name: &str, arguments: Value) -> Option<u64> {
        let extension_id = self
            .running_commands
            .borrow()
            .iter()
            .find(|command| command.name == command_name)
            .map(|command| command.extension_id.clone())
            .or_else(|| {
                self.declared_commands
                    .borrow()
                    .iter()
                    .find(|command| command.name == command_name)
                    .map(|command| command.extension_id.clone())
            });
        match extension_id {
            Some(extension_id) => self.invoke_extension(&extension_id, command_name, arguments),
            None => {
                if let Some(shell) = self.shell() {
                    let error = ExtensionError::UnknownCommand {
                        command: command_name.to_owned(),
                    };
                    self.finish_invocation_error(&shell, "", command_name, error);
                }
                None
            }
        }
    }

    /// Cancel every in-flight extension call. Returns how many were signalled.
    pub fn cancel_all(&self) -> usize {
        let count = self.cancel_invocation_jobs();
        if count > 0 {
            if let Some(shell) = self.shell() {
                shell.show_status(
                    StatusKind::Info,
                    format!("Cancelling {count} extension call(s)"),
                );
            }
        }
        count
    }

    fn cancel_invocation_jobs(&self) -> usize {
        let invocations = self.invocations.borrow();
        for active in invocations.values() {
            active.job.cancel();
        }
        invocations.len()
    }

    fn cancel_extension_invocations(&self, extension_id: &str) {
        let invocations = self.invocations.borrow();
        for active in invocations.values() {
            if active.extension_id == extension_id {
                active.job.cancel();
            }
        }
    }

    fn control_in_progress(&self) -> bool {
        let pending = self.operations.borrow().values().any(|operation| {
            matches!(
                operation.kind,
                OperationKind::Enable { .. } | OperationKind::Disable { .. }
            )
        });
        if pending {
            if let Some(shell) = self.shell() {
                shell.show_status(StatusKind::Info, "Wait for the extension change to finish");
            }
        }
        pending
    }

    fn start_control_operation(self: &Rc<Self>, kind: OperationKind) {
        let host = self.host.clone();
        let (request, disable) = match &kind {
            OperationKind::Enable { id, capabilities } => {
                (Some((id.clone(), capabilities.clone())), false)
            }
            OperationKind::Disable { id } => (Some((id.clone(), CapabilitySet::new())), true),
            OperationKind::Refresh { .. } => (None, false),
        };
        let receiver = spawn_control_worker(host, request, disable);
        let id = self.next_operation.get().max(1);
        self.next_operation.set(id.saturating_add(1));
        self.operations
            .borrow_mut()
            .insert(id, PendingOperation { kind, receiver });
        let weak = Rc::downgrade(self);
        let _ = glib::timeout_add_local(Duration::from_millis(10), move || {
            let Some(wiring) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            match wiring.poll_operation(id) {
                PollState::Pending => glib::ControlFlow::Continue,
                PollState::Finished => glib::ControlFlow::Break,
            }
        });
    }

    fn poll_operation(&self, id: u64) -> PollState {
        let received = {
            let operations = self.operations.borrow();
            let Some(operation) = operations.get(&id) else {
                return PollState::Finished;
            };
            match operation.receiver.try_recv() {
                Ok(completion) => Some(completion),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some(ControlCompletion {
                    result: Err(ExtensionError::ExtensionFailure {
                        message: "extension control worker stopped without a result".into(),
                    }),
                    statuses: Vec::new(),
                    declared_commands: Vec::new(),
                    running_commands: Vec::new(),
                }),
            }
        };
        let Some(completion) = received else {
            return PollState::Pending;
        };
        let Some(operation) = self.operations.borrow_mut().remove(&id) else {
            return PollState::Finished;
        };
        self.complete_operation(operation.kind, completion);
        PollState::Finished
    }

    fn complete_operation(&self, kind: OperationKind, completion: ControlCompletion) {
        let stale_refresh = match &kind {
            OperationKind::Refresh { epoch } => *epoch != self.status_revision.get(),
            _ => {
                self.status_revision
                    .set(self.status_revision.get().saturating_add(1));
                false
            }
        };
        if !stale_refresh {
            self.statuses.borrow_mut().clone_from(&completion.statuses);
            self.declared_commands
                .borrow_mut()
                .clone_from(&completion.declared_commands);
            self.running_commands
                .borrow_mut()
                .clone_from(&completion.running_commands);
        }
        let shell = self.shell();
        let (id, enabled) = match &kind {
            OperationKind::Enable { id, .. } => (id.clone(), true),
            OperationKind::Disable { id } => (id.clone(), false),
            OperationKind::Refresh { .. } => ("".to_owned(), false),
        };
        if !matches!(kind, OperationKind::Refresh { .. }) {
            *self.last_control.borrow_mut() = Some(ExtensionControlReport {
                extension_id: id.clone(),
                enabled,
                result: completion.result.clone(),
            });
            if let Some(shell) = shell {
                match &completion.result {
                    Ok(()) if enabled => {
                        shell.show_status(StatusKind::Info, format!("Extension enabled: {id}"));
                    }
                    Ok(()) => {
                        shell.show_status(StatusKind::Info, format!("Extension disabled: {id}"));
                    }
                    Err(error) => {
                        shell.show_status(StatusKind::Error, format!("Extension {id}: {error}"));
                    }
                }
            }
        }
        self.refresh_menu();
    }

    fn refresh_statuses(self: &Rc<Self>) {
        if !self.closed.get() {
            let epoch = self.status_revision.get();
            self.start_control_operation(OperationKind::Refresh { epoch });
        }
    }

    fn poll_invocation(self: &Rc<Self>, id: u64) -> PollState {
        let result = {
            let invocations = self.invocations.borrow();
            let Some(active) = invocations.get(&id) else {
                return PollState::Finished;
            };
            if active.job.is_cancelled() {
                Some(Err(ExtensionError::Cancelled {
                    command: active.command.clone(),
                }))
            } else {
                active.job.try_recv()
            }
        };
        let Some(result) = result else {
            return PollState::Pending;
        };
        let Some(active) = self.invocations.borrow_mut().remove(&id) else {
            return PollState::Finished;
        };
        let result = if active.job.is_cancelled() {
            Err(ExtensionError::Cancelled {
                command: active.command.clone(),
            })
        } else {
            result
        };
        self.complete_invocation(active, result);
        PollState::Finished
    }

    fn complete_invocation(
        self: &Rc<Self>,
        active: ActiveInvocation,
        result: Result<InvokeOutcome, ExtensionError>,
    ) {
        let Some(shell) = self.shell() else {
            return;
        };
        let outcome: Result<ExtensionInvocationOutcome, ExtensionError> = match result {
            Ok(InvokeOutcome::Completed { message }) => {
                let text = match &message {
                    Some(message) if !message.trim().is_empty() => format!(
                        "Extension {} ({}): {}",
                        active.extension_id,
                        active.command,
                        truncate_status(message, 400)
                    ),
                    _ => format!(
                        "Extension {}: {} completed",
                        active.extension_id, active.command
                    ),
                };
                shell.show_status(StatusKind::Info, text);
                Ok(ExtensionInvocationOutcome::Completed { message })
            }
            Ok(InvokeOutcome::Edit { proposal }) => {
                match self.commit_edit(&shell, &active, proposal) {
                    Ok(outcome) => {
                        if let ExtensionInvocationOutcome::EditCommitted { .. } = &outcome {
                            shell.show_status(
                                StatusKind::Info,
                                format!(
                                    "Extension {}: {} applied one Undo step",
                                    active.extension_id, active.command
                                ),
                            );
                        }
                        Ok(outcome)
                    }
                    Err(error) => {
                        shell.show_status(
                            StatusKind::Error,
                            format!("Extension {}: {error}", active.extension_id),
                        );
                        Err(error)
                    }
                }
            }
            Err(error) => {
                let kind = if matches!(&error, ExtensionError::Cancelled { .. }) {
                    StatusKind::Info
                } else {
                    StatusKind::Error
                };
                shell.show_status(kind, format!("Extension {}: {error}", active.extension_id));
                Err(error)
            }
        };
        *self.last_invocation.borrow_mut() = Some(ExtensionInvocationReport {
            extension_id: active.extension_id.clone(),
            command: active.command.clone(),
            result: outcome,
        });
        self.refresh_statuses();
    }

    fn finish_invocation_error(
        &self,
        shell: &Shell,
        extension_id: &str,
        command: &str,
        error: ExtensionError,
    ) {
        shell.show_status(
            StatusKind::Error,
            format!("Extension {extension_id}: {error}"),
        );
        *self.last_invocation.borrow_mut() = Some(ExtensionInvocationReport {
            extension_id: extension_id.to_owned(),
            command: command.to_owned(),
            result: Err(error),
        });
    }

    fn commit_edit(
        &self,
        shell: &Shell,
        active: &ActiveInvocation,
        proposal: EditProposal,
    ) -> Result<ExtensionInvocationOutcome, ExtensionError> {
        if !active.descriptor.mutates_document {
            return Err(ExtensionError::InvalidResponse {
                reason: format!(
                    "read-only command `{}` returned a document edit",
                    active.command
                ),
            });
        }
        let enabled = self
            .statuses
            .borrow()
            .iter()
            .any(|status| status.id == active.extension_id && status.enabled && status.running);
        if !enabled {
            return Err(ExtensionError::NotEnabled {
                extension: active.extension_id.clone(),
            });
        }
        let Some(tab) = shell.current() else {
            return Err(ExtensionError::WrongDocument {
                expected: proposal.base.document,
                current: 0,
            });
        };
        if !tab.has_editor_document() {
            shell.refuse_large_view_command(&format!("Extension {}", active.descriptor.title));
            return Err(ExtensionError::ReadOnlyDocument {
                document: tab.id().0,
            });
        }
        let live_version = tab.engine().version();
        proposal.check_base(rustpad_extensions::api::DocumentVersion::from_version(
            live_version,
        ))?;
        if tab.is_read_only() || tab.is_following() {
            return Err(ExtensionError::ReadOnlyDocument {
                document: live_version.document.0,
            });
        }
        if proposal.edit.replacement.contains('\0') {
            return Err(ExtensionError::InvalidEdit {
                reason: "replacement contains a NUL character".to_owned(),
            });
        }
        proposal.edit.validate_against(&tab.engine().text())?;
        let edit = Edit {
            range: proposal.edit.range.start..proposal.edit.range.end,
            replacement: proposal.edit.replacement,
        };
        match tab.engine().replace(live_version, &edit) {
            Ok(version) => {
                shell.tabs().changed();
                shell.schedule_state_after_change();
                shell.focus_editor();
                Ok(ExtensionInvocationOutcome::EditCommitted {
                    document: tab.id(),
                    version,
                })
            }
            Err(error) => Err(ExtensionError::ExtensionFailure {
                message: format!("could not apply extension edit: {error}"),
            }),
        }
    }

    fn refresh_menu(&self) {
        let Some(menu) = self.menu.borrow().clone() else {
            return;
        };
        menu.remove_all();
        let statuses = self.statuses.borrow().clone();
        let running = self.running_commands.borrow().clone();
        if statuses.is_empty() {
            let item = gio::MenuItem::new(Some("No extensions installed"), None);
            item.set_attribute_value("enabled", Some(&false.to_variant()));
            menu.append_item(&item);
        }
        for status in &statuses {
            let name = if status.name.trim().is_empty() {
                status.id.as_str()
            } else {
                status.name.as_str()
            };
            if status.enabled {
                menu.append_item(&target_item(
                    &format!("Disable {name}"),
                    EXTENSION_DISABLE_ACTION,
                    &status.id,
                ));
            } else {
                menu.append_item(&target_item(
                    &format!("Enable {name}"),
                    EXTENSION_ENABLE_ACTION,
                    &status.id,
                ));
                let mut grants: BTreeSet<Vec<Capability>> = status
                    .commands
                    .iter()
                    .filter(|command| !command.requires.is_empty())
                    .map(|command| command.requires.iter().collect())
                    .collect();
                if grants.len() > 1 {
                    let combined: BTreeSet<_> = grants.iter().flatten().copied().collect();
                    grants.insert(combined.into_iter().collect());
                }
                for grant in grants {
                    let ids: Vec<_> = grant.into_iter().map(Capability::id).collect();
                    menu.append_item(&target_item(
                        &format!("Enable {name} with {}", ids.join(" + ")),
                        EXTENSION_ENABLE_ACTION,
                        &format!("{}|{}", status.id, ids.join(",")),
                    ));
                }
            }
        }
        if !running.is_empty() {
            let section = gio::Menu::new();
            for command in &running {
                let target = format!("{}|{}", command.extension_id, command.name);
                section.append_item(&target_item(
                    &command.title,
                    EXTENSION_INVOKE_ACTION,
                    &target,
                ));
            }
            menu.append_section(None, &section);
        }
        let cancel = gio::Menu::new();
        let cancel_action = format!("win.{EXTENSION_CANCEL_ACTION}");
        cancel.append(Some("Cancel Extension Call"), Some(cancel_action.as_str()));
        menu.append_section(None, &cancel);
    }
}

fn target_item(label: &str, action: &str, target: &str) -> gio::MenuItem {
    let detailed = format!("win.{action}");
    let item = gio::MenuItem::new(Some(label), Some(detailed.as_str()));
    item.set_attribute_value("target", Some(&target.to_variant()));
    item
}

fn snapshot_for_tab(tab: &Tab) -> DocumentSnapshot {
    let version = tab.engine().version();
    let has_editor = tab.has_editor_document();
    DocumentSnapshot {
        document: version.document.0,
        revision: version.revision.0,
        text: if has_editor {
            tab.engine().text()
        } else {
            String::new()
        },
        language: tab
            .engine()
            .language()
            .map(|language| language.source_id().to_owned()),
        selection: tab.engine().selection().map(|range| TextRange {
            start: range.start,
            end: range.end,
        }),
        read_only: tab.is_read_only() || !has_editor,
    }
}

fn truncate_status(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim_end();
    let count = trimmed.chars().count();
    if count <= max_chars {
        return trimmed.to_owned();
    }
    let mut out: String = trimmed.chars().take(max_chars).collect();
    out.push('…');
    out
}

fn capability_names(capabilities: &CapabilitySet) -> String {
    capabilities
        .iter()
        .map(Capability::id)
        .collect::<Vec<_>>()
        .join(", ")
}

fn parse_capabilities(text: &str) -> Result<Vec<Capability>, String> {
    let mut capabilities = Vec::new();
    for raw in text.split(',') {
        let name = raw.trim();
        if name.is_empty() {
            continue;
        }
        let capability = match name {
            "document.read" => Capability::DocumentRead,
            "document.edit" => Capability::DocumentEdit,
            "selection.read" => Capability::SelectionRead,
            "workspace.read" => Capability::WorkspaceRead,
            other => {
                return Err(format!(
                    "unknown extension capability `{other}`; available capabilities are document.read, document.edit, selection.read and workspace.read"
                ))
            }
        };
        if !capabilities.contains(&capability) {
            capabilities.push(capability);
        }
    }
    Ok(capabilities)
}

fn parse_enable_target(target: &str) -> Result<(String, Vec<Capability>), String> {
    let target = target.trim();
    if target.is_empty() {
        return Err("an extension id is required".to_owned());
    }
    match target.split_once('|') {
        Some((id, capabilities)) => {
            let id = id.trim();
            if id.is_empty() {
                return Err("an extension id is required".to_owned());
            }
            Ok((id.to_owned(), parse_capabilities(capabilities)?))
        }
        None => Ok((target.to_owned(), Vec::new())),
    }
}

fn parse_invoke_target(target: &str) -> (Option<String>, String) {
    let target = target.trim();
    match target.split_once('|') {
        Some((extension, command)) => (
            (!extension.trim().is_empty()).then(|| extension.trim().to_owned()),
            command.trim().to_owned(),
        ),
        None => (None, target.to_owned()),
    }
}

fn spawn_control_worker(
    host: SharedPluginHost,
    request: Option<(String, CapabilitySet)>,
    disable: bool,
) -> Receiver<ControlCompletion> {
    let (sender, receiver) = mpsc::channel();
    let spawned = thread::Builder::new()
        .name("rustpad-extension-control".into())
        .spawn(move || {
            let result = match request {
                Some((id, capabilities)) if !disable => {
                    host.enable_with_capabilities(&id, capabilities)
                }
                Some((id, _)) => host.disable(&id),
                None => Ok(()),
            };
            let completion = ControlCompletion {
                result,
                statuses: host.list(),
                declared_commands: host.commands(),
                running_commands: host.running_commands(),
            };
            let _ = sender.send(completion);
        });
    if let Err(error) = spawned {
        let (sender, receiver) = mpsc::channel();
        let _ = sender.send(ControlCompletion {
            result: Err(ExtensionError::ExtensionFailure {
                message: format!("could not start extension control worker: {error}"),
            }),
            statuses: Vec::new(),
            declared_commands: Vec::new(),
            running_commands: Vec::new(),
        });
        return receiver;
    }
    receiver
}

fn find_tools_menu(shell: &Shell) -> Option<gio::Menu> {
    let model = shell.menu_model();
    for index in 0..model.n_items() {
        let label = model
            .item_attribute_value(index, "label", None)
            .and_then(|value| value.str().map(str::to_owned));
        let matches = label
            .as_deref()
            .is_some_and(|label| label == "_Tools" || label == "Tools");
        if matches {
            return model
                .item_link(index, "submenu")
                .and_then(|link| link.downcast::<gio::Menu>().ok());
        }
    }
    None
}

fn register_action(shell: &Rc<Shell>, wiring: &Rc<ExtensionWiring>) {
    {
        let weak = Rc::downgrade(wiring);
        let action = gio::SimpleAction::new(EXTENSION_ENABLE_ACTION, Some(glib::VariantTy::STRING));
        action.connect_activate(move |_, parameter| {
            let Some(wiring) = weak.upgrade() else {
                return;
            };
            let Some(shell) = wiring.shell() else {
                return;
            };
            let target = parameter
                .and_then(|value| value.get::<String>())
                .unwrap_or_default();
            match parse_enable_target(&target) {
                Ok((id, capabilities)) => {
                    let _ = wiring.enable_extension(&id, &capabilities);
                }
                Err(error) => shell.show_status(StatusKind::Error, format!("Extension: {error}")),
            }
        });
        shell.actions().add_action(&action);
    }
    {
        let weak = Rc::downgrade(wiring);
        let action =
            gio::SimpleAction::new(EXTENSION_DISABLE_ACTION, Some(glib::VariantTy::STRING));
        action.connect_activate(move |_, parameter| {
            let Some(wiring) = weak.upgrade() else {
                return;
            };
            let target = parameter
                .and_then(|value| value.get::<String>())
                .unwrap_or_default();
            let _ = wiring.disable_extension(&target);
        });
        shell.actions().add_action(&action);
    }
    {
        let weak = Rc::downgrade(wiring);
        let action = gio::SimpleAction::new(EXTENSION_INVOKE_ACTION, Some(glib::VariantTy::STRING));
        action.connect_activate(move |_, parameter| {
            let Some(wiring) = weak.upgrade() else {
                return;
            };
            let target = parameter
                .and_then(|value| value.get::<String>())
                .unwrap_or_default();
            let (extension, command) = parse_invoke_target(&target);
            let arguments = Value::Object(Default::default());
            match extension {
                Some(extension) => {
                    let _ = wiring.invoke_extension(&extension, &command, arguments);
                }
                None => {
                    let _ = wiring.invoke_named(&command, arguments);
                }
            }
        });
        shell.actions().add_action(&action);
    }
    {
        let weak = Rc::downgrade(wiring);
        let action = gio::SimpleAction::new(EXTENSION_CANCEL_ACTION, None);
        action.connect_activate(move |_, _| {
            if let Some(wiring) = weak.upgrade() {
                if wiring.cancel_all() == 0 {
                    if let Some(shell) = wiring.shell() {
                        shell.show_status(StatusKind::Info, "No running extension call to cancel");
                    }
                }
            }
        });
        shell.actions().add_action(&action);
    }
}

/// Install the extension host with the default user extension directory and no
/// enabled extensions or capability grants.
pub fn install(shell: &Rc<Shell>) -> Rc<ExtensionWiring> {
    if let Some(existing) = shell.extensions() {
        return existing;
    }
    install_with_config(shell, default_config())
}

/// Install with an explicit plugin host configuration.
pub fn install_with_config(shell: &Rc<Shell>, config: PluginHostConfig) -> Rc<ExtensionWiring> {
    if let Some(existing) = shell.extensions() {
        return existing;
    }
    let directory = config.extensions_dir().map(Path::to_path_buf);
    let host = SharedPluginHost::from_config(config);
    install_with_shared_host(shell, host, directory)
}

/// Install with a caller-provided shared host (used by tests and embedding).
pub fn install_with_host(shell: &Rc<Shell>, host: SharedPluginHost) -> Rc<ExtensionWiring> {
    if let Some(existing) = shell.extensions() {
        return existing;
    }
    install_with_shared_host(shell, host, None)
}

fn install_with_shared_host(
    shell: &Rc<Shell>,
    host: SharedPluginHost,
    extensions_dir: Option<PathBuf>,
) -> Rc<ExtensionWiring> {
    let statuses = host.list();
    let declared_commands = host.commands();
    let running_commands = host.running_commands();
    let wiring = Rc::new(ExtensionWiring {
        shell: Rc::downgrade(shell),
        host,
        extensions_dir,
        statuses: RefCell::new(statuses),
        declared_commands: RefCell::new(declared_commands),
        running_commands: RefCell::new(running_commands),
        menu: RefCell::new(None),
        next_operation: Cell::new(1),
        operations: RefCell::new(HashMap::new()),
        status_revision: Cell::new(0),
        next_invocation: Cell::new(1),
        invocations: RefCell::new(HashMap::new()),
        last_control: RefCell::new(None),
        last_invocation: RefCell::new(None),
        closed: Cell::new(false),
    });
    shell.attach_extensions(wiring.clone());
    register_action(shell, &wiring);
    let menu = find_tools_menu(shell).map(|tools| {
        let menu = gio::Menu::new();
        tools.append_submenu(Some("_Extensions"), &menu);
        menu
    });
    *wiring.menu.borrow_mut() = menu;
    wiring.refresh_menu();

    if let Some(ui) = shell.jobs_ui() {
        let weak = Rc::downgrade(&wiring);
        ui.cancel_button().connect_clicked(move |_| {
            if let Some(wiring) = weak.upgrade() {
                wiring.cancel_invocation_jobs();
            }
        });
    }
    let weak = Rc::downgrade(&wiring);
    shell.window().connect_destroy(move |_| {
        if let Some(wiring) = weak.upgrade() {
            wiring.closed.set(true);
            wiring.cancel_invocation_jobs();
            let host = wiring.host.clone();
            let _ = std::thread::Builder::new()
                .name("rustpad-extension-shutdown".to_owned())
                .spawn(move || host.shutdown_all());
        }
    });
    wiring
}
