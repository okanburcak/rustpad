//! Central edit-permission policy for read-only documents (T063).
//!
//! One [`EditPermissions`] value per document combines the three independent
//! reasons a buffer may not be edited:
//!
//! * explicit read-only mode chosen by the user,
//! * application-wide viewer mode, and
//! * filesystem restrictions detected from the source file's metadata.
//!
//! The policy is pure data and has no GTK, storage or search dependencies, so
//! every mutating path can query the same decision before touching a buffer or
//! a file. Typing, paste, cut, undo/redo, formatting, Replace One and Replace
//! All require an editable buffer. Search, copy, select-all, validation and
//! view actions remain available. Save As and Save a Copy remain available for
//! read-only documents, but [`EditPermissions::check_save`] refuses to
//! overwrite the protected source (including through a symlink or hard link).
//!
//! User mode changes never clear a filesystem restriction: a writable mode
//! cannot make a read-only file editable. Call
//! [`EditPermissions::refresh_filesystem_read_only`] after the file changes.

use std::fmt;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

/// The user-selected access mode of one document.
///
/// Filesystem restrictions are tracked separately and remain in force in every
/// mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum AccessMode {
    #[default]
    Editable,
    ExplicitReadOnly,
    Viewer,
}

/// Why a document or save target is protected.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ReadOnlyReason {
    ViewerMode,
    ExplicitReadOnly,
    Filesystem,
}

impl ReadOnlyReason {
    /// Short label suitable for a status bar or tooltip.
    pub fn message(self) -> &'static str {
        match self {
            Self::ViewerMode => "viewer mode is active; editing is disabled",
            Self::ExplicitReadOnly => "this document is marked read-only",
            Self::Filesystem => "the source file is read-only on disk",
        }
    }
}

impl fmt::Display for ReadOnlyReason {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(self.message())
    }
}

/// A refused edit or save.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermissionError {
    /// The buffer is read-only for this reason.
    ReadOnly(ReadOnlyReason),
    /// Save As / Save a Copy would overwrite the protected source.
    ProtectedSource,
    /// The existing destination file is itself read-only.
    TargetReadOnly,
}

impl PermissionError {
    /// The read-only reason, when this error is caused by a protected buffer.
    pub fn reason(self) -> Option<ReadOnlyReason> {
        match self {
            Self::ReadOnly(reason) => Some(reason),
            Self::ProtectedSource | Self::TargetReadOnly => None,
        }
    }
}

impl fmt::Display for PermissionError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReadOnly(reason) => out.write_str(reason.message()),
            Self::ProtectedSource => out.write_str(
                "cannot overwrite the protected source; choose a new file name for the copy",
            ),
            Self::TargetReadOnly => out.write_str("the destination file is read-only"),
        }
    }
}

impl std::error::Error for PermissionError {}

/// Per-document edit permissions.
///
/// The three restrictions are orthogonal. [`Self::primary_reason`] reports the
/// first active one in viewer, explicit, filesystem order; all of them stay
/// active until their own flag is cleared or refreshed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct EditPermissions {
    explicit_read_only: bool,
    viewer_mode: bool,
    filesystem_read_only: bool,
}

impl EditPermissions {
    /// An editable document with no restrictions (the default).
    pub fn new() -> Self {
        Self::default()
    }

    /// An editable document with no restrictions.
    pub fn editable() -> Self {
        Self::default()
    }

    /// A document explicitly marked read-only by the user.
    pub fn read_only() -> Self {
        Self {
            explicit_read_only: true,
            ..Self::default()
        }
    }

    /// A document opened in viewer mode.
    pub fn viewer() -> Self {
        Self {
            viewer_mode: true,
            ..Self::default()
        }
    }

    /// Derive filesystem restrictions from existing file metadata.
    pub fn from_metadata(metadata: &fs::Metadata) -> Self {
        Self {
            filesystem_read_only: metadata.permissions().readonly(),
            ..Self::default()
        }
    }

    /// Read a file's metadata and derive filesystem restrictions.
    pub fn from_path(path: &Path) -> io::Result<Self> {
        let metadata = fs::metadata(path)?;
        Ok(Self::from_metadata(&metadata))
    }

    pub fn with_explicit_read_only(mut self, read_only: bool) -> Self {
        self.explicit_read_only = read_only;
        self
    }

    pub fn with_viewer_mode(mut self, viewer_mode: bool) -> Self {
        self.viewer_mode = viewer_mode;
        self
    }

    pub fn with_filesystem_read_only(mut self, read_only: bool) -> Self {
        self.filesystem_read_only = read_only;
        self
    }

    /// The user-selected mode. The filesystem flag is independent of it.
    pub fn mode(&self) -> AccessMode {
        if self.viewer_mode {
            AccessMode::Viewer
        } else if self.explicit_read_only {
            AccessMode::ExplicitReadOnly
        } else {
            AccessMode::Editable
        }
    }

