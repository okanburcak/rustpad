//! Explicit capability declarations and grants for opt-in extensions.

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};

/// A permission an extension can declare and a host can explicitly grant.
///
/// Capabilities are checked by the host before dispatch and again before an
/// edit is committed. Extensions never receive ambient document access.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Capability {
    /// Receive document snapshots (text, language, revision).
    #[serde(rename = "document.read")]
    DocumentRead,
    /// Propose edits that the host may apply after a revision check.
    #[serde(rename = "document.edit")]
    DocumentEdit,
    /// Receive the active selection byte range in snapshots.
    #[serde(rename = "selection.read")]
    SelectionRead,
    /// Read bounded, explicitly exposed workspace metadata.
    #[serde(rename = "workspace.read")]
    WorkspaceRead,
}

impl Capability {
    pub const ALL: [Capability; 4] = [
        Capability::DocumentRead,
        Capability::DocumentEdit,
        Capability::SelectionRead,
        Capability::WorkspaceRead,
    ];

    /// Stable identifier used in manifests, messages and diagnostics.
    pub const fn id(self) -> &'static str {
        match self {
            Capability::DocumentRead => "document.read",
            Capability::DocumentEdit => "document.edit",
            Capability::SelectionRead => "selection.read",
            Capability::WorkspaceRead => "workspace.read",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Capability::DocumentRead => "read a snapshot of the active document",
            Capability::DocumentEdit => "propose edits to the active document",
            Capability::SelectionRead => "read the active selection range",
            Capability::WorkspaceRead => "read explicitly exposed workspace metadata",
        }
    }
}

impl fmt::Display for Capability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

/// A deterministic set of capabilities.
///
/// Serialized as a JSON array of stable capability identifiers. Unknown
/// capability identifiers fail deserialization so a host never silently
/// ignores a declaration it does not understand.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CapabilitySet(BTreeSet<Capability>);

impl CapabilitySet {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, capability: Capability) -> bool {
        self.0.insert(capability)
    }

    pub fn contains(&self, capability: Capability) -> bool {
        self.0.contains(&capability)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn iter(&self) -> impl Iterator<Item = Capability> + '_ {
        self.0.iter().copied()
    }

    pub fn contains_all(&self, required: &CapabilitySet) -> bool {
        required
            .0
            .iter()
            .all(|capability| self.0.contains(capability))
    }

    /// Capabilities in `required` that are missing from this set, sorted.
    pub fn missing(&self, required: &CapabilitySet) -> Vec<Capability> {
        required
            .0
            .iter()
            .copied()
            .filter(|capability| !self.0.contains(capability))
            .collect()
    }

    pub fn intersection(&self, other: &CapabilitySet) -> CapabilitySet {
        CapabilitySet(self.0.intersection(&other.0).copied().collect())
    }

    pub fn is_subset_of(&self, other: &CapabilitySet) -> bool {
        self.0.is_subset(&other.0)
    }
}

impl FromIterator<Capability> for CapabilitySet {
    fn from_iter<T: IntoIterator<Item = Capability>>(iter: T) -> Self {
        Self(iter.into_iter().collect())
    }
}

impl Extend<Capability> for CapabilitySet {
    fn extend<T: IntoIterator<Item = Capability>>(&mut self, iter: T) {
        self.0.extend(iter);
    }
}
