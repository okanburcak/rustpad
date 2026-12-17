//! Apply approved folder replacements safely (T048).
//!
//! The folder preview (T047, in the app crate) builds a read-only plan. The
//! app translates each selected `PreviewFile` into an [`ApprovedFile`] (this
//! crate cannot depend on the app or GTK) and calls [`apply_approved`]. For
//! every *selected* file the writer:
//!
//! 1. rechecks the selected root (still a directory, same canonical path and,
//!    when recorded, the same device/inode);
//! 2. rechecks the open buffer state: a dirty buffer is skipped, a clean
//!    buffer whose version differs from the approved one is skipped;
//! 3. resolves the target, refuses targets whose parent or resolved file lies
//!    outside the root, opens the file read-only (non-blocking, so a swapped
//!    FIFO cannot stall) and compares the identity of the descriptor it
//!    actually opened with the path and with the approved identity. When no
//!    identity was approved, the approved modification time must be present
//!    and match, otherwise the file is skipped as unverifiable; a different
//!    inode with identical text is never written unless it was approved;
//! 4. compares the exact bytes read with the approved fingerprint (length,
//!    FNV-1a 64 hash, modification time), decodes them with the storage
//!    rules, requires the approved encoding, validates every edit range (and
//!    its original text when known) and re-encodes with the same encoding.
//!    Untouched text keeps its original `\r\n`, `\r` and `\n` bytes;
//! 5. stores a verified original-byte backup (private file, listed in a
//!    `manifest.tsv` written atomically) *before* writing;
//! 6. writes a temporary file next to the target with the original
//!    permissions, syncs it, rechecks buffer, path identity, metadata and the
//!    exact bytes just before the atomic rename, and only then renames.
//!
//! Every selected file gets exactly one [`FileOutcome`]; deselected files are
//! only counted in [`ApplyReport::deselected`]. A file whose write is skipped
//! or fails keeps its original bytes and its backup is discarded. Replaced
//! files can be restored with [`restore`] / [`restore_all`], which refuse to
//! overwrite a file edited after the replacement unless forced.
//!
//! Hard-linked files are skipped because a rename would split the link. Files
//! reached through a symlink are written at their resolved path, keeping the
//! link. Applying the same approval twice never replaces twice: the second
//! run sees changed content and skips.

mod backup;

#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use rustpad_contracts::Version;
use rustpad_storage::codec::{DecodedText, Encoding as CodecEncoding};
use rustpad_storage::files::encode_checked;
use rustpad_storage::{Encoding, FileFormat, LineEnding, LoadedText};

use crate::walk::DEFAULT_MAX_FILE_SIZE;
use crate::Cancellation;

pub use backup::{
    restore, restore_all, BackupEntry, BackupManifest, RestoreOutcome, RestoreStatus, MANIFEST_FILE,
};

/// FNV-1a 64-bit hash, identical to the preview's `content_hash`, so preview
/// fingerprints translate directly.
pub fn content_hash(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Length, hash and (optionally) modification time of exact on-disk bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ContentFingerprint {
    pub len: u64,
    pub hash: u64,
    pub modified: Option<SystemTime>,
}

impl ContentFingerprint {
    pub fn of_bytes(bytes: &[u8], modified: Option<SystemTime>) -> Self {
        Self {
            len: bytes.len() as u64,
            hash: content_hash(bytes),
            modified,
        }
    }

    /// Same length and hash as `bytes` (modification time is ignored).
    pub fn matches_bytes(&self, bytes: &[u8]) -> bool {
        self.len == bytes.len() as u64 && self.hash == content_hash(bytes)
    }

    pub fn same_content(&self, other: &Self) -> bool {
        self.len == other.len && self.hash == other.hash
    }
}

/// Device and inode of a file. `None` on platforms without them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FileIdentity {
    pub device: u64,
    pub inode: u64,
}

