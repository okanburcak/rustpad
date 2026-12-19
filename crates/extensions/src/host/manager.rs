//! Discovery and lifecycle management for opt-in extension processes.
//!
//! [`PluginHost`] scans an extensions directory, but only starts extensions
//! that the user explicitly enabled and whose declared protocol version is
//! compatible with this host. Failures are recorded per extension and never
//! propagate into the main editor or affect RustPad's intrinsic features.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use serde_json::Value;

use crate::api::{
    CancelFlag, Capability, CapabilitySet, CommandDescriptor, DocumentSnapshot, EditProposal,
    ExtensionError, ExtensionHost, ExtensionHostConfig, ExtensionManifest, InvokeOptions,
    InvokeOutcome, ProtocolVersion, Timeout, VersionedCommand,
};

use super::process::{LaunchSpec, ProcessBackend, ProcessControl};

/// Default maximum serialized size of request arguments.
pub const DEFAULT_MAX_ARGUMENT_BYTES: usize = 64 * 1024;
/// Default lifetime request budget for one extension instance.
pub const DEFAULT_MAX_REQUESTS: usize = 10_000;
/// Id of the harmless sample extension shipped in `examples/extension/`.
pub const EXAMPLE_EXTENSION_ID: &str = "example.count";

/// Configuration for [`PluginHost`].
///
/// The default configuration installs and enables no extensions and grants no
/// capabilities. Extensions must be discovered from an explicit directory and
/// opted in by id before they are launched.
#[derive(Clone, Debug)]
pub struct PluginHostConfig {
    extensions_dir: Option<PathBuf>,
    host: ExtensionHostConfig,
    max_argument_bytes: usize,
    max_requests_per_extension: usize,
}

impl Default for PluginHostConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl PluginHostConfig {
    pub fn new() -> Self {
        Self {
            extensions_dir: None,
            host: ExtensionHostConfig::new(),
            max_argument_bytes: DEFAULT_MAX_ARGUMENT_BYTES,
            max_requests_per_extension: DEFAULT_MAX_REQUESTS,
        }
    }

    pub fn with_extensions_dir(mut self, directory: impl Into<PathBuf>) -> Self {
        self.extensions_dir = Some(directory.into());
        self
    }

    pub fn extensions_dir(&self) -> Option<&Path> {
        self.extensions_dir.as_deref()
    }

    /// Explicitly opt in one extension id.
    pub fn opt_in(mut self, extension_id: impl Into<String>) -> Self {
        self.host.enable(extension_id);
        self
    }

    /// Alias for [`opt_in`](Self::opt_in) for configuration builders.
    pub fn enable(mut self, extension_id: impl Into<String>) -> Self {
        self.host.enable(extension_id);
        self
    }

    /// Explicitly grant one capability to opted-in extensions.
    pub fn grant(mut self, capability: Capability) -> Self {
        self.host.allow(capability);
        self
    }

    /// Alias for [`grant`](Self::grant).
    pub fn allow(mut self, capability: Capability) -> Self {
        self.host.allow(capability);
        self
    }

    pub fn with_default_timeout(mut self, timeout: Timeout) -> Self {
        self.host = self.host.clone().with_default_timeout(timeout);
        self
    }

    pub fn with_max_timeout(mut self, timeout: Timeout) -> Self {
        self.host = self.host.clone().with_max_timeout(timeout);
        self
    }

    pub fn with_max_argument_bytes(mut self, bytes: usize) -> Self {
        self.max_argument_bytes = bytes;
        self
    }

    pub fn with_max_requests(mut self, requests: usize) -> Self {
        self.max_requests_per_extension = requests;
        self
    }

    pub fn host_config(&self) -> &ExtensionHostConfig {
        &self.host
    }

    pub fn max_argument_bytes(&self) -> usize {
        self.max_argument_bytes
    }

    pub fn max_requests_per_extension(&self) -> usize {
        self.max_requests_per_extension
    }

    pub fn enabled_extensions(&self) -> impl Iterator<Item = &str> {
        self.host.enabled_extensions()
    }
}

/// Lifecycle state shown for one discovered extension.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtensionState {
    /// Present on disk, known to be compatible, but not enabled.
    Disabled,
    /// Rejected because its protocol version is not compatible.
    Incompatible,
    /// Manifest, launch configuration, handshake or runtime failed.
    Failed,
    /// Enabled and currently running.
    Running,
}

/// Snapshot of one installed extension for menus, preferences and diagnostics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionStatus {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub protocol: Option<ProtocolVersion>,
    pub directory: Option<PathBuf>,
    pub enabled: bool,
    pub compatible: bool,
    pub running: bool,
    pub state: ExtensionState,
    pub commands: Vec<CommandDescriptor>,
    pub error: Option<String>,
    pub requests: usize,
    pub max_requests: usize,
}

