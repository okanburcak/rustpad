//! Read-only folder replacement preview (T047).
//!
//! [`build_preview`] reads each candidate file once, decodes it with the
//! storage encoding rules (`LoadedText::from_bytes`: BOM detection, UTF-8 or
//! UTF-16 with BOM, original line endings) and plans every replacement before
//! anything is written. The preview:
//!
//! * lists before/after line [`Hunk`]s, per-file replacement counts and a
//!   [`TargetFingerprint`] (length, FNV-1a 64 content hash and modification
//!   time) taken from the exact bytes the plan was built from;
//! * excludes files open with unsaved changes, files open in a clean tab whose
//!   buffer no longer equals the disk text, unsupported encodings, binary text,
//!   oversized and unreadable files, each with an [`ExclusionReason`];
//! * omits files without an effective change (no match, or every match would
//!   be replaced by identical text) into [`ReplacePreview::unchanged`];
//! * keeps every eligible file selectable. Selection is the only mutable
//!   state; totals are always recomputed from the selected files.
//!
//! The module never opens a file for writing, creating or renaming. Applying
//! the plan belongs to the folder write step, which must recheck each selected
//! file with [`PreviewFile::is_current`] (and the open buffer version) first.
//! Cancelling a preview ([`ReplacePreview::cancel`]) or cancelling the build
//! through [`Cancellation`] simply drops the plan, so every target byte stays
//! unchanged.
//!
//! Files are identified by their full path. `label` is for display only.
//! Paths are deduplicated by canonical path and sorted.

mod hunks;

#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use rustpad_contracts::Version;
use rustpad_search::walk::DEFAULT_MAX_FILE_SIZE;
use rustpad_search::{literal, regex, Cancellation, SearchError, SearchQuery};
use rustpad_storage::{FileFormat, LoadedText, StorageError};

pub use hunks::{apply_edits, build_hunks, count_line_breaks, Hunk, PlannedEdit};

/// FNV-1a 64-bit hash of `bytes`. Not cryptographic; it detects edits made
/// between preview and apply together with length and modification time.
pub fn content_hash(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Identity of the exact on-disk bytes a plan was built from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TargetFingerprint {
    pub len: u64,
    pub hash: u64,
    pub modified: Option<SystemTime>,
}

impl TargetFingerprint {
    pub fn of_bytes(bytes: &[u8], modified: Option<SystemTime>) -> Self {
        Self {
            len: bytes.len() as u64,
            hash: content_hash(bytes),
            modified,
        }
    }

    /// Read `path` (read-only) and fingerprint its current bytes.
    pub fn read(path: &Path) -> io::Result<Self> {
        read_target(path, None)
            .map(|(fingerprint, _)| fingerprint)
            .map_err(ReadFailure::into_io)
    }

    /// Same length and content hash, ignoring modification time.
    pub fn same_content(&self, other: &Self) -> bool {
        self.len == other.len && self.hash == other.hash
    }
}

/// An open tab whose file may be a replacement target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenBuffer {
    pub path: PathBuf,
    pub version: Version,
    /// The buffer has edits that are not saved to disk.
    pub dirty: bool,
    /// Buffer text snapshot (no BOM, original line endings).
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExclusionReason {
    /// The file is open with unsaved edits.
    UnsavedChanges {
        version: Version,
    },
    /// The file is open in a clean tab, but the disk text differs from it.
    ChangedOnDisk {
        version: Version,
    },
    /// The bytes are not valid for the detected storage encoding.
    UnsupportedEncoding(String),
    /// The decoded text contains NUL characters.
    Binary,
    TooLarge {
        len: u64,
        limit: u64,
    },
    /// The pattern exceeded its work limit on this file.
    WorkLimit,
    Unreadable(String),
}

impl fmt::Display for ExclusionReason {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsavedChanges { .. } => out.write_str("Open with unsaved changes"),
            Self::ChangedOnDisk { .. } => out.write_str("Changed on disk since it was opened"),
            Self::UnsupportedEncoding(detail) => write!(out, "Unsupported encoding: {detail}"),
            Self::Binary => out.write_str("Binary file"),
            Self::TooLarge { len, limit } => {
                write!(out, "File too large ({len} bytes, limit {limit})")
            }
            Self::WorkLimit => out.write_str("Regular expression exceeded its work limit"),
            Self::Unreadable(detail) => write!(out, "Cannot read file: {detail}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExcludedFile {
    pub path: PathBuf,
    pub reason: ExclusionReason,
}

/// What to preview.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviewRequest {
    pub query: SearchQuery,
    /// Literal text for literal queries; `regex::expand_replacement` syntax
    /// for regular expressions.
    pub replacement: String,
    /// Candidate files, usually from `walk`. Duplicates are removed.
    pub files: Vec<PathBuf>,
    /// Labels are made relative to this folder when possible.
    pub root: Option<PathBuf>,
    /// Larger files are excluded. `None` disables the bound.
    pub max_file_size: Option<u64>,
}

impl PreviewRequest {
    pub fn new(query: SearchQuery, replacement: impl Into<String>, files: Vec<PathBuf>) -> Self {
        Self {
            query,
            replacement: replacement.into(),
            files,
            root: None,
            max_file_size: Some(DEFAULT_MAX_FILE_SIZE),
        }
    }

    pub fn with_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.root = Some(root.into());
        self
    }

    pub fn with_max_file_size(mut self, limit: Option<u64>) -> Self {
        self.max_file_size = limit;
        self
    }
}