impl FileIdentity {
    pub fn of_metadata(metadata: &fs::Metadata) -> Option<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some(Self {
                device: metadata.dev(),
                inode: metadata.ino(),
            })
        }
        #[cfg(not(unix))]
        {
            let _ = metadata;
            None
        }
    }

    /// Identity of the file `path` resolves to (symlinks followed).
    pub fn of_path(path: &Path) -> io::Result<Option<Self>> {
        fs::metadata(path).map(|metadata| Self::of_metadata(&metadata))
    }
}

/// One approved edit in decoded-text byte offsets (no BOM).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileEdit {
    pub range: Range<usize>,
    /// Text the preview saw at `range`; checked when present.
    pub original: Option<String>,
    pub replacement: String,
}

impl FileEdit {
    pub fn new(range: Range<usize>, replacement: impl Into<String>) -> Self {
        Self {
            range,
            original: None,
            replacement: replacement.into(),
        }
    }

    pub fn with_original(mut self, original: impl Into<String>) -> Self {
        self.original = Some(original.into());
        self
    }
}

/// A toolkit-independent approved file, translated from the preview.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovedFile {
    /// Full path; the identifier of the row.
    pub path: PathBuf,
    /// Only selected files are written and counted.
    pub selected: bool,
    /// Fingerprint of the bytes the plan was built from.
    pub fingerprint: ContentFingerprint,
    /// Identity of the file the preview read, when it was captured.
    pub identity: Option<FileIdentity>,
    /// Encoding and line endings seen by the preview.
    pub format: FileFormat,
    /// Explicit codec selected by an open document when the legacy formats
    /// cannot represent it (for example Windows-1254 on an ASCII file, or a
    /// BOM-less UTF-16 document). When set, the writer decodes and encodes
    /// with exactly this codec instead of the legacy BOM/UTF-8 rules.
    pub codec: Option<CodecEncoding>,
    /// Version of the first clean tab showing the file at preview time.
    pub open_version: Option<Version>,
    /// Every clean tab revision showing the file at preview time (including
    /// `open_version` when present). The same file can be open in several tabs.
    pub open_versions: Vec<Version>,
    /// Sorted, non-overlapping edits.
    pub edits: Vec<FileEdit>,
}

impl ApprovedFile {
    pub fn new(
        path: impl Into<PathBuf>,
        fingerprint: ContentFingerprint,
        format: FileFormat,
        edits: Vec<FileEdit>,
    ) -> Self {
        Self {
            path: path.into(),
            selected: true,
            fingerprint,
            identity: None,
            format,
            codec: None,
            open_version: None,
            open_versions: Vec::new(),
            edits,
        }
    }

    /// Carry an explicit document codec that the folder writer must preserve.
    pub fn with_codec_encoding(mut self, codec: Option<CodecEncoding>) -> Self {
        self.codec = codec;
        self
    }

    pub fn with_identity(mut self, identity: Option<FileIdentity>) -> Self {
        self.identity = identity;
        self
    }

    pub fn with_open_version(mut self, version: Option<Version>) -> Self {
        self.open_version = version;
        self.open_versions = version.into_iter().collect();
        self
    }

    /// Record every clean tab revision that was open for this file at preview
    /// time. `open_version` remains the first entry for compatibility.
    pub fn with_open_versions<I>(mut self, versions: I) -> Self
    where
        I: IntoIterator<Item = Version>,
    {
        self.open_versions = versions.into_iter().collect();
        self.open_version = self.open_versions.first().copied();
        self
    }

    pub fn with_selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    pub fn replacement_count(&self) -> usize {
        self.edits.len()
    }
}

/// The user's confirmed selection below one root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalSet {
    pub root: PathBuf,
    pub root_identity: Option<FileIdentity>,
    pub files: Vec<ApprovedFile>,
}

impl ApprovalSet {
    pub fn new(root: impl Into<PathBuf>, files: Vec<ApprovedFile>) -> Self {
        Self {
            root: root.into(),
            root_identity: None,
            files,
        }
    }