/// One command contributed by an installed extension.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostCommand {
    pub extension_id: String,
    pub name: String,
    pub version: u32,
    pub title: String,
    pub description: String,
    pub requires: CapabilitySet,
    pub mutates_document: bool,
}

impl HostCommand {
    pub fn versioned(&self) -> VersionedCommand {
        VersionedCommand::new(self.name.clone(), self.version)
    }
}

struct ExtensionSlot {
    directory: PathBuf,
    manifest: Option<ExtensionManifest>,
    launch: Option<LaunchSpec>,
    load_error: Option<ExtensionError>,
    compatibility_error: Option<ExtensionError>,
    launch_error: Option<ExtensionError>,
    enabled: bool,
    host: Option<ExtensionHost>,
    control: Option<ProcessControl>,
    runtime_error: Option<ExtensionError>,
    requests: usize,
}

impl ExtensionSlot {
    fn id(&self) -> String {
        self.manifest
            .as_ref()
            .map(|manifest| manifest.id.clone())
            .unwrap_or_else(|| directory_id(&self.directory))
    }

    fn first_error(&self) -> Option<&ExtensionError> {
        self.load_error
            .as_ref()
            .or(self.compatibility_error.as_ref())
            .or(self.launch_error.as_ref())
            .or(self.runtime_error.as_ref())
    }

    fn status(&self, key: &str, max_requests: usize) -> ExtensionStatus {
        let manifest = self.manifest.as_ref();
        let compatible =
            manifest.is_some() && self.load_error.is_none() && self.compatibility_error.is_none();
        let running = self.host.is_some();
        let state = if self.compatibility_error.is_some() {
            ExtensionState::Incompatible
        } else if self.load_error.is_some()
            || self.launch_error.is_some()
            || self.runtime_error.is_some()
        {
            ExtensionState::Failed
        } else if running {
            ExtensionState::Running
        } else {
            ExtensionState::Disabled
        };
        ExtensionStatus {
            id: manifest
                .map(|manifest| manifest.id.clone())
                .unwrap_or_else(|| key.to_owned()),
            name: manifest
                .map(|manifest| manifest.name.clone())
                .unwrap_or_else(|| key.to_owned()),
            version: manifest
                .map(|manifest| manifest.version.clone())
                .unwrap_or_default(),
            description: manifest
                .map(|manifest| manifest.description.clone())
                .unwrap_or_default(),
            protocol: manifest.map(|manifest| manifest.protocol),
            directory: Some(self.directory.clone()),
            enabled: self.enabled,
            compatible,
            running,
            state,
            commands: manifest
                .map(|manifest| manifest.commands.clone())
                .unwrap_or_default(),
            error: self.first_error().map(ToString::to_string),
            requests: self.requests,
            max_requests,
        }
    }
}

/// Manager for optional, explicitly opted-in extension processes.
pub struct PluginHost {
    config: PluginHostConfig,
    slots: BTreeMap<String, ExtensionSlot>,
    /// Explicit user grants per extension. A missing entry falls back to the
    /// host-wide grants from [`PluginHostConfig`] (empty by default). Keeping
    /// grants per extension prevents one opted-in extension's capabilities
    /// from being handed to another when it is enabled later.
    extension_grants: BTreeMap<String, CapabilitySet>,
    scan_errors: Vec<String>,
}

impl Default for PluginHost {
    fn default() -> Self {
        Self::new(PluginHostConfig::default())
    }
}

impl PluginHost {
    /// Discover extensions in the configured directory and start the ones the
    /// user opted in to. Discovery and startup failures are isolated per
    /// extension and recorded in [`list`](Self::list).
    pub fn new(config: PluginHostConfig) -> Self {
        let mut host = Self {
            config,
            slots: BTreeMap::new(),
            extension_grants: BTreeMap::new(),
            scan_errors: Vec::new(),
        };
        host.discover();
        let enabled_ids: Vec<String> = host
            .slots
            .iter()
            .filter(|(_, slot)| slot.enabled)
            .map(|(id, _)| id.clone())
            .collect();
        for id in enabled_ids {
            let _ = host.start_slot(&id);
        }
        host
    }

    /// Convenience constructor for an extensions directory with no extensions
    /// enabled and no capabilities granted.
    pub fn from_directory(directory: impl Into<PathBuf>) -> Self {
        Self::new(PluginHostConfig::new().with_extensions_dir(directory))
    }

    pub fn config(&self) -> &PluginHostConfig {
        &self.config
    }