    /// Change the user-selected mode without clearing filesystem restrictions.
    pub fn set_mode(&mut self, mode: AccessMode) {
        match mode {
            AccessMode::Editable => {
                self.explicit_read_only = false;
                self.viewer_mode = false;
            }
            AccessMode::ExplicitReadOnly => {
                self.explicit_read_only = true;
                self.viewer_mode = false;
            }
            AccessMode::Viewer => {
                self.explicit_read_only = false;
                self.viewer_mode = true;
            }
        }
    }

    /// Clear the user-selected read-only/viewer mode. A filesystem restriction
    /// still keeps the document read-only.
    pub fn set_editable(&mut self) {
        self.set_mode(AccessMode::Editable);
    }

    pub fn set_explicit_read_only(&mut self, read_only: bool) {
        self.explicit_read_only = read_only;
    }

    pub fn set_viewer_mode(&mut self, viewer_mode: bool) {
        self.viewer_mode = viewer_mode;
    }

    pub fn set_filesystem_read_only(&mut self, read_only: bool) {
        self.filesystem_read_only = read_only;
    }

    /// Clear every restriction, including the filesystem flag.
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// Re-read `path` and update the filesystem restriction. A missing file is
    /// treated as not restricted.
    pub fn refresh_filesystem_read_only(&mut self, path: &Path) -> io::Result<bool> {
        match fs::metadata(path) {
            Ok(metadata) => {
                self.filesystem_read_only = metadata.permissions().readonly();
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.filesystem_read_only = false;
            }
            Err(error) => return Err(error),
        }
        Ok(self.filesystem_read_only)
    }

    pub fn is_explicit_read_only(&self) -> bool {
        self.explicit_read_only
    }

    pub fn is_viewer_mode(&self) -> bool {
        self.viewer_mode
    }

    pub fn is_filesystem_read_only(&self) -> bool {
        self.filesystem_read_only
    }

    /// True when any restriction prevents editing this buffer.
    pub fn is_read_only(&self) -> bool {
        self.viewer_mode || self.explicit_read_only || self.filesystem_read_only
    }

    /// True only when every restriction is clear.
    pub fn is_editable(&self) -> bool {
        !self.is_read_only()
    }

    /// The highest-priority active reason (viewer, explicit, filesystem).
    pub fn primary_reason(&self) -> Option<ReadOnlyReason> {
        if self.viewer_mode {
            Some(ReadOnlyReason::ViewerMode)
        } else if self.explicit_read_only {
            Some(ReadOnlyReason::ExplicitReadOnly)
        } else if self.filesystem_read_only {
            Some(ReadOnlyReason::Filesystem)
        } else {
            None
        }
    }

    /// Every active reason, in priority order.
    pub fn reasons(&self) -> Vec<ReadOnlyReason> {
        let mut reasons = Vec::new();
        if self.viewer_mode {
            reasons.push(ReadOnlyReason::ViewerMode);
        }
        if self.explicit_read_only {
            reasons.push(ReadOnlyReason::ExplicitReadOnly);
        }
        if self.filesystem_read_only {
            reasons.push(ReadOnlyReason::Filesystem);
        }
        reasons
    }

