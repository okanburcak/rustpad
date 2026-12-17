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
use rustpad_storage::codec::{DecodedText, Encoding as CodecEncoding};
use rustpad_storage::watch::{ChangeKind, FileWatcher, WatchEvent};
use rustpad_storage::{FileFormat, FileStore, LineEnding, LoadedText, StorageError};
use rustpad_tools::diff::{self, ChangeKind as DiffChangeKind, Diff, DiffOptions};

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
        Ok(Self::from_loaded(path, loaded))
    }

    pub fn into_baseline(self) -> DiskBaseline {
        DiskBaseline {
            path: self.path,
            text: self.text,
            format: self.format,
        }
    }
}

/// The disk version a caller last observed for a path. Used to recheck the
/// current file immediately before writing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiskBaseline {
    pub path: PathBuf,
    pub text: String,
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
        loaded.text == self.text && loaded.format == self.format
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
}

/// Read `path` for a watcher/conflict check. When the tab has an explicit
/// codec encoding, decode the exact bytes with that codec instead of letting
/// the store guess BOM/UTF-8.
fn load_disk_version(
    store: &dyn FileStore,
    path: &Path,
    encoding: Option<CodecEncoding>,
) -> Result<DiskVersion, DiskReadFailure> {
    let Some(encoding) = encoding else {
        return load_disk_version_auto(store, path);
    };
    match store.load_bytes(path) {
        Ok(bytes) => match DecodedText::decode_explicit(&bytes, encoding) {
            Ok(decoded) => {
                let format = crate::encoding::legacy_format_for(encoding, &decoded.text);
                Ok(DiskVersion {
                    path: path.to_path_buf(),
                    text: decoded.text,
                    format,
                })
            }
            Err(error) => Err(DiskReadFailure::Unreadable(error.to_string())),
        },
        Err(StorageError::Io(io_error)) if io_error.kind() == io::ErrorKind::Unsupported => {
            // In-memory or older stores may not expose raw bytes; fall back to
            // their decoded load, which can still handle BOM/UTF-8 documents.
            load_disk_version_auto(store, path)
        }
        Err(error) => match disk_error(&error) {
            DiskCheck::Removed => Err(DiskReadFailure::Removed),
            DiskCheck::Unreadable(message) => Err(DiskReadFailure::Unreadable(message)),
            DiskCheck::Unchanged | DiskCheck::Changed(_) => {
                Err(DiskReadFailure::Unreadable(error.to_string()))
            }
        },
    }
}

fn load_disk_version_auto(
    store: &dyn FileStore,
    path: &Path,
) -> Result<DiskVersion, DiskReadFailure> {
    match store.load(path) {
        Ok(loaded) => Ok(DiskVersion::from_loaded(path, loaded)),
        Err(error) => match disk_error(&error) {
            DiskCheck::Removed => Err(DiskReadFailure::Removed),
            DiskCheck::Unreadable(message) => Err(DiskReadFailure::Unreadable(message)),
            DiskCheck::Unchanged | DiskCheck::Changed(_) => {
                Err(DiskReadFailure::Unreadable(error.to_string()))
            }
        },
    }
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
    /// Whether the local tab had unsaved edits when the change arrived.
    pub dirty: bool,
}

impl Conflict {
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
}

impl fmt::Display for ConflictError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownDocument => f.write_str("no pending file conflict for this document"),
            Self::NoExternalVersion => f.write_str("no readable external version to reload"),
            Self::SaveAsTarget => f.write_str(
                "the Save As target is not this document's file; choose Save As again to replace it",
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
}

pub(crate) struct WatchDocument<'a> {
    pub id: DocumentId,
    pub path: &'a Path,
    pub engine: &'a dyn EditorEngine,
    pub dirty: bool,
    pub encoding: Option<CodecEncoding>,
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

    /// Record the disk state produced by a successful self-save.
    pub fn note_saved(&mut self, document: DocumentId, disk: DiskVersion) {
        self.baselines.insert(document, disk.into_baseline());
        self.pending.remove(&document);
        self.save_as_targets.remove(&document);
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
        let WatchDocument {
            id: document,
            path,
            engine,
            dirty,
            encoding,
        } = document;
        let change = ExternalChange::from_watch_event(event);
        let disk_path = match &change {
            ExternalChange::Renamed { to } => to.clone(),
            _ => path.to_path_buf(),
        };
        let (disk, disk_error) = if matches!(&change, ExternalChange::Removed) {
            (None, None)
        } else {
            match load_disk_version(store, &disk_path, encoding) {
                Ok(disk) => (Some(disk), None),
                Err(DiskReadFailure::Removed) => (None, None),
                Err(DiskReadFailure::Unreadable(message)) => (None, Some(message)),
            }
        };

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
        };
        self.poll_document_with_encoding(document, store, watcher)
    }

    /// Poll a document's shared watcher and decode with the tab's explicit
    /// codec encoding when present.
    pub(crate) fn poll_document_with_encoding(
        &mut self,
        document: WatchDocument<'_>,
        store: &dyn FileStore,
        watcher: &FileWatcher,
    ) -> Option<ChangeOutcome> {
        let event = watcher.poll()?;
        Some(self.on_watch_event_with_encoding(document, store, &event))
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

/// What the writer expects to be on disk immediately before writing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WriteExpectation {
    /// The target must not exist yet (a new Save As file).
    Absent,
    /// The target must still contain exactly this baseline.
    Unchanged(DiskBaseline),
    /// The target existed with exactly these bytes, which the store cannot
    /// decode (for example a Windows-1254 file chosen as a Save As target).
    /// The confirmed overwrite proceeds only while the bytes are unchanged.
    ExactBytes(Vec<u8>),
    /// No precondition. Use only for an explicitly confirmed overwrite.
    Unconditional,
}

