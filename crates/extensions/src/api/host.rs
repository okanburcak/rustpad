//! Reference host-side enforcement of the versioned extension interface.
//!
//! The host runs every extension call on a worker thread, bounds runtime and
//! output, checks declared capabilities before dispatch, and rechecks document
//! revisions before an edit is committed. The GTK shell must call this (or
//! drive the same wire messages over a process transport) off the GTK thread.

use std::collections::BTreeSet;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, TryLockError};
use std::thread;
use std::time::Instant;

use serde_json::Value;

use crate::api::capability::{Capability, CapabilitySet};
use crate::api::document::{DocumentSnapshot, EditProposal};
use crate::api::error::ExtensionError;
use crate::api::protocol::{
    CommandDescriptor, ExtensionManifest, HandshakeRequest, HandshakeResponse, InvokeOutcome,
    InvokeRequest, RequestId, Timeout, VersionedCommand, MAX_OUTPUT_BYTES,
};
use crate::api::version::ProtocolVersion;

/// Cooperative cancellation flag shared with the GTK shell's Cancel button.
#[derive(Clone, Debug, Default)]
pub struct CancelFlag(Arc<AtomicBool>);

impl CancelFlag {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// Per-invocation timeout and cancellation options.
#[derive(Clone, Debug, Default)]
pub struct InvokeOptions {
    pub timeout: Option<Timeout>,
    pub cancellation: Option<CancelFlag>,
}

impl InvokeOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_timeout(mut self, timeout: Timeout) -> Self {
        self.timeout = Some(timeout);
        self
    }

    pub fn with_cancellation(mut self, cancellation: CancelFlag) -> Self {
        self.cancellation = Some(cancellation);
        self
    }
}

/// A mock or real extension backend.
///
/// Production process extensions frame the same data as JSON [`HostMessage`]
/// and [`ExtensionMessage`] values; the trait exists so tests can drive the
/// exact host checks without spawning a process.
///
/// [`HostMessage`]: crate::api::protocol::HostMessage
/// [`ExtensionMessage`]: crate::api::protocol::ExtensionMessage
pub trait ExtensionBackend: Send {
    fn handshake(&mut self, request: HandshakeRequest)
        -> Result<HandshakeResponse, ExtensionError>;

    fn invoke(&mut self, request: InvokeRequest) -> Result<InvokeOutcome, ExtensionError>;

    /// Optional cleanup hook called by [`ExtensionHost::shutdown`].
    fn shutdown(&mut self) {}
}

/// Host policy for opt-in extensions.
///
/// The default configuration enables no extensions and grants no capabilities.
/// Extensions are only accepted after an explicit [`opt_in`](Self::opt_in) and
/// per-capability [`grant`](Self::grant).
#[derive(Clone, Debug)]
pub struct ExtensionHostConfig {
    enabled: BTreeSet<String>,
    granted: CapabilitySet,
    default_timeout: Timeout,
    max_timeout: Timeout,
}

impl Default for ExtensionHostConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl ExtensionHostConfig {
    pub fn new() -> Self {
        Self {
            enabled: BTreeSet::new(),
            granted: CapabilitySet::new(),
            default_timeout: Timeout::default(),
            max_timeout: Timeout::maximum(),
        }
    }

    /// Explicitly opt in one extension id.
    pub fn opt_in(mut self, extension_id: impl Into<String>) -> Self {
        self.enabled.insert(extension_id.into());
        self
    }

    pub fn enable(&mut self, extension_id: impl Into<String>) {
        self.enabled.insert(extension_id.into());
    }

    /// Explicitly grant one capability to opted-in extensions.
    pub fn grant(mut self, capability: Capability) -> Self {
        self.granted.insert(capability);
        self
    }

    pub fn allow(&mut self, capability: Capability) {
        self.granted.insert(capability);
    }

    pub fn with_default_timeout(mut self, timeout: Timeout) -> Self {
        self.default_timeout = timeout;
        self
    }

    pub fn with_max_timeout(mut self, timeout: Timeout) -> Self {
        self.max_timeout = timeout;
        self
    }

    pub fn is_enabled(&self, extension_id: &str) -> bool {
        self.enabled.contains(extension_id)
    }