    /// Human-readable status message for a read-only document.
    pub fn read_only_message(&self) -> Option<&'static str> {
        self.primary_reason().map(ReadOnlyReason::message)
    }

    fn denial(&self) -> PermissionError {
        PermissionError::ReadOnly(
            self.primary_reason()
                .unwrap_or(ReadOnlyReason::ExplicitReadOnly),
        )
    }

    /// Whether a coarse capability is allowed. Buffers that require an
    /// editable document are denied for every read-only reason.
    pub fn allows(&self, capability: Capability) -> bool {
        !capability.requires_editable() || self.is_editable()
    }

    pub fn check_capability(&self, capability: Capability) -> Result<(), PermissionError> {
        if self.allows(capability) {
            Ok(())
        } else {
            Err(self.denial())
        }
    }

    /// Guard for any text mutation, including typing and deletion.
    pub fn check_edit(&self) -> Result<(), PermissionError> {
        self.check_capability(Capability::EditText)
    }

    pub fn check_typing(&self) -> Result<(), PermissionError> {
        self.check_capability(Capability::EditText)
    }

    pub fn check_delete(&self) -> Result<(), PermissionError> {
        self.check_capability(Capability::EditText)
    }

    pub fn check_paste(&self) -> Result<(), PermissionError> {
        self.check_capability(Capability::Paste)
    }

    pub fn check_cut(&self) -> Result<(), PermissionError> {
        self.check_capability(Capability::Cut)
    }

    pub fn check_undo(&self) -> Result<(), PermissionError> {
        self.check_capability(Capability::Undo)
    }

    pub fn check_redo(&self) -> Result<(), PermissionError> {
        self.check_capability(Capability::Redo)
    }

    pub fn check_replace_one(&self) -> Result<(), PermissionError> {
        self.check_capability(Capability::ReplaceOne)
    }

    pub fn check_replace_all(&self) -> Result<(), PermissionError> {
        self.check_capability(Capability::ReplaceAll)
    }

    pub fn check_mutation(&self, mutation: Mutation) -> Result<(), PermissionError> {
        self.check_capability(mutation.capability())
    }

    pub fn check_format(&self, format: FormatKind) -> Result<(), PermissionError> {
        self.check_capability(format.capability())
    }

    /// Validation never edits text, so it always succeeds.
    pub fn check_validate(&self) -> Result<(), PermissionError> {
        self.check_capability(Capability::Validate)
    }

    /// Find, Find Next and Find in Files always work on a read-only buffer.
    pub fn check_search(&self) -> Result<(), PermissionError> {
        self.check_capability(Capability::Search)
    }

    /// Copying selected text always works.
    pub fn check_copy(&self) -> Result<(), PermissionError> {
        self.check_capability(Capability::Copy)
    }

    pub fn allows_text_edit(&self) -> bool {
        self.allows(Capability::EditText)
    }

    pub fn allows_typing(&self) -> bool {
        self.allows(Capability::EditText)
    }

    pub fn allows_paste(&self) -> bool {
        self.allows(Capability::Paste)
    }

    pub fn allows_cut(&self) -> bool {
        self.allows(Capability::Cut)
    }

    pub fn allows_undo(&self) -> bool {
        self.allows(Capability::Undo)
    }

    pub fn allows_redo(&self) -> bool {
        self.allows(Capability::Redo)
    }

    pub fn allows_replace_one(&self) -> bool {
        self.allows(Capability::ReplaceOne)
    }

    pub fn allows_replace_all(&self) -> bool {
        self.allows(Capability::ReplaceAll)
    }

    pub fn allows_format(&self, format: FormatKind) -> bool {
        self.allows(format.capability())
    }

    pub fn allows_validate(&self) -> bool {
        self.allows(Capability::Validate)
    }

    pub fn allows_search(&self) -> bool {
        self.allows(Capability::Search)
    }

    pub fn allows_copy(&self) -> bool {
        self.allows(Capability::Copy)
    }

    pub fn allows_in_place_save(&self) -> bool {
        self.allows(Capability::Save)
    }

    /// Save As is always available as a command; the chosen destination must
    /// also pass [`Self::check_save_as`] so a protected source is never
    /// overwritten.
    pub fn allows_save_as(&self) -> bool {
        self.allows(Capability::SaveAs)
    }

    /// Save a Copy is always available as a command; the chosen destination
    /// must also pass [`Self::check_save_copy`].
    pub fn allows_save_copy(&self) -> bool {
        self.allows(Capability::SaveCopy)
    }

    /// Whether an action name from the command registry may run for this
    /// document. Mutating actions (including in-place Save) are disabled for
    /// read-only buffers; search, copy, validation, view, Save As and Save a
    /// Copy remain enabled. Unknown future non-mutating actions stay enabled;
    /// mutating handlers must still call the specific `check_*` guard above.
    pub fn allows_action(&self, action: &str) -> bool {
        match action_capability(action) {
            Some(capability) => self.allows(capability),
            None => true,
        }
    }

    pub fn check_action(&self, action: &str) -> Result<(), PermissionError> {
        match action_capability(action) {
            Some(capability) => self.check_capability(capability),
            None => Ok(()),
        }
    }

    pub fn action_permission(&self, action: &str) -> ActionPermission {
        match self.check_action(action) {
            Ok(()) => ActionPermission::Allow,
            Err(PermissionError::ReadOnly(reason)) => ActionPermission::Deny(reason),
            Err(_) => ActionPermission::Deny(
                self.primary_reason()
                    .unwrap_or(ReadOnlyReason::ExplicitReadOnly),
            ),
        }
    }

    /// Mutating registry actions to disable for a read-only document.
    pub fn disabled_actions(&self) -> Vec<&'static str> {
        if self.is_editable() {
            Vec::new()
        } else {
            MUTATING_ACTIONS.to_vec()
        }
    }

    /// Validate a save operation and its destination.
    ///
    /// * `Save` requires an editable document and refuses a read-only target.
    /// * `SaveAs` allows a read-only document to write a new copy, but refuses
    ///   to overwrite the protected source or a read-only destination.
    /// * `SaveCopy` always refuses to overwrite the source, even for an
    ///   editable document, and refuses a read-only destination.
    ///
    /// Source equality follows symlinks and hard links as well as lexical path
    /// normalization.
    pub fn check_save(
        &self,
        kind: SaveKind,
        source: Option<&Path>,
        destination: &Path,
    ) -> Result<(), PermissionError> {
        let same_source = source.is_some_and(|source| same_path_or_file(source, destination));
        match kind {
            SaveKind::Save => {
                if !self.is_editable() {
                    return Err(self.denial());
                }
                if existing_target_read_only(destination) {
                    return Err(PermissionError::TargetReadOnly);
                }
            }
            SaveKind::SaveAs => {
                if same_source && !self.is_editable() {
                    return Err(PermissionError::ProtectedSource);
                }
                if existing_target_read_only(destination) {
                    return Err(PermissionError::TargetReadOnly);
                }
            }
            SaveKind::SaveCopy => {
                if same_source {
                    return Err(PermissionError::ProtectedSource);
                }
                if existing_target_read_only(destination) {
                    return Err(PermissionError::TargetReadOnly);
                }
            }
        }
        Ok(())
    }

    pub fn check_save_as(
        &self,
        source: Option<&Path>,
        destination: &Path,
    ) -> Result<(), PermissionError> {
        self.check_save(SaveKind::SaveAs, source, destination)
    }

    pub fn check_save_copy(
        &self,
        source: Option<&Path>,
        destination: &Path,
    ) -> Result<(), PermissionError> {
        self.check_save(SaveKind::SaveCopy, source, destination)
    }

    pub fn check_in_place_save(
        &self,
        source: Option<&Path>,
        destination: &Path,
    ) -> Result<(), PermissionError> {
        self.check_save(SaveKind::Save, source, destination)
    }

    pub fn allows_save_destination(
        &self,
        kind: SaveKind,
        source: Option<&Path>,
        destination: &Path,
    ) -> bool {
        self.check_save(kind, source, destination).is_ok()
    }
}

