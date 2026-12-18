//! External modification conflicts (T060).
//!
//! This module separates three concerns that the shell wires together:
//!
//! * [`ConflictManager`] turns a [`WatchEvent`] into either an automatic reload
//!   (for a clean, readable file) or a retained [`Conflict`] that keeps both the
//!   local buffer and the on-disk version until the user makes a deliberate
//!   choice.  Compare and Cancel never mutate the editor, the file or its undo
//!   history.
//! * [`Conflict`] / [`compare_texts`] describe the two versions and offer a
//!   line-oriented side-by-side comparison for the UI.
//! * [`DiskBaseline`] / [`save_with_recheck`] re-read the target immediately
//!   before a write.  A file that changed, disappeared or became unreadable
//!   since the baseline was captured blocks the write and returns a conflict
//!   instead.  This guard is also usable for Save As (`WriteExpectation`) and
//!   for files outside the tab host (for example search replacement).
//!
//! Renames are followed for clean tabs and become a conflict for dirty tabs;
//! deletes retain the tab content.  Choosing Keep on a dirty conflict records
//! the current external version as the acknowledged baseline without touching
//! disk, so a later deliberate save replaces it, while any *new* external edit
//! is caught by the pre-write recheck again.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use rustpad_contracts::DocumentId;
use rustpad_editor::EditorEngine;
use rustpad_storage::codec::{check_editable_text, DecodedText, Encoding as CodecEncoding};
use rustpad_storage::files::{read_exact_bounded, regular_file_stamp, BoundedRead, FileStamp};
use rustpad_storage::watch::{ChangeKind, FileWatcher, WatchEvent};
use rustpad_storage::{FileFormat, FileStore, LineEnding, LoadedText, StorageError};
use rustpad_tools::diff::{self, ChangeKind as DiffChangeKind, Diff, DiffOptions};

use rustpad_document::cache::SharedText;

pub mod dialog;

pub use dialog::ConflictDialog;

// ---------------------------------------------------------------------------
// Disk versions and baselines
// ---------------------------------------------------------------------------

/// The decoded contents and format of a file as read from `FileStore`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiskVersion {
    pub path: PathBuf,
    pub text: String,
    pub format: FileFormat,
}

impl DiskVersion {
    pub fn from_loaded(path: &Path, loaded: LoadedText) -> Self {
        Self {
            path: path.to_path_buf(),
            text: loaded.text,
            format: loaded.format,
        }
    }

    pub fn load(store: &dyn FileStore, path: &Path) -> Result<Self, StorageError> {
        let loaded = store.load(path)?;
        check_editable_text(&loaded.text).map_err(|error| {
            StorageError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                error.to_string(),
            ))
        })?;
        Ok(Self::from_loaded(path, loaded))
    }

    pub fn into_baseline(self) -> DiskBaseline {
        DiskBaseline {
            path: self.path,
            text: SharedText::new(self.text),
            format: self.format,
        }
    }
}

/// The disk version a caller last observed for a path. Used to recheck the
/// current file immediately before writing. Its text is reference-counted so
/// tracking, saving and returning the same baseline share one allocation
/// instead of copying the full file for every check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiskBaseline {
    pub path: PathBuf,
    pub text: SharedText,
    pub format: FileFormat,
}

impl DiskBaseline {
    pub fn load(store: &dyn FileStore, path: &Path) -> Result<Self, StorageError> {
        DiskVersion::load(store, path).map(DiskVersion::into_baseline)
    }

    pub fn capture(store: &dyn FileStore, path: &Path) -> Result<Self, StorageError> {
        Self::load(store, path)
    }

    pub fn matches_loaded(&self, loaded: &LoadedText) -> bool {
        loaded.text == self.text.as_str() && loaded.format == self.format
    }
}

/// Result of re-reading the disk before a write or while resolving a conflict.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiskCheck {
    /// The current decoded contents and format still match the baseline.
    Unchanged,
    /// Another version is now on disk.
    Changed(DiskVersion),
    /// The path no longer exists.
    Removed,
    /// The path exists but could not be read or decoded, or failed for another
    /// reason. The message is safe to show in the status area/dialog.
    Unreadable(String),
}

/// Re-read `baseline.path` through `store` and compare it with the baseline.
/// This performs no writes.
pub fn recheck_disk(store: &dyn FileStore, baseline: &DiskBaseline) -> DiskCheck {
    match store.load(&baseline.path) {
        Ok(loaded) => {
            if let Err(error) = check_editable_text(&loaded.text) {
                return DiskCheck::Unreadable(error.to_string());
            }
            if baseline.matches_loaded(&loaded) {
                DiskCheck::Unchanged
            } else {
                DiskCheck::Changed(DiskVersion::from_loaded(&baseline.path, loaded))
            }
        }
        Err(error) => disk_error(&error),
    }
}

fn disk_error(error: &StorageError) -> DiskCheck {
    match error {
        StorageError::Io(io_error) if io_error.kind() == io::ErrorKind::NotFound => {
            DiskCheck::Removed
        }
        other => DiskCheck::Unreadable(other.to_string()),
    }
}

enum DiskReadFailure {
    Removed,
    Unreadable(String),
    TooLarge { len: u64, limit: u64 },
}

/// Read `path` for a watcher/conflict check. When the tab has an explicit
/// codec encoding, decode the exact bytes with that codec instead of letting
/// the store guess BOM/UTF-8.
fn load_disk_version(
    store: &dyn FileStore,
    path: &Path,
    encoding: Option<CodecEncoding>,
    native_limit: Option<u64>,
) -> Result<DiskVersion, DiskReadFailure> {
    if let Some(limit) = native_limit {
        return match read_exact_bounded(path, limit) {
            Ok(BoundedRead::Bytes(bytes)) => decode_disk_version(path, encoding, &bytes),
            Ok(BoundedRead::TooLarge(len)) => Err(DiskReadFailure::TooLarge { len, limit }),
            Err(error) => Err(disk_read_failure(error)),
        };
    }
    let Some(encoding) = encoding else {
        return load_disk_version_auto(store, path);
    };
    match store.load_bytes(path) {
        Ok(bytes) => decode_disk_version(path, Some(encoding), &bytes),
        Err(StorageError::Io(io_error)) if io_error.kind() == io::ErrorKind::Unsupported => {
            // In-memory or older stores may not expose raw bytes; fall back to
            // their decoded load, which can still handle BOM/UTF-8 documents.
            load_disk_version_auto(store, path)
        }
        Err(error) => Err(disk_read_failure(error)),
    }
}