    /// Non-fatal problems encountered while scanning the extensions directory.
    pub fn scan_errors(&self) -> &[String] {
        &self.scan_errors
    }

    fn discover(&mut self) {
        self.slots.clear();
        self.scan_errors.clear();
        let Some(directory) = self.config.extensions_dir.clone() else {
            return;
        };
        if !directory.exists() {
            return;
        }
        let extension_dirs = if directory.join("manifest.json").is_file() {
            vec![directory.clone()]
        } else {
            let entries = match fs::read_dir(&directory) {
                Ok(entries) => entries,
                Err(error) => {
                    self.scan_errors.push(format!(
                        "cannot read extensions directory {}: {error}",
                        directory.display()
                    ));
                    return;
                }
            };
            let mut paths: Vec<PathBuf> = entries
                .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                .filter(|path| path.is_dir())
                .collect();
            paths.sort();
            paths
        };

        for extension_dir in extension_dirs {
            let slot = load_slot(&extension_dir, &self.config.host);
            let base_id = slot.id();
            let mut key = base_id.clone();
            let mut suffix = 1usize;
            while self.slots.contains_key(&key) {
                key = format!("{base_id}#{suffix}");
                suffix += 1;
            }
            self.slots.insert(key, slot);
        }
    }

    /// Re-scan the configured directory and restart every enabled extension.
    pub fn reload(&mut self) -> Result<(), ExtensionError> {
        let mut enabled_ids: BTreeSet<String> = self
            .slots
            .iter()
            .filter(|(_, slot)| slot.enabled)
            .map(|(_, slot)| slot.id())
            .collect();
        for id in self.config.host.enabled_extensions() {
            enabled_ids.insert(id.to_owned());
        }
        for slot in self.slots.values_mut() {
            stop_slot(slot);
        }
        self.discover();
        for slot in self.slots.values_mut() {
            let matches = enabled_ids.contains(&slot.id())
                || slot
                    .manifest
                    .as_ref()
                    .is_some_and(|manifest| enabled_ids.contains(&manifest.id));
            if matches {
                slot.enabled = true;
            }
        }
        let ids: Vec<String> = self
            .slots
            .iter()
            .filter(|(_, slot)| slot.enabled)
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            let _ = self.start_slot(&id);
        }
        Ok(())
    }

    /// List every discovered extension, sorted by id/directory.
    pub fn list(&self) -> Vec<ExtensionStatus> {
        self.slots
            .iter()
            .map(|(key, slot)| slot.status(key, self.config.max_requests_per_extension))
            .collect()
    }

    /// Status for one extension id (or discovery key for a malformed entry).
    pub fn extension(&self, id: &str) -> Option<ExtensionStatus> {
        self.slots
            .get(id)
            .map(|slot| slot.status(id, self.config.max_requests_per_extension))
    }

    pub fn is_enabled(&self, id: &str) -> bool {
        self.slots.get(id).is_some_and(|slot| slot.enabled)
    }

    pub fn is_running(&self, id: &str) -> bool {
        self.slots.get(id).is_some_and(|slot| slot.host.is_some())
    }

    pub fn enabled_extensions(&self) -> Vec<String> {
        self.slots
            .iter()
            .filter(|(_, slot)| slot.enabled)
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// All commands declared by discovered extensions.
    pub fn commands(&self) -> Vec<HostCommand> {
        let mut commands = Vec::new();
        for slot in self.slots.values() {
            if let Some(manifest) = &slot.manifest {
                for descriptor in &manifest.commands {
                    commands.push(HostCommand {
                        extension_id: manifest.id.clone(),
                        name: descriptor.name.clone(),
                        version: descriptor.version,
                        title: descriptor.title.clone(),
                        description: descriptor.description.clone(),
                        requires: descriptor.requires.clone(),
                        mutates_document: descriptor.mutates_document,
                    });
                }
            }
        }
        commands
    }

    /// Commands contributed by currently running extensions.
    pub fn running_commands(&self) -> Vec<HostCommand> {
        let mut commands = Vec::new();
        for slot in self.slots.values() {
            if slot.host.is_none() {
                continue;
            }
            if let Some(manifest) = &slot.manifest {
                for descriptor in &manifest.commands {
                    commands.push(HostCommand {
                        extension_id: manifest.id.clone(),
                        name: descriptor.name.clone(),
                        version: descriptor.version,
                        title: descriptor.title.clone(),
                        description: descriptor.description.clone(),
                        requires: descriptor.requires.clone(),
                        mutates_document: descriptor.mutates_document,
                    });
                }
            }
        }
        commands
    }

    /// Opt in to an extension and start a fresh process for it.
    pub fn enable(&mut self, id: &str) -> Result<(), ExtensionError> {
        let Some(slot) = self.slots.get_mut(id) else {
            return Err(ExtensionError::ExtensionFailure {
                message: format!("extension `{id}` is not installed"),
            });
        };
        slot.enabled = true;
        if slot.host.is_some() {
            return Ok(());
        }
        self.start_slot(id)
    }

    /// Opt in to an extension with an explicit capability grant set and start
    /// a fresh process for it. If the grant set changes while the extension is
    /// running, the process is restarted so the handshake matches the new
    /// grants. The default configuration still grants nothing.
    pub fn enable_with_capabilities(
        &mut self,
        id: &str,
        capabilities: CapabilitySet,
    ) -> Result<(), ExtensionError> {
        if !self.slots.contains_key(id) {
            return Err(ExtensionError::ExtensionFailure {
                message: format!("extension `{id}` is not installed"),
            });
        }
        let changed = self.extension_grants.get(id) != Some(&capabilities);
        self.extension_grants.insert(id.to_owned(), capabilities);
        let restart = {
            let slot = self.slots.get_mut(id).expect("checked above");
            let restart = changed && slot.host.is_some();
            if restart {
                stop_slot(slot);
            }
            slot.enabled = true;
            restart
        };
        let running = self.slots.get(id).is_some_and(|slot| slot.host.is_some());
        if running && !restart {
            return Ok(());
        }
        self.start_slot(id)
    }

    /// Explicit grants recorded for `id`, if any.
    pub fn extension_grants(&self, id: &str) -> Option<&CapabilitySet> {
        self.extension_grants.get(id)
    }

    /// Disable an extension and terminate its process. Idempotent for known
    /// extensions; built-in RustPad functions are unaffected. Explicit grants
    /// are revoked so a later plain enable cannot regain them accidentally.
    pub fn disable(&mut self, id: &str) -> Result<(), ExtensionError> {
        let Some(slot) = self.slots.get_mut(id) else {
            return Err(ExtensionError::ExtensionFailure {
                message: format!("extension `{id}` is not installed"),
            });
        };
        slot.enabled = false;
        stop_slot(slot);
        self.extension_grants.remove(id);
        Ok(())
    }

    /// Stop and start an extension again with a fresh process, request budget
    /// and state. Restarting also re-enables the extension.
    pub fn restart(&mut self, id: &str) -> Result<(), ExtensionError> {
        let Some(slot) = self.slots.get_mut(id) else {
            return Err(ExtensionError::ExtensionFailure {
                message: format!("extension `{id}` is not installed"),
            });
        };
        slot.enabled = true;
        slot.runtime_error = None;
        stop_slot(slot);
        self.start_slot(id)
    }

    /// Stop every running extension process without changing discovery.
    pub fn shutdown_all(&mut self) {
        for slot in self.slots.values_mut() {
            stop_slot(slot);
        }
    }

    fn start_slot(&mut self, id: &str) -> Result<(), ExtensionError> {
        let host_config = self.config.host_config().clone();
        let default_timeout = host_config.default_timeout();
        let extension_grants = self.extension_grants.get(id).cloned();
        let Some(slot) = self.slots.get_mut(id) else {
            return Err(ExtensionError::ExtensionFailure {
                message: format!("extension `{id}` is not installed"),
            });
        };
        if slot.host.is_some() {
            return Ok(());
        }
        slot.runtime_error = None;
        slot.requests = 0;

        let extension_id = slot.id();
        if !slot.enabled {
            return Err(ExtensionError::NotEnabled {
                extension: extension_id,
            });
        }
        if let Some(error) = slot
            .load_error
            .clone()
            .or_else(|| slot.compatibility_error.clone())
            .or_else(|| slot.launch_error.clone())
        {
            slot.runtime_error = Some(error.clone());
            return Err(error);
        }
        let Some(manifest) = slot.manifest.clone() else {
            let error = ExtensionError::InvalidManifest {
                reason: format!(
                    "extension directory {} has no usable manifest",
                    slot.directory.display()
                ),
            };
            slot.runtime_error = Some(error.clone());
            return Err(error);
        };
        if let Err(incompatibility) = manifest
            .protocol
            .ensure_compatible(ProtocolVersion::CURRENT)
        {
            let error = ExtensionError::ProtocolMismatch {
                extension: manifest.id.clone(),
                extension_version: manifest.protocol,
                host_version: ProtocolVersion::CURRENT,
                reason: incompatibility.to_string(),
            };
            slot.runtime_error = Some(error.clone());
            return Err(error);
        }
        let Some(launch) = slot.launch.clone() else {
            let error = ExtensionError::ExtensionFailure {
                message: format!(
                    "extension `{}` has no launch configuration (add launch.json or extension.py/extension.sh)",
                    manifest.id
                ),
            };
            slot.runtime_error = Some(error.clone());
            return Err(error);
        };

        let granted =
            extension_grants.unwrap_or_else(|| host_config.granted_capabilities().clone());
        let mut per_extension = ExtensionHostConfig::new()
            .opt_in(manifest.id.clone())
            .with_default_timeout(host_config.default_timeout())
            .with_max_timeout(host_config.max_timeout());
        for capability in granted.iter() {
            per_extension.allow(capability);
        }

        let (backend, control) = match ProcessBackend::spawn(&launch, default_timeout) {
            Ok(pair) => pair,
            Err(error) => {
                slot.runtime_error = Some(error.clone());
                return Err(error);
            }
        };
        match ExtensionHost::start(per_extension, manifest, Box::new(backend)) {
            Ok(host) => {
                slot.host = Some(host);
                slot.control = Some(control);
                slot.runtime_error = None;
                slot.requests = 0;
                Ok(())
            }
            Err(error) => {
                control.terminate();
                slot.control = None;
                slot.runtime_error = Some(error.clone());
                Err(error)
            }
        }
    }

    /// Dispatch one exact versioned command through the host policy checks.
    pub fn invoke(
        &mut self,
        extension_id: &str,
        command: VersionedCommand,
        document: Option<&DocumentSnapshot>,
        arguments: Value,
        options: InvokeOptions,
    ) -> Result<InvokeOutcome, ExtensionError> {
        let argument_bytes = serde_json::to_vec(&arguments)
            .map(|encoded| encoded.len())
            .unwrap_or(usize::MAX);
        if argument_bytes > self.config.max_argument_bytes {
            return Err(ExtensionError::ExtensionFailure {
                message: format!(
                    "extension request arguments are {argument_bytes} bytes, exceeding the {} byte limit",
                    self.config.max_argument_bytes
                ),
            });
        }
        if options
            .cancellation
            .as_ref()
            .is_some_and(CancelFlag::is_cancelled)
        {
            return Err(ExtensionError::Cancelled {
                command: command.name.clone(),
            });
        }

        let max_requests = self.config.max_requests_per_extension;
        let control = {
            let Some(slot) = self.slots.get_mut(extension_id) else {
                return Err(ExtensionError::ExtensionFailure {
                    message: format!("extension `{extension_id}` is not installed"),
                });
            };
            if !slot.enabled {
                return Err(ExtensionError::NotEnabled {
                    extension: extension_id.to_owned(),
                });
            }
            if slot.host.is_none() {
                return Err(slot.first_error().cloned().unwrap_or_else(|| {
                    ExtensionError::ExtensionFailure {
                        message: format!(
                            "extension `{extension_id}` is not running; enable or restart it"
                        ),
                    }
                }));
            }
            if slot.requests >= max_requests {
                return Err(ExtensionError::ExtensionFailure {
                    message: format!(
                        "extension `{extension_id}` reached its limit of {max_requests} requests; restart or disable it"
                    ),
                });
            }
            slot.requests = slot.requests.saturating_add(1);
            slot.control.clone()
        };

        let cancellation = options.cancellation.clone();
        let (stop_sender, stop_receiver) = mpsc::channel::<()>();
        let watcher = match (cancellation, control.clone()) {
            (Some(flag), Some(control)) => {
                let spawned = thread::Builder::new()
                    .name("rustpad-extension-cancel".into())
                    .spawn(move || loop {
                        match stop_receiver.recv_timeout(Duration::from_millis(5)) {
                            Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
                            Err(RecvTimeoutError::Timeout) => {
                                if flag.is_cancelled() {
                                    control.terminate();
                                    break;
                                }
                            }
                        }
                    });
                spawned.ok()
            }
            _ => None,
        };

        let result = {
            let slot = self
                .slots
                .get_mut(extension_id)
                .expect("extension slot checked above");
            let host = slot.host.as_mut().expect("extension host checked above");
            host.invoke(command, document, arguments, options)
        };
        let _ = stop_sender.send(());
        if let Some(watcher) = watcher {
            let _ = watcher.join();
        }

        if let Err(error) = &result {
            let severe = matches!(
                error,
                ExtensionError::Timeout { .. }
                    | ExtensionError::Cancelled { .. }
                    | ExtensionError::Panicked { .. }
            );
            if severe {
                if let Some(control) = &control {
                    control.terminate();
                }
            }
            let alive = match &control {
                Some(control) => control.is_alive(),
                None => true,
            };
            if severe || !alive {
                if let Some(slot) = self.slots.get_mut(extension_id) {
                    slot.host = None;
                    if let Some(control) = slot.control.take() {
                        control.terminate();
                    }
                    slot.runtime_error = Some(error.clone());
                }
            }
        }
        result
    }

    /// Resolve the declared command version and invoke it.
    pub fn invoke_command(
        &mut self,
        extension_id: &str,
        command_name: &str,
        document: Option<&DocumentSnapshot>,
        arguments: Value,
        options: InvokeOptions,
    ) -> Result<InvokeOutcome, ExtensionError> {
        let version = {
            let Some(slot) = self.slots.get(extension_id) else {
                return Err(ExtensionError::ExtensionFailure {
                    message: format!("extension `{extension_id}` is not installed"),
                });
            };
            let Some(manifest) = &slot.manifest else {
                return Err(ExtensionError::InvalidManifest {
                    reason: format!("extension `{extension_id}` has no valid manifest"),
                });
            };
            let Some(descriptor) = manifest.command(command_name) else {
                return Err(ExtensionError::UnknownCommand {
                    command: command_name.to_owned(),
                });
            };
            descriptor.version
        };
        self.invoke(
            extension_id,
            VersionedCommand::new(command_name, version),
            document,
            arguments,
            options,
        )
    }

    /// Invoke a command by name, resolving it against currently running
    /// extensions.
    pub fn invoke_named(
        &mut self,
        command_name: &str,
        document: Option<&DocumentSnapshot>,
        arguments: Value,
        options: InvokeOptions,
    ) -> Result<InvokeOutcome, ExtensionError> {
        let found = self
            .slots
            .values()
            .filter(|slot| slot.host.is_some())
            .filter_map(|slot| {
                let manifest = slot.manifest.as_ref()?;
                let descriptor = manifest.command(command_name)?;
                Some((manifest.id.clone(), descriptor.version))
            })
            .next();
        let Some((extension_id, version)) = found else {
            return Err(ExtensionError::UnknownCommand {
                command: command_name.to_owned(),
            });
        };
        self.invoke(
            &extension_id,
            VersionedCommand::new(command_name, version),
            document,
            arguments,
            options,
        )
    }

    /// Verify the live document revision and apply an extension edit proposal.
    pub fn commit_edit(
        &self,
        extension_id: &str,
        command: &str,
        current: &DocumentSnapshot,
        proposal: &EditProposal,
    ) -> Result<DocumentSnapshot, ExtensionError> {
        let Some(slot) = self.slots.get(extension_id) else {
            return Err(ExtensionError::ExtensionFailure {
                message: format!("extension `{extension_id}` is not installed"),
            });
        };
        if !slot.enabled {
            return Err(ExtensionError::NotEnabled {
                extension: extension_id.to_owned(),
            });
        }
        let Some(host) = slot.host.as_ref() else {
            return Err(slot.first_error().cloned().unwrap_or_else(|| {
                ExtensionError::ExtensionFailure {
                    message: format!("extension `{extension_id}` is not running"),
                }
            }));
        };
        host.commit_edit(command, current, proposal)
    }
}