    pub fn with_root_identity(mut self, identity: Option<FileIdentity>) -> Self {
        self.root_identity = identity;
        self
    }

    pub fn selected_count(&self) -> usize {
        self.files.iter().filter(|file| file.selected).count()
    }
}

/// Live state of an editor buffer for a path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BufferState {
    Closed,
    Open {
        version: Version,
        dirty: bool,
    },
    /// The path is open in more than one tab. Every entry must be checked
    /// before writing; the file is safe only when all tabs are clean and
    /// their revisions match the preview snapshot.
    OpenMany {
        tabs: Vec<(Version, bool)>,
    },
}

/// Queried before reading and again just before the rename.
pub trait BufferStates {
    fn state(&self, path: &Path) -> BufferState;
}

impl<F> BufferStates for F
where
    F: Fn(&Path) -> BufferState,
{
    fn state(&self, path: &Path) -> BufferState {
        self(path)
    }
}

/// No file is open in the editor.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoOpenBuffers;

impl BufferStates for NoOpenBuffers {
    fn state(&self, _path: &Path) -> BufferState {
        BufferState::Closed
    }
}

/// Injection points for the write step (failure and race simulation).
pub trait WriteHooks {
    /// Write `bytes` into the temporary file for `path`.
    fn write_temp(&self, path: &Path, file: &mut File, bytes: &[u8]) -> io::Result<()> {
        let _ = path;
        file.write_all(bytes)
    }