fn decode_disk_version(
    path: &Path,
    encoding: Option<CodecEncoding>,
    bytes: &[u8],
) -> Result<DiskVersion, DiskReadFailure> {
    let loaded = match encoding {
        Some(encoding) => {
            let decoded = DecodedText::decode_explicit(bytes, encoding)
                .map_err(|error| DiskReadFailure::Unreadable(error.to_string()))?;
            LoadedText {
                format: crate::encoding::legacy_format_for(encoding, &decoded.text),
                text: decoded.text,
            }
        }
        None => LoadedText::from_bytes(bytes).map_err(disk_read_failure)?,
    };
    check_editable_text(&loaded.text)
        .map_err(|error| DiskReadFailure::Unreadable(error.to_string()))?;
    Ok(DiskVersion::from_loaded(path, loaded))
}

fn disk_read_failure(error: StorageError) -> DiskReadFailure {
    match error {
        StorageError::Io(ref io_error) if io_error.kind() == io::ErrorKind::NotFound => {
            DiskReadFailure::Removed
        }
        _ => DiskReadFailure::Unreadable(error.to_string()),
    }
}

fn load_disk_version_auto(
    store: &dyn FileStore,
    path: &Path,
) -> Result<DiskVersion, DiskReadFailure> {
    let loaded = store.load(path).map_err(disk_read_failure)?;
    check_editable_text(&loaded.text)
        .map_err(|error| DiskReadFailure::Unreadable(error.to_string()))?;
    Ok(DiskVersion::from_loaded(path, loaded))
}

// ---------------------------------------------------------------------------
// External changes and conflicts
// ---------------------------------------------------------------------------

/// A normalized description of what happened to a watched file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExternalChange {
    Modified,
    Created,
    Removed,
    Renamed { to: PathBuf },
    Unreadable,
}

impl ExternalChange {
    pub fn from_watch_event(event: &WatchEvent) -> Self {
        match &event.kind {
            ChangeKind::Created => Self::Created,
            ChangeKind::Modified | ChangeKind::Appended { .. } | ChangeKind::Replaced => {
                Self::Modified
            }
            ChangeKind::Removed => Self::Removed,
            ChangeKind::Renamed { to } => Self::Renamed { to: to.clone() },
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Modified => "changed on disk",
            Self::Created => "created on disk",
            Self::Removed => "deleted on disk",
            Self::Renamed { .. } => "renamed on disk",
            Self::Unreadable => "unreadable on disk",
        }
    }
}

/// A pending external modification conflict. `local` and `disk` are the two
/// retained versions captured when the conflict was opened; neither changes
/// until a deliberate resolution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conflict {
    pub document: DocumentId,
    /// The tab's path when the conflict was detected.
    pub path: PathBuf,
    pub change: ExternalChange,
    /// Snapshot of the local buffer when the conflict was opened.
    pub local: String,
    /// The external version when it could be read.
    pub disk: Option<DiskVersion>,
    /// Why the external version could not be read, if applicable.
    pub disk_error: Option<String>,
    above_viewer_limit: bool,
    /// Whether the local tab had unsaved edits when the change arrived.
    pub dirty: bool,
}

impl Conflict {
    /// True when the external version was not read because it is above the
    /// large-file viewer threshold. Such a conflict can be kept locally or
    /// opened in the read-only viewer, but never compared or reloaded into
    /// the editable buffer.
    pub fn disk_too_large(&self) -> bool {
        self.above_viewer_limit
    }

    /// Where the document lives after a rename; otherwise its original path.
    pub fn destination_path(&self) -> &Path {
        match &self.change {
            ExternalChange::Renamed { to } => to,
            _ => &self.path,
        }
    }

    pub fn can_reload(&self) -> bool {
        self.disk.is_some()
    }

    /// Compare the retained local snapshot with the retained external version.
    pub fn comparison(&self) -> ConflictComparison {
        let external = self.disk.as_ref().map(|disk| disk.text.clone());
        let diff = compare_diff(&self.local, external.as_deref());
        ConflictComparison {
            document: self.document,
            path: self.destination_path().to_path_buf(),
            local: self.local.clone(),
            rows: diff_lines(&diff),
            external,
            diff,
        }
    }