impl Drop for PluginHost {
    fn drop(&mut self) {
        for slot in self.slots.values_mut() {
            stop_slot(slot);
        }
    }
}

fn stop_slot(slot: &mut ExtensionSlot) {
    if let Some(mut host) = slot.host.take() {
        let _ = host.shutdown();
    }
    if let Some(control) = slot.control.take() {
        control.terminate();
    }
    slot.runtime_error = None;
    slot.requests = 0;
}

fn directory_id(directory: &Path) -> String {
    directory
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("extension")
        .to_owned()
}

fn parse_manifest(directory: &Path) -> Result<(ExtensionManifest, Value), ExtensionError> {
    let manifest_path = directory.join("manifest.json");
    let text =
        fs::read_to_string(&manifest_path).map_err(|error| ExtensionError::InvalidManifest {
            reason: format!("cannot read {}: {error}", manifest_path.display()),
        })?;
    let raw: Value =
        serde_json::from_str(&text).map_err(|error| ExtensionError::InvalidManifest {
            reason: format!("{} is not valid JSON: {error}", manifest_path.display()),
        })?;
    let manifest: ExtensionManifest =
        serde_json::from_value(raw.clone()).map_err(|error| ExtensionError::InvalidManifest {
            reason: format!(
                "{} is not a valid manifest: {error}",
                manifest_path.display()
            ),
        })?;
    Ok((manifest, raw))
}

