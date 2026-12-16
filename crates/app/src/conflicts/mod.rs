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

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use rustpad_contracts::DocumentId;
use rustpad_editor::EditorEngine;
use rustpad_storage::watch::{ChangeKind, FileWatcher, WatchEvent};
use rustpad_storage::{FileFormat, FileStore, LineEnding, LoadedText, StorageError};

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
        ConflictComparison {
            document: self.document,
            path: self.destination_path().to_path_buf(),
            local: self.local.clone(),
            rows: compare_texts(&self.local, external.as_deref()),
            external,
        }
    }

    /// Compare the *current* buffer contents with the retained external
    /// version. Never mutates the engine or disk.
    pub fn compare(&self, engine: &dyn EditorEngine) -> ConflictComparison {
        let local = engine.text();
        let external = self.disk.as_ref().map(|disk| disk.text.clone());
        ConflictComparison {
            document: self.document,
            path: self.destination_path().to_path_buf(),
            local: local.clone(),
            rows: compare_texts(&local, external.as_deref()),
            external,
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

/// Side-by-side line comparison of local and external text. When the external
/// version is absent (deleted/unreadable), every local line is shown as local.
pub fn compare_texts(local: &str, external: Option<&str>) -> Vec<DiffLine> {
    let local_lines: Vec<&str> = local.lines().collect();
    let Some(external) = external else {
        return local_lines
            .into_iter()
            .map(|line| DiffLine::Local(line.to_owned()))
            .collect();
    };
    let external_lines: Vec<&str> = external.lines().collect();
    if local_lines.is_empty() && external_lines.is_empty() {
        return Vec::new();
    }
    if local_lines.len().saturating_mul(external_lines.len()) > 4_000_000 {
        return local_lines
            .into_iter()
            .map(|line| DiffLine::Local(line.to_owned()))
            .chain(
                external_lines
                    .into_iter()
                    .map(|line| DiffLine::External(line.to_owned())),
            )
            .collect();
    }

    let n = local_lines.len();
    let m = external_lines.len();
    let mut lcs = vec![vec![0usize; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i][j] = if local_lines[i] == external_lines[j] {
                lcs[i + 1][j + 1] + 1
            } else {
                lcs[i + 1][j].max(lcs[i][j + 1])
            };
        }
    }

    let mut rows = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if local_lines[i] == external_lines[j] {
            rows.push(DiffLine::Both(local_lines[i].to_owned()));
            i += 1;
            j += 1;
        } else if lcs[i + 1][j] >= lcs[i][j + 1] {
            rows.push(DiffLine::Local(local_lines[i].to_owned()));
            i += 1;
        } else {
            rows.push(DiffLine::External(external_lines[j].to_owned()));
            j += 1;
        }
    }
    while i < n {
        rows.push(DiffLine::Local(local_lines[i].to_owned()));
        i += 1;
    }
    while j < m {
        rows.push(DiffLine::External(external_lines[j].to_owned()));
        j += 1;
    }
    rows
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictComparison {
    pub document: DocumentId,
    pub path: PathBuf,
    pub local: String,
    pub external: Option<String>,
    pub rows: Vec<DiffLine>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConflictError {
    /// No retained conflict for this document.
    UnknownDocument,
    /// Reload was requested for a deleted/unreadable external version.
    NoExternalVersion,
}

impl fmt::Display for ConflictError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownDocument => f.write_str("no pending file conflict for this document"),
            Self::NoExternalVersion => f.write_str("no readable external version to reload"),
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
        self.pending.remove(&document)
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

    /// Record the disk state produced by a successful self-save.
    pub fn note_saved(&mut self, document: DocumentId, disk: DiskVersion) {
        self.baselines.insert(document, disk.into_baseline());
        self.pending.remove(&document);
    }

    fn remember_conflict(&mut self, mut conflict: Conflict) -> Conflict {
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
        let change = ExternalChange::from_watch_event(event);
        let disk_path = match &change {
            ExternalChange::Renamed { to } => to.clone(),
            _ => path.to_path_buf(),
        };
        let (disk, disk_error) = if matches!(&change, ExternalChange::Removed) {
            (None, None)
        } else {
            match store.load(&disk_path) {
                Ok(loaded) => (Some(DiskVersion::from_loaded(&disk_path, loaded)), None),
                Err(error) => match disk_error(&error) {
                    DiskCheck::Removed => (None, None),
                    DiskCheck::Unreadable(message) => (None, Some(message)),
                    DiskCheck::Unchanged | DiskCheck::Changed(_) => (None, None),
                },
            }
        };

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
        let event = watcher.poll()?;
        Some(self.on_watch_event(document, path, engine, dirty, store, &event))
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
        match choice {
            ConflictChoice::Compare => Ok(ResolutionOutcome::Compared(conflict.compare(engine))),
            ConflictChoice::Cancel => Ok(ResolutionOutcome::Cancelled {
                document,
                path: conflict.path.clone(),
            }),
            ConflictChoice::KeepLocal => {
                self.pending.remove(&document);
                match &conflict.disk {
                    Some(disk) => {
                        self.baselines
                            .insert(document, disk.clone().into_baseline());
                    }
                    None if matches!(&conflict.change, ExternalChange::Removed) => {
                        // The file is gone; a deliberate later save recreates it.
                        self.baselines.remove(&document);
                    }
                    None => {}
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
                let conflict = self.remember_conflict(conflict.clone());
                let _ = conflict;
            }
        }
        Ok(result)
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
    /// No precondition. Use only for an explicitly confirmed overwrite.
    Unconditional,
}

impl WriteExpectation {
    /// Capture the current target state. A missing path yields `Absent`;
    /// an existing readable file yields `Unchanged`.
    pub fn capture(store: &dyn FileStore, path: &Path) -> Result<Self, StorageError> {
        match store.load(path) {
            Ok(loaded) => Ok(Self::Unchanged(DiskBaseline {
                path: path.to_path_buf(),
                text: loaded.text,
                format: loaded.format,
            })),
            Err(error) => match disk_error(&error) {
                DiskCheck::Removed => Ok(Self::Absent),
                _ => Err(error),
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
    match expectation {
        WriteExpectation::Unconditional => {}
        WriteExpectation::Unchanged(baseline) => {
            let expected = DiskBaseline {
                path: path.to_path_buf(),
                text: baseline.text.clone(),
                format: baseline.format,
            };
            match recheck_disk(store, &expected) {
                DiskCheck::Unchanged => {}
                DiskCheck::Changed(disk) => {
                    return Ok(WriteResult::Conflict(blocked_conflict(
                        document,
                        path,
                        text,
                        ExternalChange::Modified,
                        Some(disk),
                        None,
                    )));
                }
                DiskCheck::Removed => {
                    return Ok(WriteResult::Conflict(blocked_conflict(
                        document,
                        path,
                        text,
                        ExternalChange::Removed,
                        None,
                        None,
                    )));
                }
                DiskCheck::Unreadable(message) => {
                    return Ok(WriteResult::Conflict(blocked_conflict(
                        document,
                        path,
                        text,
                        ExternalChange::Unreadable,
                        None,
                        Some(message),
                    )));
                }
            }
        }
        WriteExpectation::Absent => match store.load(path) {
            Err(error) if matches!(&error, StorageError::Io(io) if io.kind() == io::ErrorKind::NotFound) =>
                {}
            Ok(loaded) => {
                return Ok(WriteResult::Conflict(blocked_conflict(
                    document,
                    path,
                    text,
                    ExternalChange::Modified,
                    Some(DiskVersion::from_loaded(path, loaded)),
                    None,
                )));
            }
            Err(error) => {
                return Ok(WriteResult::Conflict(blocked_conflict(
                    document,
                    path,
                    text,
                    ExternalChange::Unreadable,
                    None,
                    Some(error.to_string()),
                )));
            }
        },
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

fn blocked_conflict(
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