/// A coarse operation class understood by the permission policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Capability {
    EditText,
    Paste,
    Cut,
    Undo,
    Redo,
    Format,
    Minify,
    ReplaceOne,
    ReplaceAll,
    Validate,
    Search,
    Copy,
    SelectAll,
    Save,
    SaveAs,
    SaveCopy,
    View,
}

impl Capability {
    pub const ALL: [Capability; 17] = [
        Capability::EditText,
        Capability::Paste,
        Capability::Cut,
        Capability::Undo,
        Capability::Redo,
        Capability::Format,
        Capability::Minify,
        Capability::ReplaceOne,
        Capability::ReplaceAll,
        Capability::Validate,
        Capability::Search,
        Capability::Copy,
        Capability::SelectAll,
        Capability::Save,
        Capability::SaveAs,
        Capability::SaveCopy,
        Capability::View,
    ];

    /// True for operations that need a writable buffer or protected source.
    pub fn requires_editable(self) -> bool {
        matches!(
            self,
            Self::EditText
                | Self::Paste
                | Self::Cut
                | Self::Undo
                | Self::Redo
                | Self::Format
                | Self::Minify
                | Self::ReplaceOne
                | Self::ReplaceAll
                | Self::Save
        )
    }
}

/// Format commands. Validate is a read-only command.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FormatKind {
    PrettyPrint,
    Minify,
    Validate,
}

impl FormatKind {
    pub fn may_edit(self) -> bool {
        !matches!(self, Self::Validate)
    }

    pub fn capability(self) -> Capability {
        match self {
            Self::PrettyPrint => Capability::Format,
            Self::Minify => Capability::Minify,
            Self::Validate => Capability::Validate,
        }
    }

    pub fn action_name(self) -> &'static str {
        match self {
            Self::PrettyPrint => "pretty-print",
            Self::Minify => "minify",
            Self::Validate => "validate",
        }
    }
}

/// Every text-mutating operation that must check the policy before editing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Mutation {
    Typing,
    Paste,
    Cut,
    Delete,
    Undo,
    Redo,
    Indent,
    Outdent,
    ToggleComment,
    DuplicateLine,
    MoveLine,
    SmartNewline,
    Format,
    Minify,
    ReplaceOne,
    ReplaceAll,
    EncodingConversion,
}

impl Mutation {
    pub const ALL: [Mutation; 17] = [
        Mutation::Typing,
        Mutation::Paste,
        Mutation::Cut,
        Mutation::Delete,
        Mutation::Undo,
        Mutation::Redo,
        Mutation::Indent,
        Mutation::Outdent,
        Mutation::ToggleComment,
        Mutation::DuplicateLine,
        Mutation::MoveLine,
        Mutation::SmartNewline,
        Mutation::Format,
        Mutation::Minify,
        Mutation::ReplaceOne,
        Mutation::ReplaceAll,
        Mutation::EncodingConversion,
    ];

    pub fn capability(self) -> Capability {
        match self {
            Self::Typing
            | Self::Delete
            | Self::Indent
            | Self::Outdent
            | Self::ToggleComment
            | Self::DuplicateLine
            | Self::MoveLine
            | Self::SmartNewline
            | Self::EncodingConversion => Capability::EditText,
            Self::Paste => Capability::Paste,
            Self::Cut => Capability::Cut,
            Self::Undo => Capability::Undo,
            Self::Redo => Capability::Redo,
            Self::Format => Capability::Format,
            Self::Minify => Capability::Minify,
            Self::ReplaceOne => Capability::ReplaceOne,
            Self::ReplaceAll => Capability::ReplaceAll,
        }
    }
}

/// Policy for one command-registry action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionPermission {
    Allow,
    Deny(ReadOnlyReason),
}

/// Registry actions that mutate the current buffer or write its protected
/// source. They are disabled for read-only documents.
pub const MUTATING_ACTIONS: &[&str] = &[
    "undo",
    "redo",
    "cut",
    "paste",
    "delete",
    "insert",
    "drop",
    "indent",
    "outdent",
    "toggle-comment",
    "duplicate-line",
    "move-line-up",
    "move-line-down",
    "smart-newline",
    "pretty-print",
    "format",
    "minify",
    "replace-one",
    "replace-all",
    "convert-encoding",
    "decode",
    "save",
];