fn load_slot(directory: &Path, host_config: &ExtensionHostConfig) -> ExtensionSlot {
    let mut slot = ExtensionSlot {
        directory: directory.to_path_buf(),
        manifest: None,
        launch: None,
        load_error: None,
        compatibility_error: None,
        launch_error: None,
        enabled: false,
        host: None,
        control: None,
        runtime_error: None,
        requests: 0,
    };

    let (manifest, raw) = match parse_manifest(directory) {
        Ok(parsed) => parsed,
        Err(error) => {
            slot.load_error = Some(error);
            return slot;
        }
    };
    if let Err(error) = manifest.validate() {
        slot.load_error = Some(error);
    }
    if let Err(incompatibility) = manifest
        .protocol
        .ensure_compatible(ProtocolVersion::CURRENT)
    {
        slot.compatibility_error = Some(ExtensionError::ProtocolMismatch {
            extension: manifest.id.clone(),
            extension_version: manifest.protocol,
            host_version: ProtocolVersion::CURRENT,
            reason: incompatibility.to_string(),
        });
    }

    let launch_path = directory.join("launch.json");
    let launch_result = if launch_path.is_file() {
        fs::read_to_string(&launch_path)
            .map_err(|error| ExtensionError::ExtensionFailure {
                message: format!("cannot read {}: {error}", launch_path.display()),
            })
            .and_then(|text| {
                serde_json::from_str::<LaunchSpec>(&text).map_err(|error| {
                    ExtensionError::ExtensionFailure {
                        message: format!(
                            "{} is not a valid launch configuration: {error}",
                            launch_path.display()
                        ),
                    }
                })
            })
            .map(Some)
    } else {
        launch_from_manifest_value(&raw)
    };
    match launch_result {
        Ok(Some(launch)) => {
            slot.launch = Some(launch.resolve(directory));
        }
        Ok(None) => match infer_launch(directory) {
            Some(launch) => slot.launch = Some(launch.resolve(directory)),
            None => {
                slot.launch_error = Some(ExtensionError::ExtensionFailure {
                    message: format!(
                        "extension `{}` has no launch.json and no extension.py/extension.sh/extension entry point",
                        manifest.id
                    ),
                });
            }
        },
        Err(error) => slot.launch_error = Some(error),
    }

    slot.enabled = host_config.is_enabled(&manifest.id);
    slot.manifest = Some(manifest);
    slot
}