    /// Compare the *current* buffer contents with the retained external
    /// version. Never mutates the engine or disk.
    pub fn compare(&self, engine: &dyn EditorEngine) -> ConflictComparison {
        let local = engine.text();
        let external = self.disk.as_ref().map(|disk| disk.text.clone());
        let diff = compare_diff(&local, external.as_deref());
        ConflictComparison {
            document: self.document,
            path: self.destination_path().to_path_buf(),
            local,
            rows: diff_lines(&diff),
            external,
            diff,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictChoice {
    /// Show both versions; keep the conflict pending.
    Compare,
    /// Keep the local buffer and acknowledge the disk version. Disk and undo
    /// history are untouched; the acknowledged disk version becomes the
    /// baseline for a later deliberate save.
    KeepLocal,
    /// Replace the local buffer with the retained external version. Disk is
    /// untouched, and loading the external text clears the undo history.
    ReloadDisk,
    /// Leave buffer, disk, undo history and pending conflict untouched.
    Cancel,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiffLine {
    Both(String),
    Local(String),
    External(String),
}

/// Build the one immutable change model shared by conflict comparison and tab
/// diff. Limits keep work bounded for large snapshots; a missing external
/// version compares against an empty right side so every local line is a
/// deletion.
fn compare_diff(local: &str, external: Option<&str>) -> Diff {
    let options = DiffOptions::new()
        .with_max_lines(diff::DEFAULT_MAX_LINES)
        .with_max_cells(diff::DEFAULT_MAX_CELLS);
    diff::diff_with_options(local, external.unwrap_or(""), &options)
}

/// Map the shared immutable diff model to the conflict dialog's display rows.
fn diff_lines(diff: &Diff) -> Vec<DiffLine> {
    let mut rows = Vec::new();
    for row in &diff.rows {
        match (&row.left, &row.right, row.kind) {
            (Some(left), Some(right), DiffChangeKind::Equal) => {
                rows.push(DiffLine::Both(left.text.clone()));
                // Keep the compiler aware that the right text was inspected:
                // equal rows must carry identical text.
                debug_assert_eq!(left.text, right.text);
            }
            (Some(left), Some(right), _) => {
                rows.push(DiffLine::Local(left.text.clone()));
                rows.push(DiffLine::External(right.text.clone()));
            }
            (Some(left), None, _) => rows.push(DiffLine::Local(left.text.clone())),
            (None, Some(right), _) => rows.push(DiffLine::External(right.text.clone())),
            (None, None, _) => {}
        }
    }
    rows
}

/// Side-by-side line comparison of local and external text. When the external
/// version is absent (deleted/unreadable), every local line is shown as local.
pub fn compare_texts(local: &str, external: Option<&str>) -> Vec<DiffLine> {
    diff_lines(&compare_diff(local, external))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictComparison {
    pub document: DocumentId,
    pub path: PathBuf,
    pub local: String,
    pub external: Option<String>,
    pub rows: Vec<DiffLine>,
    /// The immutable line change model shared with tab diff.
    pub diff: Diff,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConflictError {
    /// No retained conflict for this document.
    UnknownDocument,
    /// Reload was requested for a deleted/unreadable external version.
    NoExternalVersion,
    /// Reload was requested for a blocked Save As target. The target is not
    /// the document's file, so loading it would replace unrelated local text.
    SaveAsTarget,
    /// The retained external version contains U+0000 and cannot be loaded into
    /// the editable GTK buffer.
    NulCharacter,
}

impl fmt::Display for ConflictError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownDocument => f.write_str("no pending file conflict for this document"),
            Self::NoExternalVersion => f.write_str("no readable external version to reload"),
            Self::SaveAsTarget => f.write_str(
                "the Save As target is not this document's file; choose Save As again to replace it",
            ),
            Self::NulCharacter => f.write_str(
                "the disk version contains a NUL character (U+0000) and cannot be loaded into the editable editor",
            ),
        }
    }
}

impl std::error::Error for ConflictError {}

/// Result of feeding one watch event to the manager.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChangeOutcome {
    /// A clean tab was reloaded automatically.
    Reloaded {
        document: DocumentId,
        path: PathBuf,
        disk: DiskVersion,
    },
    /// A clean tab followed an external rename. The caller should update the
    /// tab's path and any watcher to `to`.
    Renamed {
        document: DocumentId,
        from: PathBuf,
        to: PathBuf,
        disk: DiskVersion,
    },
    /// The event needs a deliberate choice; both versions are retained in the
    /// returned conflict.
    NeedsChoice(Conflict),
    /// A clean tab's file is now above the large-file viewer threshold. The
    /// file was *not* read and the buffer was not touched; the caller should
    /// switch the tab to the read-only viewer (or call
    /// [`ConflictManager::retain_oversized_conflict`] if it cannot).
    TooLarge {
        document: DocumentId,
        path: PathBuf,
        len: u64,
        limit: u64,
    },
}

/// An external version that was skipped because it exceeds the large-file
/// viewer threshold. Remembered so a growing file is reported once while it
/// stays above the threshold, instead of on every watcher tick.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OversizedDisk {
    pub path: PathBuf,
    pub len: u64,
    pub limit: u64,
    viewer_retries: u8,
    observed_viewer_len: Option<u64>,
    retry_viewer_open: bool,
}

/// Result of choosing an action for a conflict.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolutionOutcome {
    Compared(ConflictComparison),
    KeptLocal {
        document: DocumentId,
        path: PathBuf,
        local_text: String,
    },
    Reloaded {
        document: DocumentId,
        path: PathBuf,
        disk: DiskVersion,
    },
    Cancelled {
        document: DocumentId,
        path: PathBuf,
    },
}

/// Tracks pending conflicts and the last acknowledged disk baseline per
/// document. It owns no GTK widgets and can be used from tests or wiring.
#[derive(Default)]
pub struct ConflictManager {
    pending: HashMap<DocumentId, Conflict>,
    baselines: HashMap<DocumentId, DiskBaseline>,
    /// Documents whose pending conflict is a blocked Save As *target*, not a
    /// change to the document's own file. Such a conflict never replaces the
    /// buffer, never moves the document's baseline and never suppresses the
    /// automatic reload of the document's own file.
    save_as_targets: HashSet<DocumentId>,
    /// Documents whose file is currently above the viewer threshold and was
    /// already reported without being read.
    oversized: HashMap<DocumentId, OversizedDisk>,
}

pub(crate) struct WatchDocument<'a> {
    pub id: DocumentId,
    pub path: &'a Path,
    pub engine: &'a dyn EditorEngine,
    pub dirty: bool,
    pub encoding: Option<CodecEncoding>,
    /// The large-file viewer threshold (`PerformancePolicy::large_view_bytes`).
    /// When set, a changed file above it is never read or decoded; `None`
    /// keeps the unbounded behaviour for in-memory/legacy callers.
    pub large_view_bytes: Option<u64>,
    /// Local windows can take a bounded read from the same descriptor that
    /// supplies the data. A caller with a custom store keeps that store's API.
    pub native_disk: bool,
}