    pub fn enabled_extensions(&self) -> impl Iterator<Item = &str> {
        self.enabled.iter().map(String::as_str)
    }

    pub fn granted_capabilities(&self) -> &CapabilitySet {
        &self.granted
    }

    pub fn default_timeout(&self) -> Timeout {
        self.default_timeout
    }

    pub fn max_timeout(&self) -> Timeout {
        self.max_timeout
    }
}

/// A started extension host for one opted-in extension.
pub struct ExtensionHost {
    config: ExtensionHostConfig,
    manifest: ExtensionManifest,
    granted: CapabilitySet,
    backend: Arc<Mutex<Box<dyn ExtensionBackend>>>,
    next_request: u64,
}

impl ExtensionHost {
    /// Validate opt-in, manifest, version compatibility, grants and handshake.
    pub fn start(
        config: ExtensionHostConfig,
        manifest: ExtensionManifest,
        backend: Box<dyn ExtensionBackend>,
    ) -> Result<Self, ExtensionError> {
        if !config.is_enabled(&manifest.id) {
            return Err(ExtensionError::NotEnabled {
                extension: manifest.id.clone(),
            });
        }
        manifest.validate()?;

        manifest
            .protocol
            .ensure_compatible(ProtocolVersion::CURRENT)
            .map_err(|incompatibility| ExtensionError::ProtocolMismatch {
                extension: manifest.id.clone(),
                extension_version: manifest.protocol,
                host_version: ProtocolVersion::CURRENT,
                reason: incompatibility.to_string(),
            })?;

        if config.default_timeout().millis() > config.max_timeout().millis() {
            return Err(ExtensionError::InvalidTimeout {
                timeout_ms: config.default_timeout().millis(),
                reason: format!(
                    "default timeout exceeds the host maximum of {} ms",
                    config.max_timeout().millis()
                ),
            });
        }

        let granted = config
            .granted_capabilities()
            .intersection(&manifest.capabilities);
        let request = HandshakeRequest {
            protocol: ProtocolVersion::CURRENT,
            extension_id: manifest.id.clone(),
            granted: granted.clone(),
        };
        let backend = Arc::new(Mutex::new(backend));
        let response = run_backend(
            Arc::clone(&backend),
            "handshake".to_owned(),
            config.default_timeout(),
            None,
            move |backend| backend.handshake(request),
        )?;

        if response.protocol != manifest.protocol {
            return Err(ExtensionError::ProtocolMismatch {
                extension: manifest.id.clone(),
                extension_version: response.protocol,
                host_version: ProtocolVersion::CURRENT,
                reason: format!(
                    "handshake replied with protocol {} but the manifest declares {}",
                    response.protocol, manifest.protocol
                ),
            });
        }
        response
            .protocol
            .ensure_compatible(ProtocolVersion::CURRENT)
            .map_err(|incompatibility| ExtensionError::ProtocolMismatch {
                extension: manifest.id.clone(),
                extension_version: response.protocol,
                host_version: ProtocolVersion::CURRENT,
                reason: incompatibility.to_string(),
            })?;
        if !response.capabilities.is_subset_of(&granted) {
            let extra = response
                .capabilities
                .iter()
                .filter(|capability| !granted.contains(*capability))
                .map(|capability| capability.id().to_owned())
                .collect::<Vec<_>>()
                .join(", ");
            return Err(ExtensionError::InvalidResponse {
                reason: format!(
                    "extension handshake acknowledged capabilities the host did not grant: {extra}"
                ),
            });
        }

        Ok(Self {
            config,
            manifest,
            granted: response.capabilities,
            backend,
            next_request: 1,
        })
    }