fn launch_from_manifest_value(raw: &Value) -> Result<Option<LaunchSpec>, ExtensionError> {
    for key in ["launch", "entry"] {
        if let Some(value) = raw.get(key) {
            let launch = serde_json::from_value::<LaunchSpec>(value.clone()).map_err(|error| {
                ExtensionError::ExtensionFailure {
                    message: format!("invalid `{key}` launch configuration: {error}"),
                }
            })?;
            return Ok(Some(launch));
        }
    }
    Ok(None)
}

fn infer_launch(directory: &Path) -> Option<LaunchSpec> {
    if directory.join("extension.py").is_file() {
        return Some(LaunchSpec::new("python3").with_args(["-u", "extension.py"]));
    }
    if directory.join("extension.sh").is_file() {
        return Some(LaunchSpec::new("sh").with_args(["extension.sh"]));
    }
    let executable = directory.join("extension");
    if executable.is_file() {
        return Some(LaunchSpec::new(executable.to_string_lossy().into_owned()));
    }
    None
}

/// A thread-safe handle for calling extension work off the GTK thread.
#[derive(Clone)]
pub struct SharedPluginHost {
    inner: Arc<Mutex<PluginHost>>,
}

impl SharedPluginHost {
    pub fn new(host: PluginHost) -> Self {
        Self {
            inner: Arc::new(Mutex::new(host)),
        }
    }