/// One selectable file in the preview.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviewFile {
    path: PathBuf,
    label: String,
    fingerprint: TargetFingerprint,
    format: FileFormat,
    open_version: Option<Version>,
    edits: Vec<PlannedEdit>,
    hunks: Vec<Hunk>,
    selected: bool,
}

impl PreviewFile {
    /// Full path; the identifier of this row.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Display label only; never use it as an identifier.
    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn fingerprint(&self) -> TargetFingerprint {
        self.fingerprint
    }

    /// Encoding and line endings to preserve when writing.
    pub fn format(&self) -> FileFormat {
        self.format
    }

    /// Version of the clean open tab for this file, if any.
    pub fn open_version(&self) -> Option<Version> {
        self.open_version
    }

    pub fn edits(&self) -> &[PlannedEdit] {
        &self.edits
    }

    pub fn hunks(&self) -> &[Hunk] {
        &self.hunks
    }

    pub fn replacement_count(&self) -> usize {
        self.edits.len()
    }

    pub fn is_selected(&self) -> bool {
        self.selected
    }

    /// Re-read the file (read-only) and check that its bytes and modification
    /// time still match the fingerprint the plan was built from.
    pub fn is_current(&self) -> io::Result<bool> {
        Ok(TargetFingerprint::read(&self.path)? == self.fingerprint)
    }

    /// The full proposed text (no BOM) for this file given its raw bytes.
    /// Returns `None` if `bytes` are not the bytes the plan was built from.
    pub fn proposed_text(&self, bytes: &[u8]) -> Option<String> {
        if !TargetFingerprint::of_bytes(bytes, None).same_content(&self.fingerprint) {
            return None;
        }
        let loaded = LoadedText::from_bytes(bytes).ok()?;
        Some(apply_edits(&loaded.text, &self.edits))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PreviewTotals {
    pub files: usize,
    pub hunks: usize,
    pub replacements: usize,
}

impl PreviewTotals {
    fn add(&mut self, file: &PreviewFile) {
        self.files += 1;
        self.hunks += file.hunks.len();
        self.replacements += file.edits.len();
    }
}

/// A read-only replacement plan for a set of files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplacePreview {
    query: SearchQuery,
    replacement: String,
    files: Vec<PreviewFile>,
    excluded: Vec<ExcludedFile>,
    unchanged: Vec<PathBuf>,
}

impl ReplacePreview {
    pub fn query(&self) -> &SearchQuery {
        &self.query
    }

    pub fn replacement(&self) -> &str {
        &self.replacement
    }

