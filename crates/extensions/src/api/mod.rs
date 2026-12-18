//! Versioned interface for opt-in RustPad extensions.
//!
//! RustPad's default editor, tools, preferences, macros and user commands are
//! built in and never depend on the extension host. Extensions are optional,
//! explicitly opted in, versioned and capability-gated:
//!
//! * [`ProtocolVersion`] defines major/minor compatibility.
//! * [`ExtensionManifest`] declares commands and requested capabilities.
//! * [`DocumentSnapshot`] is an immutable, revision-tagged view of a document.
//! * [`EditProposal`] is accepted only if its document id and revision still
//!   match the live document.
//! * [`Timeout`] bounds every request; [`ExtensionHost`] enforces timeouts,
//!   cancellation, failures, capability grants and output bounds off the GTK
//!   thread.
//!
//! The full specification and compatibility rules live in
//! `docs/extensions/README.md`.

pub mod builtin;
pub mod capability;
pub mod document;
pub mod error;
pub mod host;
pub mod protocol;
pub mod version;

pub use builtin::{
    builtin_feature, builtin_features, is_builtin_feature, is_reserved_command_name,
    is_valid_command_name, is_valid_extension_id, BuiltinFeature, BUILTIN_FEATURES,
    RESERVED_COMMAND_NAMES,
};
pub use capability::{Capability, CapabilitySet};
pub use document::{DocumentSnapshot, DocumentVersion, EditProposal, TextEdit, TextRange};
pub use error::ExtensionError;
pub use host::{CancelFlag, ExtensionBackend, ExtensionHost, ExtensionHostConfig, InvokeOptions};
pub use protocol::{
    CommandDescriptor, ExtensionManifest, ExtensionMessage, HandshakeRequest, HandshakeResponse,
    HostMessage, InvokeOutcome, InvokeRequest, RequestId, Timeout, VersionedCommand,
    DEFAULT_TIMEOUT_MS, MAX_OUTPUT_BYTES, MAX_TIMEOUT_MS,
};
pub use version::{ProtocolIncompatibility, ProtocolVersion, API_MAJOR, API_MINOR};

#[cfg(test)]
mod tests;