    pub fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }

    pub fn granted_capabilities(&self) -> &CapabilitySet {
        &self.granted
    }

    pub fn command_descriptor(&self, name: &str) -> Option<&CommandDescriptor> {
        self.manifest.command(name)
    }

    /// Dispatch one versioned command through the host's policy checks.
    pub fn invoke(
        &mut self,
        command: VersionedCommand,
        document: Option<&DocumentSnapshot>,
        arguments: Value,
        options: InvokeOptions,
    ) -> Result<InvokeOutcome, ExtensionError> {
        let descriptor = self
            .manifest
            .command(&command.name)
            .cloned()
            .ok_or_else(|| ExtensionError::UnknownCommand {
                command: command.name.clone(),
            })?;
        if descriptor.version != command.version {
            return Err(ExtensionError::CommandVersionMismatch {
                command: command.name.clone(),
                requested: command.version,
                available: descriptor.version,
            });
        }

        if let Some(missing) = self
            .granted
            .missing(&descriptor.requires)
            .into_iter()
            .next()
        {
            return Err(ExtensionError::CapabilityDenied {
                capability: missing,
                command: descriptor.name.clone(),
            });
        }

        let timeout = options
            .timeout
            .unwrap_or_else(|| self.config.default_timeout());
        let max_timeout = self.config.max_timeout();
        if timeout.millis() > max_timeout.millis() {
            return Err(ExtensionError::InvalidTimeout {
                timeout_ms: timeout.millis(),
                reason: format!(
                    "requested timeout exceeds the host maximum of {} ms",
                    max_timeout.millis()
                ),
            });
        }

        let can_read_selection = self.granted.contains(Capability::SelectionRead);
        let request_document = match document {
            Some(snapshot) => {
                snapshot.validate()?;
                if self.granted.contains(Capability::DocumentRead) {
                    let mut visible = snapshot.clone();
                    if !can_read_selection {
                        visible.selection = None;
                    }
                    Some(visible)
                } else {
                    None
                }
            }
            None => None,
        };

        if descriptor.requires.contains(Capability::DocumentRead) && request_document.is_none() {
            return Err(ExtensionError::InvalidSnapshot {
                reason: format!(
                    "command `{}` requires a document snapshot, but no readable snapshot was supplied",
                    descriptor.name
                ),
            });
        }
        if descriptor.requires.contains(Capability::SelectionRead) && document.is_none() {
            return Err(ExtensionError::InvalidSnapshot {
                reason: format!(
                    "command `{}` requires a document selection context",
                    descriptor.name
                ),
            });
        }
        let selection = if can_read_selection && request_document.is_none() {
            document.and_then(|snapshot| snapshot.selection)
        } else {
            None
        };

        let id = RequestId(self.next_request);
        self.next_request = self.next_request.saturating_add(1);
        let request = InvokeRequest {
            id,
            command: command.clone(),
            timeout_ms: timeout.millis(),
            document: request_document.clone(),
            selection,
            arguments,
        };

        let outcome = run_backend(
            Arc::clone(&self.backend),
            command.name.clone(),
            timeout,
            options.cancellation,
            move |backend| backend.invoke(request),
        )?;

        self.validate_outcome(&descriptor, &command, &request_document, &outcome)?;
        Ok(outcome)
    }

    fn validate_outcome(
        &self,
        descriptor: &CommandDescriptor,
        command: &VersionedCommand,
        sent_document: &Option<DocumentSnapshot>,
        outcome: &InvokeOutcome,
    ) -> Result<(), ExtensionError> {
        match outcome {
            InvokeOutcome::Completed { message } => {
                if let Some(message) = message {
                    if message.len() > MAX_OUTPUT_BYTES {
                        return Err(ExtensionError::InvalidResponse {
                            reason: format!(
                                "command `{}` returned {} bytes of output, exceeding the {} byte limit",
                                command.name,
                                message.len(),
                                MAX_OUTPUT_BYTES
                            ),
                        });
                    }
                }
                Ok(())
            }
            InvokeOutcome::Edit { proposal } => {
                if !self.granted.contains(Capability::DocumentEdit) {
                    return Err(ExtensionError::CapabilityDenied {
                        capability: Capability::DocumentEdit,
                        command: command.name.clone(),
                    });
                }
                if !descriptor.mutates_document {
                    return Err(ExtensionError::InvalidResponse {
                        reason: format!(
                            "read-only command `{}` returned a document edit",
                            command.name
                        ),
                    });
                }
                let snapshot =
                    sent_document
                        .as_ref()
                        .ok_or_else(|| ExtensionError::InvalidSnapshot {
                            reason: format!(
                                "command `{}` returned an edit without a document snapshot",
                                command.name
                            ),
                        })?;
                proposal.check_base(snapshot.version())?;
                proposal.edit.validate_against(&snapshot.text)?;
                Ok(())
            }
        }
    }

    /// Verify the live document revision again and apply a proposed edit.
    ///
    /// Stale, wrong-document, invalid-range and read-only edits leave the
    /// document untouched and return a clear diagnostic.
    pub fn commit_edit(
        &self,
        command: &str,
        current: &DocumentSnapshot,
        proposal: &EditProposal,
    ) -> Result<DocumentSnapshot, ExtensionError> {
        if let Some(descriptor) = self.manifest.command(command) {
            if !descriptor.mutates_document {
                return Err(ExtensionError::InvalidResponse {
                    reason: format!(
                        "command `{command}` is declared read-only and cannot commit an edit"
                    ),
                });
            }
        } else {
            return Err(ExtensionError::UnknownCommand {
                command: command.to_owned(),
            });
        }
        if !self.granted.contains(Capability::DocumentEdit) {
            return Err(ExtensionError::CapabilityDenied {
                capability: Capability::DocumentEdit,
                command: command.to_owned(),
            });
        }
        current.validate()?;
        current.apply_proposal(proposal)
    }

    /// Request clean shutdown and wait up to the default timeout.
    pub fn shutdown(&mut self) -> Result<(), ExtensionError> {
        let backend = Arc::clone(&self.backend);
        run_backend(
            backend,
            "shutdown".to_owned(),
            self.config.default_timeout(),
            None,
            |backend| {
                backend.shutdown();
                Ok(())
            },
        )
    }
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic payload".to_owned()
    }
}