impl ConflictManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn pending(&self, document: DocumentId) -> Option<&Conflict> {
        self.pending.get(&document)
    }

    pub fn pending_conflicts(&self) -> Vec<&Conflict> {
        let mut conflicts: Vec<&Conflict> = self.pending.values().collect();
        conflicts.sort_by_key(|conflict| conflict.document.0);
        conflicts
    }

    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub fn take_pending(&mut self, document: DocumentId) -> Option<Conflict> {
        self.save_as_targets.remove(&document);
        self.pending.remove(&document)
    }

    /// Whether the document's pending conflict is a blocked Save As target
    /// rather than an external change to the document's own file.
    pub fn is_save_as_conflict(&self, document: DocumentId) -> bool {
        self.pending.contains_key(&document) && self.save_as_targets.contains(&document)
    }

    /// Drop a pending Save As target conflict, leaving an own-file conflict
    /// untouched. Returns whether one was dropped.
    fn drop_save_as_conflict(&mut self, document: DocumentId) -> bool {
        if self.save_as_targets.remove(&document) {
            self.pending.remove(&document);
            true
        } else {
            false
        }
    }

    pub(crate) fn forget_document(&mut self, document: DocumentId) {
        self.take_pending(document);
        self.baselines.remove(&document);
        self.oversized.remove(&document);
    }

    /// The oversized external version last reported for `document`, while
    /// its file stays above the large-file viewer threshold.
    pub fn oversized_disk(&self, document: DocumentId) -> Option<&OversizedDisk> {
        self.oversized.get(&document)
    }

    pub fn baseline(&self, document: DocumentId) -> Option<&DiskBaseline> {
        self.baselines.get(&document)
    }

    /// Record the current disk state after opening or restoring a document.
    pub fn track_opened(
        &mut self,
        document: DocumentId,
        store: &dyn FileStore,
        path: &Path,
    ) -> Result<DiskBaseline, StorageError> {
        let baseline = DiskBaseline::load(store, path)?;
        self.baselines.insert(document, baseline.clone());
        Ok(baseline)
    }

    /// Record the disk state from the exact bytes a document was loaded from,
    /// without reading the file again. Falls back to a fresh read only when
    /// the bytes cannot be decoded by the storage layer (custom encodings);
    /// those documents are protected by the tab's exact raw baseline.
    pub fn track_loaded(
        &mut self,
        document: DocumentId,
        store: &dyn FileStore,
        path: &Path,
        bytes: Option<&[u8]>,
    ) -> Result<DiskBaseline, StorageError> {
        self.track_loaded_with_encoding(document, store, path, bytes, None)
    }

    /// Record the disk state from the exact bytes a document was loaded from,
    /// decoding with the tab's explicit codec when one is present. This keeps
    /// custom encodings (for example Windows-1254) from falling back to a
    /// fresh BOM/UTF-8 read.
    pub fn track_loaded_with_encoding(
        &mut self,
        document: DocumentId,
        store: &dyn FileStore,
        path: &Path,
        bytes: Option<&[u8]>,
        encoding: Option<CodecEncoding>,
    ) -> Result<DiskBaseline, StorageError> {
        if let Some(bytes) = bytes {
            match encoding {
                Some(encoding) => {
                    if let Ok(decoded) = DecodedText::decode_explicit(bytes, encoding) {
                        let format = crate::encoding::legacy_format_for(encoding, &decoded.text);
                        let baseline = DiskVersion {
                            path: path.to_path_buf(),
                            text: decoded.text,
                            format,
                        }
                        .into_baseline();
                        self.baselines.insert(document, baseline.clone());
                        return Ok(baseline);
                    }
                }
                None => {
                    if let Ok(loaded) = LoadedText::from_bytes(bytes) {
                        let baseline = DiskVersion::from_loaded(path, loaded).into_baseline();
                        self.baselines.insert(document, baseline.clone());
                        return Ok(baseline);
                    }
                }
            }
        }
        self.track_opened(document, store, path)
    }

    /// Record the disk state from text a background open worker already
    /// read and decoded with the document's codec. Neither reads nor decodes
    /// on the calling (UI) thread.
    pub fn track_decoded(&mut self, document: DocumentId, disk: DiskVersion) -> DiskBaseline {
        let baseline = disk.into_baseline();
        self.baselines.insert(document, baseline.clone());
        baseline
    }

    /// Record the disk state produced by a successful self-save.
    pub fn note_saved(&mut self, document: DocumentId, disk: DiskVersion) {
        self.baselines.insert(document, disk.into_baseline());
        self.pending.remove(&document);
        self.save_as_targets.remove(&document);
        self.oversized.remove(&document);
    }

    fn remember_conflict(&mut self, mut conflict: Conflict) -> Conflict {
        // A conflict about the document's own file supersedes a stale Save As
        // target conflict entirely; the two describe different files.
        self.drop_save_as_conflict(conflict.document);
        // Keep the local version retained from the first conflict while the
        // latest external version is available for comparison/reload.
        if let Some(existing) = self.pending.get(&conflict.document) {
            conflict.local = existing.local.clone();
        }
        self.pending.insert(conflict.document, conflict.clone());
        conflict
    }

    /// Feed a watcher event to the conflict manager.
    ///
    /// A clean, readable modification/creation (or clean rename) is applied
    /// immediately by loading the external text into `engine`. Everything else
    /// — including every change while `dirty` is true, deletion, unreadable
    /// content and renames of dirty tabs — is retained as a [`Conflict`]
    /// without touching the buffer, undo history or disk.
    pub fn on_watch_event(
        &mut self,
        document: DocumentId,
        path: &Path,
        engine: &dyn EditorEngine,
        dirty: bool,
        store: &dyn FileStore,
        event: &WatchEvent,
    ) -> ChangeOutcome {
        let document = WatchDocument {
            id: document,
            path,
            engine,
            dirty,
            encoding: None,
            large_view_bytes: None,
            native_disk: false,
        };
        self.on_watch_event_with_encoding(document, store, event)
    }

    /// Feed a watcher event to the conflict manager, decoding the changed disk
    /// file with the tab's explicit encoding when one was used to open it.
    fn on_watch_event_with_encoding(
        &mut self,
        document: WatchDocument<'_>,
        store: &dyn FileStore,
        event: &WatchEvent,
    ) -> ChangeOutcome {
        let change = ExternalChange::from_watch_event(event);
        let disk_path = match &change {
            ExternalChange::Renamed { to } => to.clone(),
            _ => document.path.to_path_buf(),
        };
        // Never read or decode an external version above the viewer
        // threshold (for example a log that grew or was replaced, or a rename
        // onto a large file): check metadata first.
        if let Some(limit) = document.large_view_bytes {
            if !matches!(&change, ExternalChange::Removed) {
                if let Some(len) = crate::wiring::performance::large_view_len(&disk_path, limit) {
                    return self.on_oversized_disk(document, change, &disk_path, len, limit);
                }
            }
        }
        let (disk, disk_error) = if matches!(&change, ExternalChange::Removed) {
            (None, None)
        } else {
            let native_limit = if document.native_disk {
                document.large_view_bytes
            } else {
                None
            };
            match load_disk_version(store, &disk_path, document.encoding, native_limit) {
                Ok(disk) => (Some(disk), None),
                Err(DiskReadFailure::Removed) => (None, None),
                Err(DiskReadFailure::Unreadable(message)) => (None, Some(message)),
                Err(DiskReadFailure::TooLarge { len, limit }) => {
                    return self.on_oversized_disk(document, change, &disk_path, len, limit);
                }
            }
        };
        let WatchDocument {
            id: document,
            path,
            engine,
            dirty,
            ..
        } = document;

        // A blocked Save As target is a different file: it must not turn a
        // clean external change to this document's own file into a prompt.
        self.drop_save_as_conflict(document);
        let already_pending = self.pending.contains_key(&document);
        if !dirty && !already_pending {
            match (&change, disk.as_ref()) {
                (ExternalChange::Modified | ExternalChange::Created, Some(disk)) => {
                    if engine.text() != disk.text {
                        engine.load(&disk.text);
                    }
                    self.baselines
                        .insert(document, disk.clone().into_baseline());
                    return ChangeOutcome::Reloaded {
                        document,
                        path: disk.path.clone(),
                        disk: disk.clone(),
                    };
                }
                (ExternalChange::Renamed { .. }, Some(disk)) => {
                    if engine.text() != disk.text {
                        engine.load(&disk.text);
                    }
                    self.baselines
                        .insert(document, disk.clone().into_baseline());
                    return ChangeOutcome::Renamed {
                        document,
                        from: path.to_path_buf(),
                        to: disk.path.clone(),
                        disk: disk.clone(),
                    };
                }
                _ => {}
            }
        }

        let conflict = Conflict {
            document,
            path: path.to_path_buf(),
            change,
            local: engine.text(),
            disk,
            disk_error,
            above_viewer_limit: false,
            dirty,
        };
        ChangeOutcome::NeedsChoice(self.remember_conflict(conflict))
    }

    /// Poll a document's shared watcher and process an event if one appears.
    pub fn poll_document(
        &mut self,
        document: DocumentId,
        path: &Path,
        engine: &dyn EditorEngine,
        dirty: bool,
        store: &dyn FileStore,
        watcher: &FileWatcher,
    ) -> Option<ChangeOutcome> {
        let document = WatchDocument {
            id: document,
            path,
            engine,
            dirty,
            encoding: None,
            large_view_bytes: None,
            native_disk: false,
        };
        self.poll_document_with_encoding(document, store, watcher)
    }

    /// Poll a document's shared watcher with the large-file viewer threshold
    /// applied: a watched file above `large_view_bytes` is reported once
    /// (from metadata only) and is neither digested, read nor decoded.
    #[allow(clippy::too_many_arguments)]
    pub fn poll_document_bounded(
        &mut self,
        document: DocumentId,
        path: &Path,
        engine: &dyn EditorEngine,
        dirty: bool,
        store: &dyn FileStore,
        watcher: &FileWatcher,
        large_view_bytes: u64,
    ) -> Option<ChangeOutcome> {
        let document = WatchDocument {
            id: document,
            path,
            engine,
            dirty,
            encoding: None,
            large_view_bytes: Some(large_view_bytes),
            native_disk: false,
        };
        self.poll_document_with_encoding(document, store, watcher)
    }

    /// Keep a clean tab's current buffer until the oversized file has the
    /// same length on consecutive polls. An open between two appends would
    /// otherwise leave the new read-only viewer bound to an obsolete revision.
    pub(crate) fn wait_for_stable_viewer_size(&mut self, document: DocumentId) -> bool {
        let Some(oversized) = self.oversized.get_mut(&document) else {
            return false;
        };
        if oversized.observed_viewer_len == Some(oversized.len) {
            return false;
        }
        oversized.observed_viewer_len = Some(oversized.len);
        oversized.retry_viewer_open = true;
        true
    }

    /// Reconsider a clean viewer open on the next normal watcher poll.
    /// The poll rechecks the file size and the document's current dirty state.
    pub(crate) fn defer_stale_viewer_open(&mut self, document: DocumentId) -> bool {
        const MAX_VIEWER_RETRIES: u8 = 8;
        let Some(oversized) = self.oversized.get_mut(&document) else {
            return false;
        };
        if oversized.viewer_retries >= MAX_VIEWER_RETRIES {
            return false;
        }
        oversized.viewer_retries += 1;
        oversized.retry_viewer_open = true;
        true
    }

    /// Poll a document's shared watcher and decode with the tab's explicit
    /// codec encoding when present.
    ///
    /// With a viewer threshold the watcher keeps its last small baseline and
    /// stops hashing once the read exceeds the threshold. A pending oversized
    /// conflict is updated as soon as its file becomes small again, even if
    /// the bytes and metadata match that older baseline exactly.
    pub(crate) fn poll_document_with_encoding(
        &mut self,
        document: WatchDocument<'_>,
        store: &dyn FileStore,
        watcher: &FileWatcher,
    ) -> Option<ChangeOutcome> {
        let Some(limit) = document.large_view_bytes else {
            let event = watcher.poll()?;
            return Some(self.on_watch_event_with_encoding(document, store, &event));
        };
        let watched = watcher.path();
        let event = match watcher.poll_bounded(limit) {
            Err(len) => {
                if self
                    .oversized_disk(document.id)
                    .is_some_and(|previous| previous.path == watched && !previous.retry_viewer_open)
                {
                    return None;
                }
                return Some(self.on_oversized_disk(
                    document,
                    ExternalChange::Modified,
                    &watched,
                    len,
                    limit,
                ));
            }
            Ok(Some(event)) => {
                self.oversized.remove(&document.id);
                event
            }
            Ok(None) => {
                let previous = self.oversized.remove(&document.id)?;
                let kind = if previous.path == watched {
                    ChangeKind::Modified
                } else {
                    // The watcher still points to the original path after a
                    // rename. Retry the destination while it remains oversized.
                    if let Some(len) =
                        crate::wiring::performance::large_view_len(&previous.path, limit)
                    {
                        let retry = previous.retry_viewer_open.then(|| previous.path.clone());
                        self.oversized.insert(document.id, previous);
                        return retry.map(|path| {
                            let change = ExternalChange::Renamed { to: path.clone() };
                            self.on_oversized_disk(document, change, &path, len, limit)
                        });
                    }
                    ChangeKind::Renamed { to: previous.path }
                };
                if !self
                    .pending(document.id)
                    .is_some_and(Conflict::disk_too_large)
                {
                    return None;
                }
                WatchEvent {
                    path: watched,
                    kind,
                    version: None,
                }
            }
        };
        Some(self.on_watch_event_with_encoding(document, store, &event))
    }

    /// Handle an external version above the viewer threshold without reading
    /// it. A clean tab without a pending conflict gets [`ChangeOutcome::TooLarge`]
    /// (switch to the viewer); anything else keeps the local buffer and
    /// retains a conflict that reports the size instead of the disk text.
    fn on_oversized_disk(
        &mut self,
        document: WatchDocument<'_>,
        change: ExternalChange,
        disk_path: &Path,
        len: u64,
        limit: u64,
    ) -> ChangeOutcome {
        let WatchDocument {
            id: document,
            path,
            engine,
            dirty,
            ..
        } = document;
        self.drop_save_as_conflict(document);
        let previous = self
            .oversized_disk(document)
            .filter(|previous| previous.path == disk_path);
        let viewer_retries = previous.map_or(0, |state| state.viewer_retries);
        let observed_viewer_len = previous.and_then(|state| state.observed_viewer_len);
        self.oversized.insert(
            document,
            OversizedDisk {
                path: disk_path.to_path_buf(),
                len,
                limit,
                viewer_retries,
                observed_viewer_len,
                retry_viewer_open: false,
            },
        );
        if !dirty && !self.pending.contains_key(&document) {
            return ChangeOutcome::TooLarge {
                document,
                path: disk_path.to_path_buf(),
                len,
                limit,
            };
        }
        ChangeOutcome::NeedsChoice(self.retain_oversized_conflict(
            document,
            path,
            change,
            engine.text(),
            dirty,
            None,
        ))
    }

    /// Retain a conflict for an oversized external version previously
    /// reported for `document` (see [`Self::oversized_disk`]). The local text
    /// is kept, nothing is read from disk and Reload stays unavailable.
    /// `note` adds a reason, for example why the viewer could not be opened.
    pub fn retain_oversized_conflict(
        &mut self,
        document: DocumentId,
        path: &Path,
        change: ExternalChange,
        local: String,
        dirty: bool,
        note: Option<&str>,
    ) -> Conflict {
        let (len, limit) = self
            .oversized
            .get(&document)
            .map_or((0, 0), |disk| (disk.len, disk.limit));
        let mut message = format!(
            "The disk version is too large to compare: it is {len} bytes, above the {limit}-byte large-file viewer limit, \
             so it was not loaded. Your text is kept; open the file again to view it read-only"
        );
        if let Some(note) = note {
            message.push_str(" (");
            message.push_str(note);
            message.push(')');
        }
        let conflict = Conflict {
            document,
            path: path.to_path_buf(),
            change,
            local,
            disk: None,
            disk_error: Some(message),
            above_viewer_limit: true,
            dirty,
        };
        self.remember_conflict(conflict)
    }

    /// Apply a deliberate choice to a pending conflict.
    ///
    /// Compare and Cancel never mutate the engine, disk or pending conflict.
    /// KeepLocal removes the pending conflict and keeps the buffer/undo intact.
    /// ReloadDisk loads the retained external version into the engine (which
    /// clears undo history) and updates the baseline.
    pub fn resolve(
        &mut self,
        document: DocumentId,
        choice: ConflictChoice,
        engine: &dyn EditorEngine,
    ) -> Result<ResolutionOutcome, ConflictError> {
        let Some(conflict) = self.pending.get(&document).cloned() else {
            return Err(ConflictError::UnknownDocument);
        };
        if self.save_as_targets.contains(&document) {
            // The conflict is about a Save As target, not the document's own
            // file: never load the target into the buffer and never move the
            // document's baseline to it.
            return match choice {
                ConflictChoice::Compare => {
                    Ok(ResolutionOutcome::Compared(conflict.compare(engine)))
                }
                ConflictChoice::Cancel => Ok(ResolutionOutcome::Cancelled {
                    document,
                    path: conflict.path.clone(),
                }),
                ConflictChoice::KeepLocal => {
                    self.drop_save_as_conflict(document);
                    Ok(ResolutionOutcome::KeptLocal {
                        document,
                        path: conflict.path.clone(),
                        local_text: engine.text(),
                    })
                }
                ConflictChoice::ReloadDisk => Err(ConflictError::SaveAsTarget),
            };
        }
        match choice {
            ConflictChoice::Compare => Ok(ResolutionOutcome::Compared(conflict.compare(engine))),
            ConflictChoice::Cancel => Ok(ResolutionOutcome::Cancelled {
                document,
                path: conflict.path.clone(),
            }),
            ConflictChoice::KeepLocal => {
                self.pending.remove(&document);
                let destination = conflict.destination_path();
                match &conflict.disk {
                    Some(disk) => {
                        self.baselines
                            .insert(document, disk.clone().into_baseline());
                    }
                    None if matches!(&conflict.change, ExternalChange::Removed) => {
                        // The file is gone; a deliberate later save recreates it.
                        self.baselines.remove(&document);
                    }
                    None => {
                        // An unreadable rename still changes the document's
                        // path; never retain the old path's baseline as if it
                        // described the new destination.
                        let stale = self
                            .baselines
                            .get(&document)
                            .is_some_and(|baseline| baseline.path != destination);
                        if stale {
                            self.baselines.remove(&document);
                        }
                    }
                }
                Ok(ResolutionOutcome::KeptLocal {
                    document,
                    path: conflict.destination_path().to_path_buf(),
                    local_text: engine.text(),
                })
            }
            ConflictChoice::ReloadDisk => {
                let Some(disk) = conflict.disk.clone() else {
                    return Err(ConflictError::NoExternalVersion);
                };
                if check_editable_text(&disk.text).is_err() {
                    return Err(ConflictError::NulCharacter);
                }
                self.pending.remove(&document);
                engine.load(&disk.text);
                self.baselines
                    .insert(document, disk.clone().into_baseline());
                Ok(ResolutionOutcome::Reloaded {
                    document,
                    path: disk.path.clone(),
                    disk,
                })
            }
        }
    }

    /// Save a document to its current path, rechecking the current disk
    /// version against the tracked baseline first. A changed, removed or
    /// unreadable file produces a retained conflict and performs no write.
    pub fn save_document(
        &mut self,
        document: DocumentId,
        store: &dyn FileStore,
        path: &Path,
        text: &str,
        format: FileFormat,
    ) -> Result<WriteResult, StorageError> {
        let expectation = match self.baselines.get(&document) {
            Some(baseline) if baseline.path == path => {
                WriteExpectation::Unchanged(baseline.clone())
            }
            Some(_) | None => WriteExpectation::Absent,
        };
        self.save_with_expectation(document, store, path, text, format, expectation)
    }

    /// Save a document with an explicit expectation, for example a Save As
    /// target captured when the chooser closed.
    pub fn save_with_expectation(
        &mut self,
        document: DocumentId,
        store: &dyn FileStore,
        path: &Path,
        text: &str,
        format: FileFormat,
        expectation: WriteExpectation,
    ) -> Result<WriteResult, StorageError> {
        let result = save_with_recheck(document, store, path, text, format, &expectation)?;
        match &result {
            WriteResult::Written(disk) => {
                self.baselines
                    .insert(document, disk.clone().into_baseline());
                self.pending.remove(&document);
            }
            WriteResult::Conflict(conflict) => {
                let _ = self.remember_conflict(conflict.clone());
            }
        }
        Ok(result)
    }

    /// Save a document to a Save As target that is not its current file,
    /// rechecking the target against `expectation` first.
    ///
    /// A blocked write is retained as a *Save As target* conflict: it can be
    /// compared, kept (dismissed) or cancelled, but never reloaded into the
    /// buffer, and it never replaces a pending conflict about the document's
    /// own file or that file's baseline.
    pub fn save_as_with_expectation(
        &mut self,
        document: DocumentId,
        store: &dyn FileStore,
        path: &Path,
        text: &str,
        format: FileFormat,
        expectation: WriteExpectation,
    ) -> Result<WriteResult, StorageError> {
        let result = save_with_recheck(document, store, path, text, format, &expectation)?;
        match &result {
            WriteResult::Written(disk) => self.note_saved(document, disk.clone()),
            WriteResult::Conflict(conflict) => {
                self.record_blocked_save(conflict.clone(), true);
            }
        }
        Ok(result)
    }

    /// Record a write that was blocked by a caller-side pre-write check (for
    /// example a custom codec written as exact bytes, which cannot go through
    /// the legacy `FileStore::save` format). A Save As target conflict never
    /// replaces the document's own pending conflict or baseline and refuses
    /// Reload; an own-file conflict follows the same merge rules as
    /// `save_with_expectation`.
    pub(crate) fn record_blocked_save(&mut self, conflict: Conflict, save_as_target: bool) {
        let document = conflict.document;
        if save_as_target {
            let own_file_pending =
                self.pending.contains_key(&document) && !self.save_as_targets.contains(&document);
            if !own_file_pending {
                self.pending.insert(document, conflict);
                self.save_as_targets.insert(document);
            }
        } else {
            let _ = self.remember_conflict(conflict);
        }
    }
}