/// Map an action name to its coarse permission capability. `None` means an
/// unknown non-mutating action that remains enabled.
pub fn action_capability(action: &str) -> Option<Capability> {
    let capability = match action {
        "copy" => Capability::Copy,
        "select-all" => Capability::SelectAll,
        "find"
        | "find-next"
        | "find-previous"
        | "find-in-files"
        | "replace"
        | "search-mark-all"
        | "search-bookmark-lines"
        | "search-clear-marks" => Capability::Search,
        "validate" => Capability::Validate,
        "save" => Capability::Save,
        "save-as" => Capability::SaveAs,
        "save-copy" => Capability::SaveCopy,
        "undo" => Capability::Undo,
        "redo" => Capability::Redo,
        "cut" => Capability::Cut,
        "paste" => Capability::Paste,
        "delete" | "insert" | "drop" | "indent" | "outdent" | "toggle-comment"
        | "duplicate-line" | "move-line-up" | "move-line-down" | "smart-newline"
        | "convert-encoding" | "decode" => Capability::EditText,
        "replace-one" => Capability::ReplaceOne,
        "replace-all" => Capability::ReplaceAll,
        "pretty-print" | "format" => Capability::Format,
        "minify" => Capability::Minify,
        "set-language" | "syntax-highlighting" | "theme-preview" => Capability::View,
        name if name.starts_with("language-")
            || name.starts_with("theme-")
            || name.starts_with("panel-")
            || name.starts_with("recent-")
            || name.starts_with("zoom-") =>
        {
            Capability::View
        }
        "fold-toggle"
        | "fold-all"
        | "unfold-all"
        | "toggle-bracket-matching"
        | "toggle-whitespace"
        | "toggle-bookmark"
        | "next-bookmark"
        | "previous-bookmark"
        | "clear-bookmarks"
        | "wrap"
        | "zoom-in"
        | "zoom-out"
        | "zoom-reset"
        | "new-tab"
        | "open"
        | "close-tab"
        | "quit"
        | "about"
        | "save-all" => Capability::View,
        _ => return None,
    };
    Some(capability)
}

/// True for actions that must be disabled on a read-only document.
pub fn is_mutating_action(action: &str) -> bool {
    action_capability(action).is_some_and(|capability| capability.requires_editable())
}

/// Save operation kind. Save writes the current source; Save As and Save a
/// Copy may target a new path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SaveKind {
    Save,
    SaveAs,
    SaveCopy,
}

/// True when both paths name the same file after following symlinks, comparing
/// existing file identities, or normalizing non-existent paths.
pub fn same_path_or_file(left: &Path, right: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(left_meta), Ok(right_meta)) = (fs::metadata(left), fs::metadata(right)) {
            if left_meta.dev() == right_meta.dev() && left_meta.ino() == right_meta.ino() {
                return true;
            }
        }
    }
    if let (Ok(left_canonical), Ok(right_canonical)) =
        (fs::canonicalize(left), fs::canonicalize(right))
    {
        if left_canonical == right_canonical {
            return true;
        }
    }
    normalized_path(left) == normalized_path(right)
}

fn normalized_path(path: &Path) -> PathBuf {
    if let Ok(canonical) = fs::canonicalize(path) {
        return canonical;
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|directory| directory.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if normalized.file_name().is_some() {
                    normalized.pop();
                }
            }
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                normalized.push(component.as_os_str());
            }
        }
    }
    normalized
}

