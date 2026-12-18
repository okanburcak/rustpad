//! Extension errors with stable wire codes and human-readable diagnostics.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::api::capability::Capability;
use crate::api::version::ProtocolVersion;

/// An extension host failure that can be serialized across the wire.
///
/// `code` is the stable, machine-readable diagnostic identifier. The `Display`
/// implementation is the clear user-facing diagnostic shown in the UI/status
/// area and in logs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum ExtensionError {
    /// The extension was not explicitly opted in by the user/profile.
    NotEnabled { extension: String },
    /// The extension requires an incompatible protocol version.
    ProtocolMismatch {
        extension: String,
        extension_version: ProtocolVersion,
        host_version: ProtocolVersion,
        reason: String,
    },
    /// The manifest is malformed, duplicates commands, or shadows built-ins.
    InvalidManifest { reason: String },
    /// The command is not declared by the extension manifest.
    UnknownCommand { command: String },
    /// The caller requested a different command version than was declared.
    CommandVersionMismatch {
        command: String,
        requested: u32,
        available: u32,
    },
    /// The host did not grant a capability the command requires.
    CapabilityDenied {
        command: String,
        capability: Capability,
    },
    /// The extension returned an edit for a different document than the host sent.
    WrongDocument { expected: u64, current: u64 },
    /// The document changed after the extension's snapshot was taken.
    StaleDocument {
        document: u64,
        expected_revision: u64,
        current_revision: u64,
    },
    /// A required snapshot was absent or structurally invalid.
    InvalidSnapshot { reason: String },
    /// An edit range was outside the snapshot or split a UTF-8 scalar.
    InvalidEdit { reason: String },
    /// A document edit targeted a read-only document or large-file viewer.
    ReadOnlyDocument { document: u64 },
    /// A timeout was zero or exceeded the host ceiling.
    InvalidTimeout { timeout_ms: u64, reason: String },
    /// The extension did not respond within the bounded runtime.
    Timeout { command: String, timeout_ms: u64 },
    /// The user or shell cancelled the extension request.
    Cancelled { command: String },
    /// The extension reported a failure.
    ExtensionFailure { message: String },
    /// The extension panicked or crashed while handling a request.
    Panicked { message: String },
    /// The extension replied with a protocol response the host cannot trust.
    InvalidResponse { reason: String },
}

impl ExtensionError {
    /// Stable machine-readable diagnostic code.
    pub fn code(&self) -> &'static str {
        match self {
            ExtensionError::NotEnabled { .. } => "not_enabled",
            ExtensionError::ProtocolMismatch { .. } => "protocol_mismatch",
            ExtensionError::InvalidManifest { .. } => "invalid_manifest",
            ExtensionError::UnknownCommand { .. } => "unknown_command",
            ExtensionError::CommandVersionMismatch { .. } => "command_version_mismatch",
            ExtensionError::CapabilityDenied { .. } => "capability_denied",
            ExtensionError::WrongDocument { .. } => "wrong_document",
            ExtensionError::StaleDocument { .. } => "stale_document",
            ExtensionError::InvalidSnapshot { .. } => "invalid_snapshot",
            ExtensionError::InvalidEdit { .. } => "invalid_edit",
            ExtensionError::ReadOnlyDocument { .. } => "read_only_document",
            ExtensionError::InvalidTimeout { .. } => "invalid_timeout",
            ExtensionError::Timeout { .. } => "timeout",
            ExtensionError::Cancelled { .. } => "cancelled",
            ExtensionError::ExtensionFailure { .. } => "extension_failure",
            ExtensionError::Panicked { .. } => "panicked",
            ExtensionError::InvalidResponse { .. } => "invalid_response",
        }
    }
}

impl fmt::Display for ExtensionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExtensionError::NotEnabled { extension } => write!(
                f,
                "extension `{extension}` is disabled; opt in explicitly before starting the extension host"
            ),
            ExtensionError::ProtocolMismatch {
                extension,
                extension_version,
                host_version,
                reason,
            } => write!(
                f,
                "extension `{extension}` requires protocol {extension_version}, but this host implements {host_version}: {reason}"
            ),
            ExtensionError::InvalidManifest { reason } => {
                write!(f, "invalid extension manifest: {reason}")
            }
            ExtensionError::UnknownCommand { command } => {
                write!(f, "extension command `{command}` is not declared by this extension")
            }
            ExtensionError::CommandVersionMismatch {
                command,
                requested,
                available,
            } => write!(
                f,
                "extension command `{command}` version {requested} was requested, but only version {available} is declared"
            ),
            ExtensionError::CapabilityDenied {
                command,
                capability,
            } => write!(
                f,
                "extension command `{command}` is not allowed: the host did not grant capability `{capability}` ({})",
                capability.description()
            ),
            ExtensionError::WrongDocument { expected, current } => write!(
                f,
                "extension edit targets document {expected}, while document {current} is active"
            ),
            ExtensionError::StaleDocument {
                document,
                expected_revision,
                current_revision,
            } => write!(
                f,
                "stale document edit for document {document}: extension edits revision {expected_revision}, but the current revision is {current_revision}; the edit was discarded"
            ),
            ExtensionError::InvalidSnapshot { reason } => {
                write!(f, "invalid document snapshot: {reason}")
            }
            ExtensionError::InvalidEdit { reason } => {
                write!(f, "invalid extension edit: {reason}")
            }
            ExtensionError::ReadOnlyDocument { document } => write!(
                f,
                "document {document} is read-only; extension edits cannot modify it"
            ),
            ExtensionError::InvalidTimeout {
                timeout_ms,
                reason,
            } => write!(
                f,
                "invalid extension timeout of {timeout_ms} ms: {reason}"
            ),
            ExtensionError::Timeout {
                command,
                timeout_ms,
            } => write!(
                f,
                "extension command `{command}` timed out after {timeout_ms} ms; its late response was discarded"
            ),
            ExtensionError::Cancelled { command } => write!(
                f,
                "extension command `{command}` was cancelled; its response was discarded"
            ),
            ExtensionError::ExtensionFailure { message } => {
                write!(f, "extension failed: {message}")
            }
            ExtensionError::Panicked { message } => {
                write!(f, "extension panicked while handling the request: {message}")
            }
            ExtensionError::InvalidResponse { reason } => {
                write!(f, "invalid extension response: {reason}")
            }
        }
    }
}

impl std::error::Error for ExtensionError {}