// ---------------------------------------------------------------------------
// Pre-write disk recheck
// ---------------------------------------------------------------------------

/// Bounded read cap for Save As target capture and pre-write rechecks. An
/// existing target larger than this is represented by descriptor metadata
/// only (length, timestamps and device/inode identity) and is never read into
/// memory on the GTK thread.
pub const WRITE_EXPECTATION_MAX_BYTES: u64 = crate::wiring::performance::DEFAULT_LARGE_FILE_BYTES;

/// What the writer expects to be on disk immediately before writing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WriteExpectation {
    /// The target must not exist yet (a new Save As file).
    Absent,
    /// The target must still contain exactly this baseline.
    Unchanged(DiskBaseline),
    /// The target existed above the bounded capture limit. Only descriptor
    /// metadata (length, modification/change time and device/inode identity)
    /// was recorded; no content was read. The confirmed overwrite proceeds
    /// only while that descriptor metadata is unchanged.
    UnchangedLarge(FileStamp),
    /// The target existed with exactly these bytes, which the store cannot
    /// decode (for example a Windows-1254 file chosen as a Save As target).
    /// The confirmed overwrite proceeds only while the bytes are unchanged.
    ExactBytes(Vec<u8>),
    /// No precondition. Use only for an explicitly confirmed overwrite.
    Unconditional,
}

