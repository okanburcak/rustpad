//! Versioned wire messages, manifests, command descriptors and timeouts.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::builtin::{is_reserved_command_name, is_valid_command_name, is_valid_extension_id};
use crate::api::capability::{Capability, CapabilitySet};
use crate::api::document::{DocumentSnapshot, EditProposal, TextRange};
use crate::api::error::ExtensionError;
use crate::api::version::ProtocolVersion;

/// Default timeout for one extension request.
pub const DEFAULT_TIMEOUT_MS: u64 = Timeout::DEFAULT_MILLIS;
/// Hard ceiling enforced by the host for every extension request.
pub const MAX_TIMEOUT_MS: u64 = Timeout::MAX_MILLIS;
/// Maximum accepted UTF-8 byte length for an extension's output message.
pub const MAX_OUTPUT_BYTES: usize = 64 * 1024;

/// Bounded extension request timeout.
///
/// Values are always between 1 ms and `Timeout::MAX_MILLIS`. Construct through
/// [`Timeout::from_millis`] or [`Timeout::from_duration`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timeout {
    millis: u64,
}

impl Timeout {
    pub const DEFAULT_MILLIS: u64 = 2_000;
    pub const MAX_MILLIS: u64 = 30_000;

    pub fn from_millis(millis: u64) -> Result<Self, ExtensionError> {
        if millis == 0 {
            return Err(ExtensionError::InvalidTimeout {
                timeout_ms: millis,
                reason: "timeout must be at least 1 ms".into(),
            });
        }
        if millis > Self::MAX_MILLIS {
            return Err(ExtensionError::InvalidTimeout {
                timeout_ms: millis,
                reason: format!("timeout exceeds the {} ms host limit", Self::MAX_MILLIS),
            });
        }
        Ok(Self { millis })
    }

    pub fn from_duration(duration: Duration) -> Result<Self, ExtensionError> {
        let millis =
            u64::try_from(duration.as_millis()).map_err(|_| ExtensionError::InvalidTimeout {
                timeout_ms: u64::MAX,
                reason: "timeout is too large".into(),
            })?;
        Self::from_millis(millis)
    }

    pub const fn millis(self) -> u64 {
        self.millis
    }

    pub fn as_duration(self) -> Duration {
        Duration::from_millis(self.millis)
    }

    /// The largest timeout a host accepts.
    pub const fn maximum() -> Self {
        Self {
            millis: Self::MAX_MILLIS,
        }
    }
}

impl Default for Timeout {
    fn default() -> Self {
        Self {
            millis: Self::DEFAULT_MILLIS,
        }
    }
}

/// Correlates one host request with its response.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RequestId(pub u64);

/// A command name plus the exact command schema version.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct VersionedCommand {
    pub name: String,
    pub version: u32,
}

impl VersionedCommand {
    pub fn new(name: impl Into<String>, version: u32) -> Self {
        Self {
            name: name.into(),
            version,
        }
    }
}

/// Static declaration of one command contributed by an extension.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandDescriptor {
    pub name: String,
    /// Positive command schema version. Invocations must match exactly.
    pub version: u32,
    pub title: String,
    #[serde(default)]
    pub description: String,
    /// Capabilities checked by the host before the command is dispatched.
    #[serde(default)]
    pub requires: CapabilitySet,
    /// Read-only commands (false) may never return an edit.
    #[serde(default)]
    pub mutates_document: bool,
}

impl CommandDescriptor {
    pub fn new(name: impl Into<String>, version: u32, title: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            version,
            title: title.into(),
            description: String::new(),
            requires: CapabilitySet::new(),
            mutates_document: false,
        }
    }

    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }

    pub fn requiring(mut self, capabilities: CapabilitySet) -> Self {
        self.requires = capabilities;
        self
    }

    pub fn mutating(mut self, mutates_document: bool) -> Self {
        self.mutates_document = mutates_document;
        self
    }
}

/// Declarative manifest for one opt-in extension.
///
/// Unknown JSON fields are ignored for forward compatibility inside the same
/// protocol major version. Unknown capability identifiers are rejected.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionManifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub protocol: ProtocolVersion,
    #[serde(default)]
    pub description: String,
    /// Capabilities the extension declares it may use.
    #[serde(default)]
    pub capabilities: CapabilitySet,
    #[serde(default)]
    pub commands: Vec<CommandDescriptor>,
}

