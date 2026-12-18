//! Optional process plugin host for RustPad extensions.
//!
//! Installed extensions live in directories with a `manifest.json` (validated
//! by [`crate::api::ExtensionManifest`]) and either `launch.json` or a default
//! `extension.py` / `extension.sh` / `extension` entry point. Only extensions
//! explicitly enabled in [`PluginHostConfig`] and compatible with
//! [`crate::api::ProtocolVersion::CURRENT`] are spawned.
//!
//! Each process speaks the versioned newline-delimited JSON protocol defined
//! in [`crate::api::protocol`]. The host enforces manifest validation,
//! capability grants, per-request timeouts, output bounds, request budgets and
//! document revision checks. Failures, crashes, malformed replies and
//! incompatible extensions are recorded on that extension's status only; the
//! editor and all intrinsic [`crate::api::builtin::BUILTIN_FEATURES`] remain
//! available when no extension is installed or enabled.

mod manager;
mod process;

pub use manager::{
    ExtensionManager, ExtensionState, ExtensionStatus, HostCommand, HostJob, PluginHost,
    PluginHostConfig, SharedPluginHost, DEFAULT_MAX_ARGUMENT_BYTES, DEFAULT_MAX_REQUESTS,
    EXAMPLE_EXTENSION_ID,
};
pub use process::{LaunchSpec, ProcessBackend, ProcessControl, MAX_WIRE_LINE_BYTES};

#[cfg(test)]
mod tests;