impl WriteExpectation {
    /// Capture the current target state with the default bounded read cap. A
    /// missing path yields `Absent`; an existing readable file up to the cap
    /// yields `Unchanged`; an undecodable file yields `ExactBytes`; a larger
    /// existing target yields `UnchangedLarge` from metadata only.
    pub fn capture(store: &dyn FileStore, path: &Path) -> Result<Self, StorageError> {
        Self::capture_with_limit(store, path, WRITE_EXPECTATION_MAX_BYTES)
    }

    /// Capture the current target state without reading more than `limit`
    /// bytes from an existing regular file. Files above the limit are stamped
    /// from their opened descriptor metadata only.
    pub fn capture_with_limit(
        store: &dyn FileStore,
        path: &Path,
        limit: u64,
    ) -> Result<Self, StorageError> {
        if store.is_local_filesystem() {
            let limit = limit.max(1);
            let stamp = match regular_file_stamp(path) {
                Ok(stamp) => stamp,
                Err(error) if disk_error(&error) == DiskCheck::Removed => return Ok(Self::Absent),
                Err(error) => return Err(error),
            };
            if stamp.len > limit {
                return Ok(Self::UnchangedLarge(stamp));
            }
            return match read_exact_bounded(path, limit) {
                Ok(BoundedRead::Bytes(bytes)) => Ok(expectation_from_bytes(path, bytes)),
                // Preserve the first observation. If the file grew during
                // capture, this stamp fails the subsequent pre-write check.
                Ok(BoundedRead::TooLarge(_)) => Ok(Self::UnchangedLarge(stamp)),
                Err(error) => Err(error),
            };
        }
        match store.load(path) {
            Ok(loaded) if check_editable_text(&loaded.text).is_ok() => {
                Ok(Self::Unchanged(DiskBaseline {
                    path: path.to_path_buf(),
                    text: SharedText::new(loaded.text),
                    format: loaded.format,
                }))
            }
            Ok(_) => match store.load_bytes(path) {
                Ok(bytes) => Ok(Self::ExactBytes(bytes)),
                Err(bytes_error) => match disk_error(&bytes_error) {
                    DiskCheck::Removed => Ok(Self::Absent),
                    _ => Err(StorageError::Io(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "the file contains a NUL character (U+0000) and cannot be decoded for an editable baseline",
                    ))),
                },
            },
            Err(error) => match disk_error(&error) {
                DiskCheck::Removed => Ok(Self::Absent),
                _ => match store.load_bytes(path) {
                    Ok(bytes) => Ok(Self::ExactBytes(bytes)),
                    Err(bytes_error) => match disk_error(&bytes_error) {
                        DiskCheck::Removed => Ok(Self::Absent),
                        _ => Err(error),
                    },
                },
            },
        }
    }
}