    /// Eligible files with at least one effective replacement, sorted by path.
    pub fn files(&self) -> &[PreviewFile] {
        &self.files
    }

    pub fn file(&self, path: &Path) -> Option<&PreviewFile> {
        self.files.iter().find(|file| file.path == path)
    }

    pub fn excluded(&self) -> &[ExcludedFile] {
        &self.excluded
    }

    /// Readable candidates without an effective change.
    pub fn unchanged(&self) -> &[PathBuf] {
        &self.unchanged
    }

    pub fn selected_files(&self) -> impl Iterator<Item = &PreviewFile> + '_ {
        self.files.iter().filter(|file| file.selected)
    }

    /// Select or deselect a file by full path. Returns `false` when the path
    /// is not an eligible preview file (excluded, unchanged or unknown).
    pub fn set_selected(&mut self, path: &Path, selected: bool) -> bool {
        match self.files.iter_mut().find(|file| file.path == path) {
            Some(file) => {
                file.selected = selected;
                true
            }
            None => false,
        }
    }

    /// Flip the selection of one file. Returns the new state.
    pub fn toggle(&mut self, path: &Path) -> Option<bool> {
        let file = self.files.iter_mut().find(|file| file.path == path)?;
        file.selected = !file.selected;
        Some(file.selected)
    }

    pub fn select_all(&mut self, selected: bool) {
        for file in &mut self.files {
            file.selected = selected;
        }
    }

    /// Totals over the selected files.
    pub fn totals(&self) -> PreviewTotals {
        let mut totals = PreviewTotals::default();
        self.selected_files().for_each(|file| totals.add(file));
        totals
    }

    /// Totals over every eligible file, selected or not.
    pub fn available_totals(&self) -> PreviewTotals {
        let mut totals = PreviewTotals::default();
        self.files.iter().for_each(|file| totals.add(file));
        totals
    }

    /// Discard the preview. No file is touched.
    pub fn cancel(self) {}
}

fn path_key(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn label_for(path: &Path, root: Option<&Path>) -> String {
    root.and_then(|root| path.strip_prefix(root).ok())
        .filter(|relative| !relative.as_os_str().is_empty())
        .unwrap_or(path)
        .display()
        .to_string()
}

enum ReadFailure {
    Io(io::Error),
    TooLarge { len: u64, limit: u64 },
}

fn read_target(
    path: &Path,
    limit: Option<u64>,
) -> Result<(TargetFingerprint, Vec<u8>), ReadFailure> {
    let metadata = fs::metadata(path).map_err(ReadFailure::Io)?;
    if !metadata.is_file() {
        return Err(ReadFailure::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        )));
    }
    if let Some(limit) = limit {
        if metadata.len() > limit {
            return Err(ReadFailure::TooLarge {
                len: metadata.len(),
                limit,
            });
        }
    }
    let bytes = fs::read(path).map_err(ReadFailure::Io)?;
    Ok((
        TargetFingerprint::of_bytes(&bytes, metadata.modified().ok()),
        bytes,
    ))
}

impl ReadFailure {
    fn into_io(self) -> io::Error {
        match self {
            ReadFailure::Io(error) => error,
            ReadFailure::TooLarge { len, limit } => io::Error::new(
                io::ErrorKind::InvalidData,
                format!("file too large ({len} bytes, limit {limit})"),
            ),
        }
    }
}

fn plan_edits(
    text: &str,
    request: &PreviewRequest,
    compiled: Option<&regex::CompiledRegex>,
    cancel: &Cancellation,
) -> Result<Vec<PlannedEdit>, SearchError> {
    let scope = 0..text.len();
    let edits: Vec<PlannedEdit> = match compiled {
        Some(pattern) => pattern
            .find_all(text, scope, cancel)?
            .iter()
            .map(|matched| {
                Ok(PlannedEdit {
                    range: matched.range.clone(),
                    replacement: regex::expand_replacement(text, matched, &request.replacement)?,
                })
            })
            .collect::<Result<_, SearchError>>()?,
        None => literal::find_all(text, &request.query, scope, cancel)?
            .into_iter()
            .map(|range| PlannedEdit {
                range,
                replacement: request.replacement.clone(),
            })
            .collect(),
    };
    // A replacement identical to the matched text would rewrite the file for
    // nothing, so it is not part of the plan.
    Ok(edits
        .into_iter()
        .filter(|edit| text[edit.range.clone()] != *edit.replacement)
        .collect())
}

