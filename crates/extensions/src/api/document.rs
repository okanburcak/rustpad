//! Immutable document snapshots, UTF-8 byte edits and revision guards.

use serde::{Deserialize, Serialize};

use rustpad_contracts::{DocumentId, Revision, Version};

use crate::api::error::ExtensionError;

/// Serializable identity of one document state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct DocumentVersion {
    pub document: u64,
    pub revision: u64,
}

impl DocumentVersion {
    pub const fn new(document: DocumentId, revision: Revision) -> Self {
        Self {
            document: document.0,
            revision: revision.0,
        }
    }

    pub const fn from_parts(document: u64, revision: u64) -> Self {
        Self { document, revision }
    }

    pub const fn from_version(version: Version) -> Self {
        Self {
            document: version.document.0,
            revision: version.revision.0,
        }
    }

    pub const fn to_version(self) -> Version {
        Version {
            document: DocumentId(self.document),
            revision: Revision(self.revision),
        }
    }
}

/// Half-open, zero-based UTF-8 byte range into a document snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TextRange {
    pub start: usize,
    pub end: usize,
}

impl TextRange {
    pub fn new(start: usize, end: usize) -> Option<Self> {
        (start <= end).then_some(Self { start, end })
    }

    /// True when both offsets are UTF-8 scalar boundaries inside `text`.
    pub fn is_valid_for(self, text: &str) -> bool {
        self.start <= self.end
            && self.end <= text.len()
            && text.is_char_boundary(self.start)
            && text.is_char_boundary(self.end)
    }

    pub fn slice(self, text: &str) -> Option<&str> {
        if self.is_valid_for(text) {
            Some(&text[self.start..self.end])
        } else {
            None
        }
    }
}

/// One immutable view of a document handed to an extension.
///
/// Byte offsets are UTF-8 offsets into `text`, matching the editor contracts.
/// `selection` is only populated when the host granted `selection.read`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentSnapshot {
    pub document: u64,
    pub revision: u64,
    pub text: String,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub selection: Option<TextRange>,
    #[serde(default)]
    pub read_only: bool,
}

impl DocumentSnapshot {
    pub fn new(version: Version, text: impl Into<String>) -> Self {
        Self {
            document: version.document.0,
            revision: version.revision.0,
            text: text.into(),
            language: None,
            selection: None,
            read_only: false,
        }
    }

    pub fn with_language(mut self, language: impl Into<String>) -> Self {
        self.language = Some(language.into());
        self
    }

    pub fn with_selection(mut self, selection: TextRange) -> Self {
        self.selection = Some(selection);
        self
    }

    pub fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    pub fn version(&self) -> DocumentVersion {
        DocumentVersion {
            document: self.document,
            revision: self.revision,
        }
    }

    pub fn contract_version(&self) -> Version {
        self.version().to_version()
    }

    pub fn validate(&self) -> Result<(), ExtensionError> {
        if let Some(selection) = self.selection {
            if !selection.is_valid_for(&self.text) {
                return Err(ExtensionError::InvalidSnapshot {
                    reason: format!(
                        "selection {}..{} is not a valid UTF-8 byte range for a {}-byte document",
                        selection.start,
                        selection.end,
                        self.text.len()
                    ),
                });
            }
        }
        Ok(())
    }

    /// Apply a revision-checked edit and return the next snapshot revision.
    ///
    /// This is the in-memory reference used by tests and mock hosts. The GTK
    /// shell must perform the same checks and pass the expected `Version` to
    /// the real editor engine immediately before committing one undo unit.
    pub fn apply_proposal(&self, proposal: &EditProposal) -> Result<Self, ExtensionError> {
        proposal.check_base(self.version())?;
        if self.read_only {
            return Err(ExtensionError::ReadOnlyDocument {
                document: self.document,
            });
        }
        let text = proposal.edit.apply_to(&self.text)?;
        let revision = self
            .revision
            .checked_add(1)
            .ok_or_else(|| ExtensionError::InvalidEdit {
                reason: "document revision overflow".into(),
            })?;
        Ok(Self {
            document: self.document,
            revision,
            text,
            language: self.language.clone(),
            selection: None,
            read_only: self.read_only,
        })
    }
}

/// A text replacement expressed in UTF-8 byte offsets.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextEdit {
    pub range: TextRange,
    pub replacement: String,
}

impl TextEdit {
    pub fn new(range: TextRange, replacement: impl Into<String>) -> Self {
        Self {
            range,
            replacement: replacement.into(),
        }
    }

    pub fn validate_against(&self, text: &str) -> Result<(), ExtensionError> {
        if !self.range.is_valid_for(text) {
            return Err(ExtensionError::InvalidEdit {
                reason: format!(
                    "range {}..{} is not a valid UTF-8 byte range for a {}-byte snapshot",
                    self.range.start,
                    self.range.end,
                    text.len()
                ),
            });
        }
        Ok(())
    }

    pub fn apply_to(&self, text: &str) -> Result<String, ExtensionError> {
        self.validate_against(text)?;
        let mut output = String::with_capacity(
            text.len()
                .saturating_sub(self.range.end - self.range.start)
                .saturating_add(self.replacement.len()),
        );
        output.push_str(&text[..self.range.start]);
        output.push_str(&self.replacement);
        output.push_str(&text[self.range.end..]);
        Ok(output)
    }
}

/// An edit bound to the exact document revision the extension saw.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditProposal {
    pub base: DocumentVersion,
    pub edit: TextEdit,
}

impl EditProposal {
    pub fn new(snapshot: &DocumentSnapshot, edit: TextEdit) -> Self {
        Self {
            base: snapshot.version(),
            edit,
        }
    }

    pub fn base_version(&self) -> DocumentVersion {
        self.base
    }

    /// Reject edits based on a closed, replaced or subsequently edited document.
    pub fn check_base(&self, current: DocumentVersion) -> Result<(), ExtensionError> {
        if self.base.document != current.document {
            return Err(ExtensionError::WrongDocument {
                expected: self.base.document,
                current: current.document,
            });
        }
        if self.base.revision != current.revision {
            return Err(ExtensionError::StaleDocument {
                document: current.document,
                expected_revision: self.base.revision,
                current_revision: current.revision,
            });
        }
        Ok(())
    }
}