fn expectation_from_bytes(path: &Path, bytes: Vec<u8>) -> WriteExpectation {
    match LoadedText::from_bytes(&bytes) {
        Ok(loaded) if check_editable_text(&loaded.text).is_ok() => {
            WriteExpectation::Unchanged(DiskBaseline {
                path: path.to_path_buf(),
                text: SharedText::new(loaded.text),
                format: loaded.format,
            })
        }
        _ => WriteExpectation::ExactBytes(bytes),
    }
}

/// Result of a rechecked write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WriteResult {
    Written(DiskVersion),
    /// The write was blocked because the disk no longer matched the
    /// expectation. The returned conflict has the local text snapshot and the
    /// current external version; no bytes were written.
    Conflict(Conflict),
}

#[derive(Clone, Copy)]
struct WriteProbe<'a> {
    store: &'a dyn FileStore,
    byte_limit: u64,
}

impl WriteProbe<'_> {
    fn bytes(self, path: &Path) -> Result<BoundedRead, StorageError> {
        if self.store.is_local_filesystem() {
            read_exact_bounded(path, self.byte_limit)
        } else {
            self.store.load_bytes(path).map(BoundedRead::Bytes)
        }
    }
}

/// Recheck the target before a raw encoded write. The target is a real
/// local path and the descriptor read cannot grow beyond the configured cap.
pub(crate) fn check_local_expectation(
    document: DocumentId,
    path: &Path,
    text: &str,
    expectation: &WriteExpectation,
    byte_limit: u64,
) -> Result<(), Box<Conflict>> {
    check_expectation(
        document,
        path,
        text,
        expectation,
        WriteProbe {
            store: &rustpad_storage::files::LocalFiles,
            byte_limit: byte_limit.max(1),
        },
    )
}