    pub fn from_config(config: PluginHostConfig) -> Self {
        Self::new(PluginHost::new(config))
    }

    fn lock_host(&self) -> MutexGuard<'_, PluginHost> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn enable(&self, id: &str) -> Result<(), ExtensionError> {
        self.lock_host().enable(id)
    }

    /// Opt in with an explicit per-extension capability grant set.
    pub fn enable_with_capabilities(
        &self,
        id: &str,
        capabilities: CapabilitySet,
    ) -> Result<(), ExtensionError> {
        self.lock_host().enable_with_capabilities(id, capabilities)
    }

    pub fn disable(&self, id: &str) -> Result<(), ExtensionError> {
        self.lock_host().disable(id)
    }

    /// Stop every running extension process without discarding discovery.
    pub fn shutdown_all(&self) {
        self.lock_host().shutdown_all();
    }

    pub fn restart(&self, id: &str) -> Result<(), ExtensionError> {
        self.lock_host().restart(id)
    }

    pub fn list(&self) -> Vec<ExtensionStatus> {
        self.lock_host().list()
    }

    pub fn extension(&self, id: &str) -> Option<ExtensionStatus> {
        self.lock_host().extension(id)
    }

    pub fn commands(&self) -> Vec<HostCommand> {
        self.lock_host().commands()
    }

    pub fn running_commands(&self) -> Vec<HostCommand> {
        self.lock_host().running_commands()
    }

    pub fn invoke(
        &self,
        extension_id: &str,
        command: VersionedCommand,
        document: Option<&DocumentSnapshot>,
        arguments: Value,
        options: InvokeOptions,
    ) -> Result<InvokeOutcome, ExtensionError> {
        self.lock_host()
            .invoke(extension_id, command, document, arguments, options)
    }

    pub fn invoke_command(
        &self,
        extension_id: &str,
        command_name: &str,
        document: Option<&DocumentSnapshot>,
        arguments: Value,
        options: InvokeOptions,
    ) -> Result<InvokeOutcome, ExtensionError> {
        self.lock_host()
            .invoke_command(extension_id, command_name, document, arguments, options)
    }

    pub fn commit_edit(
        &self,
        extension_id: &str,
        command: &str,
        current: &DocumentSnapshot,
        proposal: &EditProposal,
    ) -> Result<DocumentSnapshot, ExtensionError> {
        self.lock_host()
            .commit_edit(extension_id, command, current, proposal)
    }

    /// Spawn an invocation on a worker thread. The caller can cancel it through
    /// the returned [`HostJob`] without blocking the GTK thread.
    pub fn spawn_invoke(
        &self,
        extension_id: impl Into<String>,
        command: VersionedCommand,
        document: Option<DocumentSnapshot>,
        arguments: Value,
        timeout: Option<Timeout>,
    ) -> HostJob {
        let host = self.clone();
        let extension_id = extension_id.into();
        let cancellation = CancelFlag::new();
        let worker_cancellation = cancellation.clone();
        let (sender, receiver) = mpsc::channel();
        let spawn_result = thread::Builder::new()
            .name("rustpad-extension-call".into())
            .spawn(move || {
                let mut options = InvokeOptions::new().with_cancellation(worker_cancellation);
                if let Some(timeout) = timeout {
                    options = options.with_timeout(timeout);
                }
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    host.invoke(
                        &extension_id,
                        command,
                        document.as_ref(),
                        arguments,
                        options,
                    )
                }))
                .unwrap_or_else(|payload| {
                    Err(ExtensionError::Panicked {
                        message: panic_message(payload),
                    })
                });
                let _ = sender.send(result);
            });
        match spawn_result {
            Ok(handle) => HostJob {
                receiver,
                cancellation,
                handle: Some(handle),
                spawn_error: None,
            },
            Err(error) => HostJob {
                receiver,
                cancellation,
                handle: None,
                spawn_error: Some(format!("cannot start extension call worker: {error}")),
            },
        }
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