/// Build a read-only replacement preview. Errors are query-level
/// (`InvalidQuery`, `InvalidReplacement`) or `Cancelled`; per-file problems
/// become exclusions.
pub fn build_preview(
    request: &PreviewRequest,
    open: &[OpenBuffer],
    cancel: &Cancellation,
) -> Result<ReplacePreview, SearchError> {
    cancel.check()?;
    if request.query.text.is_empty() {
        return Err(SearchError::InvalidQuery("Search text is empty".into()));
    }
    let compiled = if request.query.regex {
        Some(regex::CompiledRegex::compile(&request.query)?)
    } else {
        None
    };
    let open: Vec<(PathBuf, &OpenBuffer)> = open
        .iter()
        .map(|buffer| (path_key(&buffer.path), buffer))
        .collect();

    let mut candidates = request.files.clone();
    candidates.sort();
    candidates.dedup();
    let mut seen = BTreeSet::new();

    let mut preview = ReplacePreview {
        query: request.query.clone(),
        replacement: request.replacement.clone(),
        files: Vec::new(),
        excluded: Vec::new(),
        unchanged: Vec::new(),
    };

    for path in candidates {
        cancel.check()?;
        let key = path_key(&path);
        if !seen.insert(key.clone()) {
            continue;
        }
        let mut exclude = |reason| {
            preview.excluded.push(ExcludedFile {
                path: path.clone(),
                reason,
            })
        };
        let buffer = open
            .iter()
            .find(|(open_key, _)| *open_key == key)
            .map(|(_, buffer)| *buffer);
        if let Some(buffer) = buffer.filter(|buffer| buffer.dirty) {
            exclude(ExclusionReason::UnsavedChanges {
                version: buffer.version,
            });
            continue;
        }
        let (fingerprint, bytes) = match read_target(&path, request.max_file_size) {
            Ok(read) => read,
            Err(ReadFailure::TooLarge { len, limit }) => {
                exclude(ExclusionReason::TooLarge { len, limit });
                continue;
            }
            Err(ReadFailure::Io(error)) => {
                exclude(ExclusionReason::Unreadable(error.to_string()));
                continue;
            }
        };
        let loaded = match LoadedText::from_bytes(&bytes) {
            Ok(loaded) => loaded,
            Err(error @ StorageError::InvalidEncoding { .. }) => {
                exclude(ExclusionReason::UnsupportedEncoding(error.to_string()));
                continue;
            }
            Err(error) => {
                exclude(ExclusionReason::Unreadable(error.to_string()));
                continue;
            }
        };
        if loaded.text.contains('\0') {
            exclude(ExclusionReason::Binary);
            continue;
        }
        if let Some(buffer) = buffer {
            if buffer.text != loaded.text {
                exclude(ExclusionReason::ChangedOnDisk {
                    version: buffer.version,
                });
                continue;
            }
        }
        let edits = match plan_edits(&loaded.text, request, compiled.as_ref(), cancel) {
            Ok(edits) => edits,
            Err(SearchError::MatchLimit) => {
                exclude(ExclusionReason::WorkLimit);
                continue;
            }
            Err(error) => return Err(error),
        };
        if edits.is_empty() {
            preview.unchanged.push(path);
            continue;
        }
        let hunks = build_hunks(&loaded.text, &edits);
        preview.files.push(PreviewFile {
            label: label_for(&path, request.root.as_deref()),
            path,
            fingerprint,
            format: loaded.format,
            open_version: buffer.map(|buffer| buffer.version),
            edits,
            hunks,
            selected: true,
        });
    }
    cancel.check()?;
    Ok(preview)
}