fn existing_target_read_only(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|metadata| metadata.permissions().readonly())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let directory = std::env::temp_dir().join(format!(
                "rustpad-t063-{tag}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&directory);
            fs::create_dir_all(&directory).unwrap();
            Self(directory)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn t063_explicit_read_only_and_viewer_block_mutating_capabilities() {
        let mut permissions = EditPermissions::read_only();
        assert_eq!(permissions.mode(), AccessMode::ExplicitReadOnly);
        assert!(permissions.is_read_only());
        assert!(!permissions.is_editable());
        assert_eq!(
            permissions.primary_reason(),
            Some(ReadOnlyReason::ExplicitReadOnly)
        );
        assert_eq!(
            permissions.check_typing(),
            Err(PermissionError::ReadOnly(ReadOnlyReason::ExplicitReadOnly))
        );
        assert_eq!(
            permissions.check_paste(),
            Err(PermissionError::ReadOnly(ReadOnlyReason::ExplicitReadOnly))
        );
        assert_eq!(
            permissions.check_cut(),
            Err(PermissionError::ReadOnly(ReadOnlyReason::ExplicitReadOnly))
        );
        assert_eq!(
            permissions.check_undo(),
            Err(PermissionError::ReadOnly(ReadOnlyReason::ExplicitReadOnly))
        );
        assert_eq!(
            permissions.check_redo(),
            Err(PermissionError::ReadOnly(ReadOnlyReason::ExplicitReadOnly))
        );
        assert_eq!(
            permissions.check_format(FormatKind::PrettyPrint),
            Err(PermissionError::ReadOnly(ReadOnlyReason::ExplicitReadOnly))
        );
        assert_eq!(
            permissions.check_format(FormatKind::Minify),
            Err(PermissionError::ReadOnly(ReadOnlyReason::ExplicitReadOnly))
        );
        assert_eq!(
            permissions.check_replace_one(),
            Err(PermissionError::ReadOnly(ReadOnlyReason::ExplicitReadOnly))
        );
        assert_eq!(
            permissions.check_replace_all(),
            Err(PermissionError::ReadOnly(ReadOnlyReason::ExplicitReadOnly))
        );
        assert_eq!(
            permissions.check_mutation(Mutation::ReplaceAll),
            Err(PermissionError::ReadOnly(ReadOnlyReason::ExplicitReadOnly))
        );
        assert_eq!(permissions.check_format(FormatKind::Validate), Ok(()));
        assert_eq!(permissions.check_validate(), Ok(()));
        assert_eq!(permissions.check_search(), Ok(()));
        assert_eq!(permissions.check_copy(), Ok(()));
        assert!(permissions.allows_copy());
        assert!(permissions.allows_search());
        assert!(permissions.allows_validate());
        assert!(!permissions.allows_paste());
        assert!(!permissions.allows_replace_all());
        assert!(!permissions.allows_in_place_save());
        assert!(permissions.allows_save_as());
        assert!(permissions.allows_save_copy());

        permissions.set_explicit_read_only(false);
        assert!(permissions.is_editable());
        permissions.set_viewer_mode(true);
        assert_eq!(permissions.mode(), AccessMode::Viewer);
        assert_eq!(
            permissions.primary_reason(),
            Some(ReadOnlyReason::ViewerMode)
        );
        assert_eq!(
            permissions.check_typing(),
            Err(PermissionError::ReadOnly(ReadOnlyReason::ViewerMode))
        );
        assert!(permissions.allows_action("copy"));
        assert!(!permissions.allows_action("paste"));
        assert!(!permissions.allows_action("save"));
        assert!(permissions.allows_action("save-as"));

        permissions.set_explicit_read_only(true);
        permissions.set_filesystem_read_only(true);
        assert_eq!(
            permissions.primary_reason(),
            Some(ReadOnlyReason::ViewerMode)
        );
        assert_eq!(
            permissions.reasons(),
            vec![
                ReadOnlyReason::ViewerMode,
                ReadOnlyReason::ExplicitReadOnly,
                ReadOnlyReason::Filesystem,
            ]
        );

        // Switching to an editable user mode never clears filesystem
        // restrictions; only refreshing or clearing the filesystem flag does.
        permissions.set_mode(AccessMode::Editable);
        assert!(permissions.is_read_only());
        assert_eq!(
            permissions.primary_reason(),
            Some(ReadOnlyReason::Filesystem)
        );
        assert_eq!(
            permissions.check_edit(),
            Err(PermissionError::ReadOnly(ReadOnlyReason::Filesystem))
        );
        permissions.set_filesystem_read_only(false);
        assert!(permissions.is_editable());
        permissions.set_viewer_mode(true);
        permissions.set_explicit_read_only(true);
        permissions.clear();
        assert!(permissions.is_editable());
        assert_eq!(permissions.mode(), AccessMode::Editable);
        assert!(permissions.reasons().is_empty());
    }

    #[test]
    fn t063_typing_paste_format_and_replace_all_cannot_mutate_read_only_buffer() {
        struct Buffer {
            text: String,
            revision: u64,
        }

        impl Buffer {
            fn with_text(text: &str) -> Self {
                Self {
                    text: text.to_owned(),
                    revision: 1,
                }
            }

            fn try_type(
                &mut self,
                permissions: &EditPermissions,
                input: &str,
            ) -> Result<(), PermissionError> {
                permissions.check_typing()?;
                self.text.push_str(input);
                self.revision += 1;
                Ok(())
            }

            fn try_paste(
                &mut self,
                permissions: &EditPermissions,
                input: &str,
            ) -> Result<(), PermissionError> {
                permissions.check_paste()?;
                self.text.insert_str(0, input);
                self.revision += 1;
                Ok(())
            }

            fn try_format(
                &mut self,
                permissions: &EditPermissions,
                kind: FormatKind,
            ) -> Result<(), PermissionError> {
                permissions.check_format(kind)?;
                match kind {
                    FormatKind::PrettyPrint => {
                        self.text = self.text.replace("{\"old\":1}", "{\n  \"old\": 1\n}");
                        self.revision += 1;
                    }
                    FormatKind::Minify => {
                        self.text = self.text.replace("{\n  \"old\": 1\n}", "{\"old\":1}");
                        self.revision += 1;
                    }
                    FormatKind::Validate => {}
                }
                Ok(())
            }

            fn try_replace_all(
                &mut self,
                permissions: &EditPermissions,
                from: &str,
                to: &str,
            ) -> Result<usize, PermissionError> {
                permissions.check_replace_all()?;
                let count = self.text.matches(from).count();
                if count > 0 {
                    self.text = self.text.replace(from, to);
                    self.revision += 1;
                }
                Ok(count)
            }

            fn search(&self, needle: &str) -> usize {
                self.text.matches(needle).count()
            }

            fn copy(&self, start: usize, end: usize) -> String {
                self.text[start..end].to_owned()
            }
        }

        let original = "{\"old\":1} old and old";
        let read_only_modes = [
            EditPermissions::read_only(),
            EditPermissions::viewer(),
            EditPermissions::editable().with_filesystem_read_only(true),
        ];

        for permissions in read_only_modes {
            let mut buffer = Buffer::with_text(original);
            let revision = buffer.revision;

            assert!(buffer.try_type(&permissions, "x").is_err());
            assert!(buffer.try_paste(&permissions, "pasted").is_err());
            assert!(buffer
                .try_format(&permissions, FormatKind::PrettyPrint)
                .is_err());
            assert!(buffer.try_format(&permissions, FormatKind::Minify).is_err());
            assert!(buffer.try_replace_all(&permissions, "old", "new").is_err());

            assert_eq!(buffer.text, original, "buffer mutated while read-only");
            assert_eq!(buffer.revision, revision);
            assert_eq!(buffer.search("old"), 3);
            assert_eq!(buffer.copy(0, 11), "{\"old\":1} o");
            assert_eq!(
                buffer.try_format(&permissions, FormatKind::Validate),
                Ok(())
            );
            assert_eq!(buffer.text, original);
            assert_eq!(buffer.revision, revision);
        }

        // The same operations work once no restriction is active.
        let editable = EditPermissions::editable();
        let mut buffer = Buffer::with_text(original);
        buffer.try_type(&editable, "!").unwrap();
        buffer.try_paste(&editable, ">").unwrap();
        buffer
            .try_format(&editable, FormatKind::PrettyPrint)
            .unwrap();
        assert_eq!(buffer.try_replace_all(&editable, "old", "new"), Ok(3));
        assert!(buffer.text.contains("new"));
        assert!(buffer.revision > 1);
    }

    #[test]
    fn t063_mutating_actions_are_disabled_and_safe_actions_remain_enabled() {
        let read_only = EditPermissions::read_only();
        for action in MUTATING_ACTIONS {
            assert!(
                action_capability(action).is_some(),
                "{action} needs a capability"
            );
            assert!(is_mutating_action(action), "{action} must be mutating");
            assert!(
                !read_only.allows_action(action),
                "{action} must be disabled read-only"
            );
            assert_eq!(
                read_only.action_permission(action),
                ActionPermission::Deny(ReadOnlyReason::ExplicitReadOnly)
            );
        }
        assert_eq!(read_only.disabled_actions(), MUTATING_ACTIONS.to_vec());

        let editable = EditPermissions::editable();
        for action in MUTATING_ACTIONS {
            assert!(editable.allows_action(action), "{action}");
        }
        assert!(editable.disabled_actions().is_empty());

        for action in [
            "copy",
            "select-all",
            "find",
            "find-next",
            "find-previous",
            "find-in-files",
            "replace",
            "search-mark-all",
            "search-bookmark-lines",
            "search-clear-marks",
            "validate",
            "save-as",
            "save-copy",
            "set-language",
            "language-json",
            "syntax-highlighting",
            "theme-preview",
            "panel-toggle",
            "fold-toggle",
            "wrap",
            "zoom-in",
            "new-tab",
            "open",
            "close-tab",
            "quit",
            "future-view-action",
        ] {
            assert!(
                read_only.allows_action(action),
                "{action} must stay available read-only"
            );
            assert!(!is_mutating_action(action), "{action}");
            assert_eq!(read_only.action_permission(action), ActionPermission::Allow);
        }

        assert_eq!(action_capability("validate"), Some(Capability::Validate));
        assert_eq!(action_capability("copy"), Some(Capability::Copy));
        assert_eq!(action_capability("replace"), Some(Capability::Search));
        assert_eq!(
            action_capability("replace-all"),
            Some(Capability::ReplaceAll)
        );
        assert_eq!(action_capability("pretty-print"), Some(Capability::Format));
        assert_eq!(action_capability("minify"), Some(Capability::Minify));
        assert_eq!(action_capability("save"), Some(Capability::Save));
        assert_eq!(action_capability("save-as"), Some(Capability::SaveAs));
        assert!(!read_only.allows_action("save"));
        assert!(read_only.allows_action("save-as"));
        assert!(read_only.allows_action("save-copy"));
        assert_eq!(
            PermissionError::ReadOnly(ReadOnlyReason::ViewerMode).to_string(),
            "viewer mode is active; editing is disabled"
        );
    }

    #[test]
    fn t063_save_as_never_overwrites_protected_source_and_allows_new_copy() {
        let scratch = Scratch::new("save-as");
        let source = scratch.path().join("protected.txt");
        fs::write(&source, "protected bytes").unwrap();
        let copy = scratch.path().join("copy.txt");

        let protected = EditPermissions::read_only();
        let reason = Err(PermissionError::ReadOnly(ReadOnlyReason::ExplicitReadOnly));
        assert_eq!(
            protected.check_in_place_save(Some(&source), &source),
            reason
        );
        assert_eq!(
            protected.check_save(SaveKind::Save, Some(&source), &source),
            reason
        );
        assert_eq!(
            protected.check_save_as(Some(&source), &source),
            Err(PermissionError::ProtectedSource)
        );
        assert_eq!(
            protected.check_save_copy(Some(&source), &source),
            Err(PermissionError::ProtectedSource)
        );

        let dotted = scratch.path().join(".").join("protected.txt");
        assert_eq!(
            protected.check_save_as(Some(&source), &dotted),
            Err(PermissionError::ProtectedSource)
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            use std::os::unix::fs::PermissionsExt;

            let link = scratch.path().join("link.txt");
            symlink(&source, &link).unwrap();
            assert_eq!(
                protected.check_save_as(Some(&source), &link),
                Err(PermissionError::ProtectedSource)
            );

            let hard = scratch.path().join("hard.txt");
            if fs::hard_link(&source, &hard).is_ok() {
                assert_eq!(
                    protected.check_save_as(Some(&source), &hard),
                    Err(PermissionError::ProtectedSource)
                );
            }

            let locked = scratch.path().join("locked.txt");
            fs::write(&locked, "locked").unwrap();
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o444)).unwrap();
            assert_eq!(
                protected.check_save_as(Some(&source), &locked),
                Err(PermissionError::TargetReadOnly)
            );
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o644)).unwrap();

            fs::set_permissions(&source, fs::Permissions::from_mode(0o444)).unwrap();
            let filesystem_protected = EditPermissions::from_path(&source).unwrap();
            assert!(filesystem_protected.is_read_only());
            assert_eq!(
                filesystem_protected.primary_reason(),
                Some(ReadOnlyReason::Filesystem)
            );
            assert_eq!(
                filesystem_protected.check_save_as(Some(&source), &source),
                Err(PermissionError::ProtectedSource)
            );
            assert_eq!(
                filesystem_protected.check_save_as(Some(&source), &copy),
                Ok(())
            );
            fs::set_permissions(&source, fs::Permissions::from_mode(0o644)).unwrap();
        }

        // A new destination is allowed for a read-only document.
        assert_eq!(protected.check_save_as(Some(&source), &copy), Ok(()));
        assert_eq!(protected.check_save_copy(Some(&source), &copy), Ok(()));
        assert_eq!(
            protected.check_save_as(Some(&source), &scratch.path().join("nested.txt")),
            Ok(())
        );
        assert!(protected.allows_save_destination(SaveKind::SaveAs, Some(&source), &copy));

        // Another existing writable destination may be used as the new copy.
        let other = scratch.path().join("other.txt");
        fs::write(&other, "other").unwrap();
        assert_eq!(protected.check_save_as(Some(&source), &other), Ok(()));

        // None of the checks touched the protected source.
        assert_eq!(fs::read_to_string(&source).unwrap(), "protected bytes");

        // An editable document may Save As over its own source, but "Save a
        // Copy" never targets the current source.
        let editable = EditPermissions::editable();
        assert_eq!(editable.check_save_as(Some(&source), &source), Ok(()));
        assert_eq!(
            editable.check_save_copy(Some(&source), &source),
            Err(PermissionError::ProtectedSource)
        );
        assert_eq!(editable.check_in_place_save(Some(&source), &source), Ok(()));
    }

    #[cfg(unix)]
    #[test]
    fn t063_filesystem_read_only_is_detected_and_refreshed_from_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let scratch = Scratch::new("fs-mode");
        let path = scratch.path().join("notes.txt");
        fs::write(&path, "data").unwrap();

        let mut permissions = EditPermissions::from_path(&path).unwrap();
        assert!(permissions.is_editable());
        assert!(!permissions.is_filesystem_read_only());
        assert_eq!(
            EditPermissions::from_metadata(&fs::metadata(&path).unwrap()),
            permissions
        );

        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
        assert!(permissions.refresh_filesystem_read_only(&path).unwrap());
        assert!(permissions.is_filesystem_read_only());
        assert_eq!(
            permissions.primary_reason(),
            Some(ReadOnlyReason::Filesystem)
        );
        assert_eq!(
            permissions.check_typing(),
            Err(PermissionError::ReadOnly(ReadOnlyReason::Filesystem))
        );
        assert!(permissions.allows_action("find"));
        assert!(permissions.allows_action("copy"));
        assert!(!permissions.allows_action("paste"));
        assert!(!permissions.allows_action("save"));
        assert!(permissions.allows_action("save-as"));
        assert_eq!(
            EditPermissions::from_path(&path).unwrap().primary_reason(),
            Some(ReadOnlyReason::Filesystem)
        );

        permissions.set_explicit_read_only(false);
        assert!(permissions.is_read_only());

        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!permissions.refresh_filesystem_read_only(&path).unwrap());
        assert!(permissions.is_editable());
        assert_eq!(permissions.check_typing(), Ok(()));

        fs::remove_file(&path).unwrap();
        assert!(!permissions.refresh_filesystem_read_only(&path).unwrap());
        assert!(permissions.is_editable());
    }
}