/// A background extension invocation created by
/// [`SharedPluginHost::spawn_invoke`].
pub struct HostJob {
    receiver: Receiver<Result<InvokeOutcome, ExtensionError>>,
    cancellation: CancelFlag,
    handle: Option<thread::JoinHandle<()>>,
    spawn_error: Option<String>,
}

impl HostJob {
    /// Request cancellation. The process transport terminates a slow extension
    /// process so the worker returns promptly.
    pub fn cancel(&self) {
        self.cancellation.cancel();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancellation.is_cancelled()
    }

    /// Poll without blocking. `None` means the invocation is still running.
    pub fn try_recv(&self) -> Option<Result<InvokeOutcome, ExtensionError>> {
        match self.receiver.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err(ExtensionError::ExtensionFailure {
                message: self.spawn_error.clone().unwrap_or_else(|| {
                    "extension call worker stopped without sending a result".into()
                }),
            })),
        }
    }

    /// Wait for the bounded invocation to finish.
    pub fn wait(mut self) -> Result<InvokeOutcome, ExtensionError> {
        if let Some(handle) = self.handle.take() {
            if handle.join().is_err() {
                return Err(ExtensionError::Panicked {
                    message: "extension call worker panicked".into(),
                });
            }
        }
        if let Some(error) = self.spawn_error.take() {
            return Err(ExtensionError::ExtensionFailure { message: error });
        }
        match self.receiver.recv() {
            Ok(result) => result,
            Err(_) => Err(ExtensionError::ExtensionFailure {
                message: "extension call worker stopped without sending a result".into(),
            }),
        }
    }
}

/// Alias used by UI code and integration tests.
pub type ExtensionManager = PluginHost;