impl WriteExpectation {
    /// Capture the current target state. A missing path yields `Absent`;
    /// an existing readable file yields `Unchanged`; an existing file the
    /// store cannot decode yields its exact bytes (`ExactBytes`) when the
    /// store can read raw bytes.
    pub fn capture(store: &dyn FileStore, path: &Path) -> Result<Self, StorageError> {
        match store.load(path) {
            Ok(loaded) => Ok(Self::Unchanged(DiskBaseline {
                path: path.to_path_buf(),
                text: loaded.text,
                format: loaded.format,
            })),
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

/// Result of a rechecked write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WriteResult {
    Written(DiskVersion),
    /// The write was blocked because the disk no longer matched the
    /// expectation. The returned conflict has the local text snapshot and the
    /// current external version; no bytes were written.
    Conflict(Conflict),
}

/// How an [`WriteExpectation::Absent`] precondition checks that the target is
/// still missing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AbsentProbe {
    /// Probe through decoded `load_text` (store-backed writes).
    Decoded,
    /// Probe through `read_bytes` first (raw custom-codec writes that bypass
    /// the `FileStore` for writing and must still see physical files).
    RawBytes,
}

/// Re-read `path` and check `expectation` without writing anything.
///
/// `read_bytes` supplies the exact-byte probe (`FileStore::load_bytes` for
/// store-backed writes, `rustpad_storage::files::read_exact` for raw custom
/// codec writes that bypass the FileStore abstraction). `load_text` supplies
/// decoded versions for conflict details and the `Unchanged` baseline check.
///
/// Returns the blocking [`Conflict`] when the precondition fails, or `Ok(())`
/// when the caller may proceed with its write.
pub(crate) fn check_expectation<RB, LT>(
    document: DocumentId,
    path: &Path,
    text: &str,
    expectation: &WriteExpectation,
    read_bytes: RB,
    load_text: LT,
    absent_probe: AbsentProbe,
) -> Result<(), Box<Conflict>>
where
    RB: Fn(&Path) -> Result<Vec<u8>, StorageError>,
    LT: Fn(&Path) -> Result<LoadedText, StorageError>,
{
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
    match expectation {
        WriteExpectation::Unconditional => Ok(()),
        WriteExpectation::Unchanged(baseline) => {
            let expected = DiskBaseline {
                path: path.to_path_buf(),
                text: baseline.text.clone(),
                format: baseline.format,
            };
            match load_text(path) {
                Ok(loaded) if expected.matches_loaded(&loaded) => Ok(()),
                Ok(loaded) => Err(blocked(
                    ExternalChange::Modified,
                    Some(DiskVersion::from_loaded(path, loaded)),
                    None,
                )),
                Err(error) => Err(unreadable(error)),
            }
        }
        WriteExpectation::ExactBytes(expected) => match read_bytes(path) {
            Ok(current) if current == *expected => Ok(()),
            Ok(_) => {
                // Show the new external version when it can be decoded;
                // otherwise report it as changed but undecodable.
                let (disk, disk_error) = match load_text(path) {
                    Ok(loaded) => (Some(DiskVersion::from_loaded(path, loaded)), None),
                    Err(error) => (
                        None,
                        Some(format!(
                            "the file changed on disk and cannot be decoded: {error}"
                        )),
                    ),
                };
                Err(blocked(ExternalChange::Modified, disk, disk_error))
            }
            Err(error) => Err(unreadable(error)),
        },
        WriteExpectation::Absent => match absent_probe {
            AbsentProbe::Decoded => match load_text(path) {
                Err(error) if disk_error(&error) == DiskCheck::Removed => Ok(()),
                Ok(loaded) => Err(blocked(
                    ExternalChange::Modified,
                    Some(DiskVersion::from_loaded(path, loaded)),
                    None,
                )),
                Err(error) => Err(blocked(
                    ExternalChange::Unreadable,
                    None,
                    Some(error.to_string()),
                )),
            },
            AbsentProbe::RawBytes => match read_bytes(path) {
                Ok(_) => match load_text(path) {
                    Ok(loaded) => Err(blocked(
                        ExternalChange::Modified,
                        Some(DiskVersion::from_loaded(path, loaded)),
                        None,
                    )),
                    Err(error) => Err(blocked(
                        ExternalChange::Unreadable,
                        None,
                        Some(error.to_string()),
                    )),
                },
                Err(error) => match disk_error(&error) {
                    DiskCheck::Removed => Ok(()),
                    DiskCheck::Unreadable(message) => {
                        Err(blocked(ExternalChange::Unreadable, None, Some(message)))
                    }
                    DiskCheck::Unchanged | DiskCheck::Changed(_) => Err(blocked(
                        ExternalChange::Unreadable,
                        None,
                        Some(error.to_string()),
                    )),
                },
            },
        },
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
        |path| store.load_bytes(path),
        |path| store.load(path),
        AbsentProbe::Decoded,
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
        dirty: true,
    }
}

#[cfg(test)]
mod tests;