fn check_expectation(
    document: DocumentId,
    path: &Path,
    text: &str,
    expectation: &WriteExpectation,
    probe: WriteProbe<'_>,
) -> Result<(), Box<Conflict>> {
    let blocked =
        |change: ExternalChange, disk: Option<DiskVersion>, disk_error: Option<String>| {
            Box::new(blocked_conflict(
                document, path, text, change, disk, disk_error,
            ))
        };
    let unreadable = |error: StorageError| {
        let (change, message) = match disk_error(&error) {
            DiskCheck::Removed => (ExternalChange::Removed, None),
            DiskCheck::Unreadable(message) => (ExternalChange::Unreadable, Some(message)),
            DiskCheck::Unchanged | DiskCheck::Changed(_) => {
                (ExternalChange::Unreadable, Some(error.to_string()))
            }
        };
        blocked(change, None, message)
    };
    let changed_disk = |loaded: LoadedText| -> (Option<DiskVersion>, Option<String>) {
        match check_editable_text(&loaded.text) {
            Ok(()) => (Some(DiskVersion::from_loaded(path, loaded)), None),
            Err(error) => (
                None,
                Some(format!(
                    "the file changed on disk and cannot be shown in the editable editor: {error}"
                )),
            ),
        }
    };
    let oversized = |observed, limit| {
        blocked(
            ExternalChange::Modified,
            None,
            Some(format!(
                "the file changed on disk and is now {observed} bytes, above the {limit}-byte bounded recheck limit; the write was blocked without reading it"
            )),
        )
    };
    let changed = |result: Result<LoadedText, StorageError>| {
        let (disk, error) = match result {
            Ok(loaded) => changed_disk(loaded),
            Err(error) => (
                None,
                Some(format!(
                    "the file changed on disk and cannot be decoded: {error}"
                )),
            ),
        };
        blocked(ExternalChange::Modified, disk, error)
    };
    match expectation {
        WriteExpectation::Unconditional => Ok(()),
        WriteExpectation::Unchanged(baseline) => {
            let expected = DiskBaseline {
                path: path.to_path_buf(),
                text: baseline.text.clone(),
                format: baseline.format,
            };
            let read = if probe.store.is_local_filesystem() {
                let expected_bytes = baseline.format.encoding.encode(baseline.text.as_str());
                let limit = (expected_bytes.len() as u64).max(probe.byte_limit);
                match read_exact_bounded(path, limit) {
                    Ok(BoundedRead::TooLarge(observed)) => return Err(oversized(observed, limit)),
                    Ok(BoundedRead::Bytes(bytes)) if bytes == expected_bytes => return Ok(()),
                    Ok(BoundedRead::Bytes(bytes)) => LoadedText::from_bytes(&bytes),
                    Err(error) => return Err(unreadable(error)),
                }
            } else {
                probe.store.load(path)
            };
            match read {
                Ok(loaded) if expected.matches_loaded(&loaded) => Ok(()),
                Ok(loaded) => Err(changed(Ok(loaded))),
                Err(error) => Err(unreadable(error)),
            }
        }
        WriteExpectation::UnchangedLarge(stamp) => match regular_file_stamp(path) {
            Ok(actual) if actual == *stamp => Ok(()),
            Ok(actual) => Err(blocked(
                ExternalChange::Modified,
                None,
                Some(format!(
                    "the overwrite destination changed on disk (was {} bytes; now {} bytes, file metadata differs)",
                    stamp.len, actual.len
                )),
            )),
            Err(error) => Err(unreadable(error)),
        },
        WriteExpectation::ExactBytes(expected) => {
            let probe = WriteProbe {
                byte_limit: (expected.len() as u64).max(probe.byte_limit),
                ..probe
            };
            match probe.bytes(path) {
                Ok(BoundedRead::TooLarge(observed)) => Err(oversized(observed, probe.byte_limit)),
                Ok(BoundedRead::Bytes(current)) if current == *expected => Ok(()),
                Ok(BoundedRead::Bytes(current)) => {
                    let decoded = if probe.store.is_local_filesystem() {
                        LoadedText::from_bytes(&current)
                    } else {
                        probe.store.load(path)
                    };
                    Err(changed(decoded))
                }
                Err(error) => Err(unreadable(error)),
            }
        }
        WriteExpectation::Absent => {
            let loaded = if probe.store.is_local_filesystem() {
                match probe.bytes(path) {
                    Ok(BoundedRead::TooLarge(observed)) => {
                        return Err(oversized(observed, probe.byte_limit));
                    }
                    Ok(BoundedRead::Bytes(bytes)) => {
                        return match LoadedText::from_bytes(&bytes) {
                            Ok(data) => Err(changed(Ok(data))),
                            Err(error) => Err(unreadable(error)),
                        };
                    }
                    Err(error) => Err(error),
                }
            } else {
                probe.store.load(path)
            };
            match loaded {
                Err(error) if disk_error(&error) == DiskCheck::Removed => Ok(()),
                Ok(data) => Err(changed(Ok(data))),
                Err(error) => Err(unreadable(error)),
            }
        }
    }
}

/// Re-read the target and only write when the expectation still holds.
///
/// The encoding is preserved from `format`; the line-ending metadata is
/// detected from `text`, matching `FileState::save_as`. On any failure the
/// store's own atomic-write contract leaves the existing file intact.
pub fn save_with_recheck(
    document: DocumentId,
    store: &dyn FileStore,
    path: &Path,
    text: &str,
    format: FileFormat,
    expectation: &WriteExpectation,
) -> Result<WriteResult, StorageError> {
    if let Err(conflict) = check_expectation(
        document,
        path,
        text,
        expectation,
        WriteProbe {
            store,
            byte_limit: WRITE_EXPECTATION_MAX_BYTES,
        },
    ) {
        return Ok(WriteResult::Conflict(*conflict));
    }

    let write_format = FileFormat {
        encoding: format.encoding,
        line_ending: LineEnding::detect(text),
    };
    store.save(path, text, write_format)?;
    Ok(WriteResult::Written(DiskVersion {
        path: path.to_path_buf(),
        text: text.to_owned(),
        format: write_format,
    }))
}

pub(crate) fn blocked_conflict(
    document: DocumentId,
    path: &Path,
    text: &str,
    change: ExternalChange,
    disk: Option<DiskVersion>,
    disk_error: Option<String>,
) -> Conflict {
    Conflict {
        document,
        path: path.to_path_buf(),
        change,
        local: text.to_owned(),
        disk,
        disk_error,
        above_viewer_limit: false,
        dirty: true,
    }
}

#[cfg(test)]
mod tests;