    /// Called after the temporary file is complete, before the final recheck.
    fn before_commit(&self, path: &Path) {
        let _ = path;
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultHooks;

impl WriteHooks for DefaultHooks {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApplyOptions {
    /// Parent of the per-run backup directory (created when first needed).
    pub backup_root: PathBuf,
    /// Larger files are skipped. `None` disables the bound.
    pub max_file_size: Option<u64>,
    /// Allow writing symlinked files whose resolved target is outside root.
    pub allow_targets_outside_root: bool,
}

impl ApplyOptions {
    pub fn new(backup_root: impl Into<PathBuf>) -> Self {
        Self {
            backup_root: backup_root.into(),
            max_file_size: Some(DEFAULT_MAX_FILE_SIZE),
            allow_targets_outside_root: false,
        }
    }
}

/// Why a selected file was not written. Its bytes are unchanged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SkipReason {
    RootChanged,
    OutsideRoot,
    Missing,
    NotRegularFile,
    IdentityChanged {
        expected: Option<FileIdentity>,
        found: Option<FileIdentity>,
    },
    /// Neither an identity nor a modification time was approved.
    IdentityUnverified,
    /// The disk bytes differ from the approved fingerprint.
    ContentChanged,
    /// The file changed between the backup and the rename.
    ChangedBeforeCommit,
    EncodingChanged {
        expected: Encoding,
        found: Encoding,
    },
    UndecodableText,
    DirtyBuffer {
        version: Version,
    },
    BufferChanged {
        expected: Option<Version>,
        found: Version,
    },
    HardLinked {
        links: u64,
    },
    TooLarge {
        len: u64,
        limit: u64,
    },
    EditMismatch,
    NoChange,
    /// Another selected entry already covered the same file.
    Duplicate,
}

impl fmt::Display for SkipReason {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RootChanged => out.write_str("The selected folder changed"),
            Self::OutsideRoot => out.write_str("Outside the selected folder"),
            Self::Missing => out.write_str("File no longer exists"),
            Self::NotRegularFile => out.write_str("Not a regular file"),
            Self::IdentityChanged { .. } => out.write_str("File was replaced by another file"),
            Self::IdentityUnverified => out.write_str("File identity cannot be verified"),
            Self::ContentChanged => out.write_str("File changed since the preview"),
            Self::ChangedBeforeCommit => out.write_str("File changed while being replaced"),
            Self::EncodingChanged { expected, found } => {
                write!(out, "Encoding changed from {expected:?} to {found:?}")
            }
            Self::UndecodableText => out.write_str("File is no longer valid text"),
            Self::DirtyBuffer { .. } => out.write_str("Open with unsaved changes"),
            Self::BufferChanged { .. } => out.write_str("Open document changed since the preview"),
            Self::HardLinked { links } => write!(out, "File has {links} hard links"),
            Self::TooLarge { len, limit } => {
                write!(out, "File too large ({len} bytes, limit {limit})")
            }
            Self::EditMismatch => out.write_str("Planned edits no longer fit the file"),
            Self::NoChange => out.write_str("Nothing to replace"),
            Self::Duplicate => out.write_str("Already handled through another path"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureStage {
    Read,
    Encode,
    Backup,
    Write,
    Commit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileStatus {
    Replaced {
        replacements: usize,
        backup: PathBuf,
    },
    Skipped(SkipReason),
    /// The original bytes are intact.
    Failed {
        stage: FailureStage,
        message: String,
    },
    Cancelled,
}

impl fmt::Display for FileStatus {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Replaced { replacements, .. } => write!(out, "Replaced {replacements}"),
            Self::Skipped(reason) => write!(out, "Skipped: {reason}"),
            Self::Failed { stage, message } => write!(out, "Failed ({stage:?}): {message}"),
            Self::Cancelled => out.write_str("Cancelled"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileOutcome {
    pub path: PathBuf,
    pub status: FileStatus,
    /// A clean open buffer that must be reloaded after a replacement.
    pub reload_buffer: Option<Version>,
}

/// One outcome per selected file, in approval order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ApplyReport {
    pub outcomes: Vec<FileOutcome>,
    pub deselected: usize,
    pub backups: BackupManifest,
}

impl ApplyReport {
    pub fn selected(&self) -> usize {
        self.outcomes.len()
    }

    fn count(&self, predicate: impl Fn(&FileStatus) -> bool) -> usize {
        self.outcomes
            .iter()
            .filter(|o| predicate(&o.status))
            .count()
    }

    pub fn replaced(&self) -> usize {
        self.count(|s| matches!(s, FileStatus::Replaced { .. }))
    }

    pub fn skipped(&self) -> usize {
        self.count(|s| matches!(s, FileStatus::Skipped(_)))
    }

    pub fn failed(&self) -> usize {
        self.count(|s| matches!(s, FileStatus::Failed { .. }))
    }

    pub fn cancelled(&self) -> usize {
        self.count(|s| matches!(s, FileStatus::Cancelled))
    }

    pub fn outcome(&self, path: &Path) -> Option<&FileOutcome> {
        self.outcomes.iter().find(|outcome| outcome.path == path)
    }

    pub fn backup_dir(&self) -> Option<&Path> {
        self.backups.dir.as_deref()
    }
}

/// Apply `approval` with default write behaviour.
pub fn apply_approved(
    approval: &ApprovalSet,
    options: &ApplyOptions,
    buffers: &dyn BufferStates,
    cancel: &Cancellation,
) -> ApplyReport {
    apply_approved_with_hooks(approval, options, buffers, cancel, &DefaultHooks)
}

/// Apply `approval`, using `hooks` for the temporary write and pre-commit.
pub fn apply_approved_with_hooks(
    approval: &ApprovalSet,
    options: &ApplyOptions,
    buffers: &dyn BufferStates,
    cancel: &Cancellation,
    hooks: &dyn WriteHooks,
) -> ApplyReport {
    let mut report = ApplyReport::default();
    let mut session = backup::BackupSession::new(options.backup_root.clone());
    let mut seen = HashSet::new();
    let root = check_root(approval);
    for file in &approval.files {
        if !file.selected {
            report.deselected += 1;
            continue;
        }
        let (status, reload_buffer) = if cancel.is_cancelled() {
            (FileStatus::Cancelled, None)
        } else {
            match &root {
                Err(reason) => (FileStatus::Skipped(reason.clone()), None),
                Ok(root) => {
                    let mut context = Context {
                        approval,
                        root: root.as_path(),
                        options,
                        buffers,
                        hooks,
                        session: &mut session,
                        seen: &mut seen,
                    };
                    match context.apply_one(file) {
                        Ok((status, reload)) => (status, reload),
                        Err(status) => (status, None),
                    }
                }
            }
        };
        let reload_buffer = match status {
            FileStatus::Replaced { .. } => reload_buffer,
            _ => None,
        };
        report.outcomes.push(FileOutcome {
            path: file.path.clone(),
            status,
            reload_buffer,
        });
    }
    report.backups = session.manifest();
    report
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum SeenKey {
    Identity(FileIdentity),
    Path(PathBuf),
}

struct Context<'a> {
    approval: &'a ApprovalSet,
    root: &'a Path,
    options: &'a ApplyOptions,
    buffers: &'a dyn BufferStates,
    hooks: &'a dyn WriteHooks,
    session: &'a mut backup::BackupSession,
    seen: &'a mut HashSet<SeenKey>,
}

fn skip(reason: SkipReason) -> FileStatus {
    FileStatus::Skipped(reason)
}

fn failed(stage: FailureStage, error: impl fmt::Display) -> FileStatus {
    FileStatus::Failed {
        stage,
        message: error.to_string(),
    }
}

fn read_failure(error: io::Error) -> FileStatus {
    if error.kind() == io::ErrorKind::NotFound {
        skip(SkipReason::Missing)
    } else {
        failed(FailureStage::Read, error)
    }
}

impl Context<'_> {
    fn apply_one(
        &mut self,
        file: &ApprovedFile,
    ) -> Result<(FileStatus, Option<Version>), FileStatus> {
        let path = file.path.as_path();
        self.recheck_root()?;
        buffer_gate(file, self.buffers, &[path])?;

        // Location: parent and resolved file must stay below the root.
        let link_metadata = fs::symlink_metadata(path).map_err(read_failure)?;
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let canonical_parent = fs::canonicalize(parent).map_err(read_failure)?;
        if !canonical_parent.starts_with(self.root) {
            return Err(skip(SkipReason::OutsideRoot));
        }
        let resolved = fs::canonicalize(path).map_err(read_failure)?;
        if !link_metadata.file_type().is_symlink()
            && resolved.parent() != Some(canonical_parent.as_path())
        {
            return Err(skip(SkipReason::OutsideRoot));
        }
        if !self.options.allow_targets_outside_root && !resolved.starts_with(self.root) {
            return Err(skip(SkipReason::OutsideRoot));
        }
        let reload = buffer_gate(file, self.buffers, &[path, resolved.as_path()])?;

        // Open what is actually there and compare identities.
        let mut handle = open_read(path).map_err(read_failure)?;
        let metadata = handle.metadata().map_err(read_failure)?;
        if !metadata.is_file() {
            return Err(skip(SkipReason::NotRegularFile));
        }
        let opened = FileIdentity::of_metadata(&metadata);
        let at_path = fs::metadata(&resolved).map_err(read_failure)?;
        if FileIdentity::of_metadata(&at_path) != opened {
            return Err(skip(SkipReason::IdentityChanged {
                expected: file.identity,
                found: FileIdentity::of_metadata(&at_path),
            }));
        }
        match file.identity {
            Some(expected) if Some(expected) != opened => {
                return Err(skip(SkipReason::IdentityChanged {
                    expected: Some(expected),
                    found: opened,
                }));
            }
            Some(_) => {}
            None if file.fingerprint.modified.is_none() => {
                return Err(skip(SkipReason::IdentityUnverified));
            }
            None => {}
        }
        let modified = metadata.modified().ok();
        if file.fingerprint.modified.is_some() && modified != file.fingerprint.modified {
            return Err(skip(SkipReason::ContentChanged));
        }
        if metadata.len() != file.fingerprint.len {
            return Err(skip(SkipReason::ContentChanged));
        }
        if let Some(limit) = self.options.max_file_size {
            if metadata.len() > limit {
                return Err(skip(SkipReason::TooLarge {
                    len: metadata.len(),
                    limit,
                }));
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if metadata.nlink() > 1 {
                return Err(skip(SkipReason::HardLinked {
                    links: metadata.nlink(),
                }));
            }
        }
        let key = match opened {
            Some(identity) => SeenKey::Identity(identity),
            None => SeenKey::Path(resolved.clone()),
        };
        if !self.seen.insert(key) {
            return Err(skip(SkipReason::Duplicate));
        }
        let bytes = read_bounded(&mut handle, file.fingerprint.len).map_err(read_failure)?;
        drop(handle);
        if !file.fingerprint.matches_bytes(&bytes) {
            return Err(skip(SkipReason::ContentChanged));
        }

        // Re-plan on the verified bytes with the same encoding. A document
        // whose codec is not one of the legacy BOM/UTF-8 formats (for example
        // an ASCII file explicitly opened as Windows-1254) is decoded and
        // encoded with its selected codec so a non-ASCII replacement is
        // written in that codec, never silently as UTF-8 bytes.
        let old_text;
        let new_text;
        let new_bytes;
        if let Some(codec) = file.codec {
            let decoded = DecodedText::decode_explicit(&bytes, codec)
                .map_err(|_| skip(SkipReason::UndecodableText))?;
            // The approved bytes must be canonical for this codec so a
            // round-trip never changes bytes outside the planned edits.
            match codec.encode_checked(&decoded.text) {
                Ok(round_trip) if round_trip == bytes => {}
                _ => return Err(skip(SkipReason::UndecodableText)),
            }
            old_text = decoded.text;
            new_text = apply_file_edits(&old_text, &file.edits)
                .ok_or_else(|| skip(SkipReason::EditMismatch))?;
            if new_text == old_text {
                return Err(skip(SkipReason::NoChange));
            }
            new_bytes = codec
                .encode_checked(&new_text)
                .map_err(|e| failed(FailureStage::Encode, e))?;
        } else {
            let loaded =
                LoadedText::from_bytes(&bytes).map_err(|_| skip(SkipReason::UndecodableText))?;
            if loaded.format.encoding != file.format.encoding {
                return Err(skip(SkipReason::EncodingChanged {
                    expected: file.format.encoding,
                    found: loaded.format.encoding,
                }));
            }
            old_text = loaded.text;
            new_text = apply_file_edits(&old_text, &file.edits)
                .ok_or_else(|| skip(SkipReason::EditMismatch))?;
            if new_text == old_text {
                return Err(skip(SkipReason::NoChange));
            }
            let format = FileFormat {
                encoding: loaded.format.encoding,
                line_ending: LineEnding::detect(&new_text),
            };
            new_bytes =
                encode_checked(&new_text, format).map_err(|e| failed(FailureStage::Encode, e))?;
        }
        if new_bytes == bytes {
            return Err(skip(SkipReason::NoChange));
        }
        check_writable(&resolved, &metadata)?;

        // Backup first, then write a sibling temporary file.
        let entry = self
            .session
            .store(path, &resolved, &bytes, &new_bytes)
            .map_err(|e| failed(FailureStage::Backup, e))?;
        let dir = resolved
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let (temp, mut temp_file) = match create_temp(&dir, &resolved) {
            Ok(created) => created,
            Err(error) => {
                self.session.discard(&entry);
                return Err(failed(FailureStage::Write, error));
            }
        };
        let written = self
            .hooks
            .write_temp(path, &mut temp_file, &new_bytes)
            .and_then(|()| temp_file.set_permissions(metadata.permissions()))
            .and_then(|()| temp_file.sync_all());
        drop(temp_file);
        if let Err(error) = written {
            let _ = fs::remove_file(&temp);
            self.session.discard(&entry);
            return Err(failed(FailureStage::Write, error));
        }

        // Final recheck immediately before the atomic rename.
        self.hooks.before_commit(path);
        let rechecked = self
            .recheck_root()
            .and_then(|()| buffer_gate(file, self.buffers, &[path, resolved.as_path()]).map(drop))
            .and_then(|()| recheck_target(path, &resolved, opened, modified, &bytes));
        if let Err(status) = rechecked {
            let _ = fs::remove_file(&temp);
            self.session.discard(&entry);
            return Err(status);
        }
        if let Err(error) = fs::rename(&temp, &resolved) {
            let _ = fs::remove_file(&temp);
            self.session.discard(&entry);
            return Err(failed(FailureStage::Commit, error));
        }
        sync_dir(&dir);
        let backup = entry.backup.clone();
        self.session.commit(entry);
        Ok((
            FileStatus::Replaced {
                replacements: file.edits.len(),
                backup,
            },
            reload,
        ))
    }

    fn recheck_root(&self) -> Result<(), FileStatus> {
        match check_root(self.approval) {
            Ok(root) if root == self.root => Ok(()),
            _ => Err(skip(SkipReason::RootChanged)),
        }
    }
}

fn check_root(approval: &ApprovalSet) -> Result<PathBuf, SkipReason> {
    let metadata = fs::metadata(&approval.root).map_err(|_| SkipReason::RootChanged)?;
    if !metadata.is_dir() {
        return Err(SkipReason::RootChanged);
    }
    if let Some(expected) = approval.root_identity {
        if FileIdentity::of_metadata(&metadata) != Some(expected) {
            return Err(SkipReason::RootChanged);
        }
    }
    fs::canonicalize(&approval.root).map_err(|_| SkipReason::RootChanged)
}

fn buffer_gate(
    file: &ApprovedFile,
    buffers: &dyn BufferStates,
    paths: &[&Path],
) -> Result<Option<Version>, FileStatus> {
    let mut reload = None;
    for path in paths {
        match buffers.state(path) {
            BufferState::Closed => {}
            BufferState::Open {
                version,
                dirty: true,
            } => return Err(skip(SkipReason::DirtyBuffer { version })),
            BufferState::Open {
                version,
                dirty: false,
            } => {
                if let Some(expected) = file.open_version {
                    if expected != version {
                        return Err(skip(SkipReason::BufferChanged {
                            expected: Some(expected),
                            found: version,
                        }));
                    }
                }
                reload.get_or_insert(version);
            }
            BufferState::OpenMany { tabs } => {
                if let Some((version, _)) = tabs.iter().find(|(_, dirty)| *dirty) {
                    return Err(skip(SkipReason::DirtyBuffer { version: *version }));
                }
                let has_expected = file.open_version.is_some() || !file.open_versions.is_empty();
                for (version, _) in &tabs {
                    if has_expected {
                        let expected = if file.open_versions.is_empty() {
                            // Legacy approvals only carry the single old field.
                            file.open_version == Some(*version)
                        } else {
                            file.open_versions.contains(version)
                        };
                        if !expected {
                            return Err(skip(SkipReason::BufferChanged {
                                expected: file.open_version,
                                found: *version,
                            }));
                        }
                    }
                    reload.get_or_insert(*version);
                }
            }
        }
    }
    Ok(reload)
}

/// Re-stat and re-read the target; anything different from the bytes that
/// were backed up means a concurrent change.
fn recheck_target(
    path: &Path,
    resolved: &Path,
    opened: Option<FileIdentity>,
    modified: Option<SystemTime>,
    bytes: &[u8],
) -> Result<(), FileStatus> {
    let changed = || skip(SkipReason::ChangedBeforeCommit);
    if fs::canonicalize(path).ok().as_deref() != Some(resolved) {
        return Err(changed());
    }
    let mut handle = open_read(resolved).map_err(|_| changed())?;
    let metadata = handle.metadata().map_err(|_| changed())?;
    if !metadata.is_file()
        || FileIdentity::of_metadata(&metadata) != opened
        || metadata.len() != bytes.len() as u64
        || metadata.modified().ok() != modified
    {
        return Err(changed());
    }
    let current = read_bounded(&mut handle, bytes.len() as u64).map_err(|_| changed())?;
    if current != bytes {
        return Err(changed());
    }
    check_writable(resolved, &metadata)
}

fn check_writable(path: &Path, expected: &fs::Metadata) -> Result<(), FileStatus> {
    let permission_denied = || {
        failed(
            FailureStage::Write,
            format!("{} is read-only", path.display()),
        )
    };
    if expected.permissions().readonly() {
        return Err(permission_denied());
    }
    // Opening without truncation checks the caller's effective permissions.
    let handle = open_nonblocking(path, OpenOptions::new().write(true))
        .map_err(|error| failed(FailureStage::Write, error))?;
    let actual = handle
        .metadata()
        .map_err(|error| failed(FailureStage::Write, error))?;
    if !actual.is_file()
        || FileIdentity::of_metadata(&actual) != FileIdentity::of_metadata(expected)
    {
        return Err(skip(SkipReason::ChangedBeforeCommit));
    }
    if actual.permissions().readonly() {
        return Err(permission_denied());
    }
    Ok(())
}

/// Apply sorted, non-overlapping edits; `None` if any edit does not fit.
fn apply_file_edits(text: &str, edits: &[FileEdit]) -> Option<String> {
    let mut out = String::with_capacity(text.len());
    let mut last = 0usize;
    for edit in edits {
        let range = &edit.range;
        if range.start < last
            || range.start > range.end
            || range.end > text.len()
            || !text.is_char_boundary(range.start)
            || !text.is_char_boundary(range.end)
        {
            return None;
        }
        if let Some(original) = &edit.original {
            if &text[range.clone()] != original {
                return None;
            }
        }
        out.push_str(&text[last..range.start]);
        out.push_str(&edit.replacement);
        last = range.end;
    }
    out.push_str(&text[last..]);
    Some(out)
}

fn read_bounded(file: &mut File, expected: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(expected.min(1 << 24) as usize);
    file.take(expected.saturating_add(1))
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Open read-only without blocking on a FIFO swapped in by a rename.
pub(crate) fn open_read(path: &Path) -> io::Result<File> {
    crate::walk::open_candidate_file(path)
}

fn open_nonblocking(path: &Path, options: &mut OpenOptions) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        const O_NONBLOCK: i32 = 0o4000;
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        const O_NONBLOCK: i32 = 0x0004;
        options.custom_flags(O_NONBLOCK);
    }
    options.open(path)
}

/// Create a private, unique temporary file in `dir` next to `target`.
pub(crate) fn create_temp(dir: &Path, target: &Path) -> io::Result<(PathBuf, File)> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let base = target
        .file_name()
        .filter(|name| name.len() <= 160)
        .map(|name| name.to_os_string())
        .unwrap_or_else(|| OsString::from("file"));
    loop {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut name = OsString::from(".");
        name.push(&base);
        name.push(format!(".rustpad-replace-{}-{n}.tmp", std::process::id()));
        let temp = dir.join(name);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&temp) {
            Ok(file) => return Ok((temp, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
}

pub(crate) fn sync_dir(dir: &Path) {
    let _ = File::open(dir).and_then(|handle| handle.sync_all());
}

/// Atomically replace `target` with `bytes` (temp file + rename).
pub(crate) fn write_atomic(
    target: &Path,
    bytes: &[u8],
    permissions: Option<fs::Permissions>,
) -> io::Result<()> {
    let dir = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .to_path_buf();
    let (temp, mut file) = create_temp(&dir, target)?;
    let outcome = file
        .write_all(bytes)
        .and_then(|()| match permissions {
            Some(permissions) => file.set_permissions(permissions),
            None => Ok(()),
        })
        .and_then(|()| file.sync_all());
    drop(file);
    if let Err(error) = outcome.and_then(|()| fs::rename(&temp, target)) {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    sync_dir(&dir);
    Ok(())
}