/// Run one backend operation on a worker thread with cancellation and timeout.
fn run_backend<R, F>(
    backend: Arc<Mutex<Box<dyn ExtensionBackend>>>,
    command: String,
    timeout: Timeout,
    cancellation: Option<CancelFlag>,
    work: F,
) -> Result<R, ExtensionError>
where
    R: Send + 'static,
    F: FnOnce(&mut dyn ExtensionBackend) -> Result<R, ExtensionError> + Send + 'static,
{
    if cancellation.as_ref().is_some_and(CancelFlag::is_cancelled) {
        return Err(ExtensionError::Cancelled { command });
    }

    let deadline = Instant::now() + timeout.as_duration();
    let worker_command = command.clone();
    let worker_cancellation = cancellation.clone();
    let (sender, receiver) = mpsc::channel();
    let spawn = thread::Builder::new()
        .name("rustpad-extension".into())
        .spawn(move || {
            let result = catch_unwind(AssertUnwindSafe(|| {
                let mut guard = match backend.try_lock() {
                    Ok(guard) => guard,
                    Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
                    Err(TryLockError::WouldBlock) => {
                        return Err(ExtensionError::ExtensionFailure {
                            message: format!(
                                "cannot run `{worker_command}` while the extension is still busy"
                            ),
                        });
                    }
                };
                if worker_cancellation
                    .as_ref()
                    .is_some_and(CancelFlag::is_cancelled)
                {
                    return Err(ExtensionError::Cancelled {
                        command: worker_command,
                    });
                }
                if Instant::now() >= deadline {
                    return Err(ExtensionError::Timeout {
                        command: worker_command,
                        timeout_ms: timeout.millis(),
                    });
                }
                work(&mut **guard)
            }));
            let result = match result {
                Ok(result) => result,
                Err(payload) => Err(ExtensionError::Panicked {
                    message: panic_message(payload),
                }),
            };
            let _ = sender.send(result);
        });
    if let Err(error) = spawn {
        return Err(ExtensionError::ExtensionFailure {
            message: format!("cannot start extension worker for `{command}`: {error}"),
        });
    }

    loop {
        if cancellation.as_ref().is_some_and(CancelFlag::is_cancelled) {
            return Err(ExtensionError::Cancelled {
                command: command.clone(),
            });
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(ExtensionError::Timeout {
                command: command.clone(),
                timeout_ms: timeout.millis(),
            });
        }
        let remaining = deadline.saturating_duration_since(now);
        let slice = remaining.min(std::time::Duration::from_millis(5));
        match receiver.recv_timeout(slice) {
            Ok(result) => return result,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(ExtensionError::ExtensionFailure {
                    message: format!(
                        "extension worker for `{command}` stopped without sending a response"
                    ),
                });
            }
        }
    }
}