impl ExtensionManifest {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        version: impl Into<String>,
        protocol: ProtocolVersion,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            version: version.into(),
            protocol,
            description: String::new(),
            capabilities: CapabilitySet::new(),
            commands: Vec::new(),
        }
    }

    pub fn with_capabilities(mut self, capabilities: CapabilitySet) -> Self {
        self.capabilities = capabilities;
        self
    }

    pub fn with_command(mut self, command: CommandDescriptor) -> Self {
        self.commands.push(command);
        self
    }

    pub fn command(&self, name: &str) -> Option<&CommandDescriptor> {
        self.commands.iter().find(|command| command.name == name)
    }

    /// Validate structure, reserved names, capability declarations and
    /// mutating-command requirements. Protocol compatibility is checked by the
    /// host because it depends on the host version.
    pub fn validate(&self) -> Result<(), ExtensionError> {
        if !is_valid_extension_id(&self.id) {
            return Err(ExtensionError::InvalidManifest {
                reason: format!(
                    "extension id `{}` must be 1-128 lowercase ASCII letters, digits, '.', '_' or '-'",
                    self.id
                ),
            });
        }
        if self.name.trim().is_empty() {
            return Err(ExtensionError::InvalidManifest {
                reason: format!("extension `{}` has an empty display name", self.id),
            });
        }
        if self.version.trim().is_empty() {
            return Err(ExtensionError::InvalidManifest {
                reason: format!("extension `{}` has an empty version", self.id),
            });
        }

        let mut seen = std::collections::BTreeSet::new();
        for command in &self.commands {
            command.validate()?;
            if !seen.insert(command.name.as_str()) {
                return Err(ExtensionError::InvalidManifest {
                    reason: format!(
                        "extension `{}` declares command `{}` more than once",
                        self.id, command.name
                    ),
                });
            }
            if is_reserved_command_name(&command.name) {
                return Err(ExtensionError::InvalidManifest {
                    reason: format!(
                        "command `{}` collides with a built-in RustPad function; default functions stay intrinsic and cannot be overridden",
                        command.name
                    ),
                });
            }
            let missing = self.capabilities.missing(&command.requires);
            if let Some(capability) = missing.first() {
                return Err(ExtensionError::InvalidManifest {
                    reason: format!(
                        "command `{}` requires capability `{capability}`, which extension `{}` did not declare",
                        command.name, self.id
                    ),
                });
            }
            if command.mutates_document {
                for required in [Capability::DocumentRead, Capability::DocumentEdit] {
                    if !command.requires.contains(required) {
                        return Err(ExtensionError::InvalidManifest {
                            reason: format!(
                                "mutating command `{}` must require capability `{required}`",
                                command.name
                            ),
                        });
                    }
                }
            }
        }
        Ok(())
    }
}

impl CommandDescriptor {
    pub fn validate(&self) -> Result<(), ExtensionError> {
        if !is_valid_command_name(&self.name) {
            return Err(ExtensionError::InvalidManifest {
                reason: format!(
                    "command name `{}` must be 1-128 lowercase ASCII letters, digits, '.', '_' or '-'",
                    self.name
                ),
            });
        }
        if self.version == 0 {
            return Err(ExtensionError::InvalidManifest {
                reason: format!("command `{}` must use a positive version number", self.name),
            });
        }
        if self.title.trim().is_empty() {
            return Err(ExtensionError::InvalidManifest {
                reason: format!("command `{}` has an empty title", self.name),
            });
        }
        Ok(())
    }
}

/// Host-to-extension handshake fields.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandshakeRequest {
    pub protocol: ProtocolVersion,
    pub extension_id: String,
    /// Capabilities granted to this extension for its lifetime.
    pub granted: CapabilitySet,
}

/// Extension-to-host handshake reply.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandshakeResponse {
    pub protocol: ProtocolVersion,
    /// Effective capabilities acknowledged by the extension.
    pub capabilities: CapabilitySet,
}

/// One bounded invocation sent to an extension.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InvokeRequest {
    pub id: RequestId,
    pub command: VersionedCommand,
    pub timeout_ms: u64,
    /// Present only when the host granted `document.read`.
    #[serde(default)]
    pub document: Option<DocumentSnapshot>,
    /// Selection range for commands that can see the selection without the document.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection: Option<TextRange>,
    #[serde(default)]
    pub arguments: Value,
}

/// Result returned by an extension for one invocation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InvokeOutcome {
    Completed {
        #[serde(default)]
        message: Option<String>,
    },
    Edit {
        proposal: EditProposal,
    },
}

impl InvokeOutcome {
    pub fn completed() -> Self {
        Self::Completed { message: None }
    }

    pub fn completed_with(message: impl Into<String>) -> Self {
        Self::Completed {
            message: Some(message.into()),
        }
    }

    pub fn edit(proposal: EditProposal) -> Self {
        Self::Edit { proposal }
    }
}

/// Versioned host-to-extension message (JSON tagged by `type`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostMessage {
    Handshake { handshake: HandshakeRequest },
    Invoke { request: InvokeRequest },
    Cancel { id: RequestId },
    Shutdown,
}

/// Versioned extension-to-host message (JSON tagged by `type`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ExtensionMessage {
    Ready {
        handshake: HandshakeResponse,
    },
    Result {
        id: RequestId,
        outcome: InvokeOutcome,
    },
    Failed {
        id: RequestId,
        error: ExtensionError,
    },
}

impl HostMessage {
    /// Envelope kind name used in documentation and diagnostics.
    pub fn kind(&self) -> &'static str {
        match self {
            HostMessage::Handshake { .. } => "handshake",
            HostMessage::Invoke { .. } => "invoke",
            HostMessage::Cancel { .. } => "cancel",
            HostMessage::Shutdown => "shutdown",
        }
    }
}

impl ExtensionMessage {
    pub fn kind(&self) -> &'static str {
        match self {
            ExtensionMessage::Ready { .. } => "ready",
            ExtensionMessage::Result { .. } => "result",
            ExtensionMessage::Failed { .. } => "failed",
        }
    }
}
