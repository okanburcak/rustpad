//! Read-only folder replacement preview (T047).
//!
//! [`build_preview`] reads each candidate file once, decodes it with the
//! storage encoding rules (`LoadedText::from_bytes`: BOM detection, UTF-8 or
//! UTF-16 with BOM, original line endings) and plans every replacement before
//! anything is written. The preview:
//!
//! * lists before/after line [`Hunk`]s, per-file replacement counts and a
//!   [`TargetFingerprint`] (length, FNV-1a 64 content hash, modification
//!   time and, on Unix, the device and inode of the opened descriptor) taken
//!   from the exact bytes the plan was built from;
//! * reads every target through one non-blocking, read-only descriptor (a
//!   FIFO swapped in for a file cannot stall the preview), checks the
//!   descriptor's own metadata and enforces the byte limit while reading, so
//!   a file that grows after `fstat` is still bounded;
//! * when a selected folder is given, excludes targets whose canonical path
//!   resolves outside it ([`ExclusionReason::OutsideRoot`]);
//! * excludes files open with unsaved changes, files open in a clean tab whose
//!   buffer no longer equals the disk text, unsupported encodings, binary text,
//!   oversized and unreadable files, each with an [`ExclusionReason`];
//! * omits files without an effective change (no match, or every match would
//!   be replaced by identical text) into [`ReplacePreview::unchanged`];
//! * keeps every eligible file selectable. Selection is the only mutable
//!   state; totals are always recomputed from the selected files.
//!
//! The module never opens a file for writing, creating or renaming. Applying
//! the plan belongs to the folder write step (T048
//! `rustpad_search::replace_files`). [`ReplacePreview::approvals`] translates
//! the preview, including the selected folder's identity and each file's
//! device/inode, into the [`ApprovalSet`] that step verifies before writing.
//! Cancelling a preview ([`ReplacePreview::cancel`]) or cancelling the build
//! through [`Cancellation`] simply drops the plan, so every target byte stays
//! unchanged.
//!
//! Files are identified by their full path. `label` is for display only.
//! Paths are deduplicated by canonical path and sorted.

mod hunks;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use rustpad_contracts::Version;
use rustpad_search::replace_files::{
    ApprovalSet, ApprovedFile, ContentFingerprint, FileEdit, FileIdentity,
};
use rustpad_search::walk::{open_candidate_file, SkipReason, WalkResult, DEFAULT_MAX_FILE_SIZE};
use rustpad_search::{literal, regex, Cancellation, SearchError, SearchQuery};
use rustpad_storage::codec::{DecodedText, Encoding as CodecEncoding};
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
    /// Unix device and inode of the descriptor the bytes were read from.
    /// `None` for fingerprints of detached bytes or on other platforms.
    pub identity: Option<FileIdentity>,
}

impl TargetFingerprint {
    /// Fingerprint of detached bytes (no file identity).
    pub fn of_bytes(bytes: &[u8], modified: Option<SystemTime>) -> Self {
        Self {
            len: bytes.len() as u64,
            hash: content_hash(bytes),
            modified,
            identity: None,
        }
    }

    pub fn with_identity(mut self, identity: Option<FileIdentity>) -> Self {
        self.identity = identity;
        self
    }

    /// Read `path` (read-only, non-blocking) and fingerprint its bytes and
    /// the device/inode of the descriptor that was read.
    pub fn read(path: &Path) -> io::Result<Self> {
        read_target(path, None, None)
            .map(|(fingerprint, _)| fingerprint)
            .map_err(ReadFailure::into_io)
    }

    /// Same length and content hash, ignoring modification time and identity.
    pub fn same_content(&self, other: &Self) -> bool {
        self.len == other.len && self.hash == other.hash
    }

    /// The content part handed to the T048 writer.
    pub fn content(&self) -> ContentFingerprint {
        ContentFingerprint {
            len: self.len,
            hash: self.hash,
            modified: self.modified,
        }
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
    /// The codec the clean tab decoded the file with (for example an explicit
    /// Windows-1254 choice on an ASCII-compatible file).
    pub encoding: CodecEncoding,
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
    /// The canonical target lies outside the selected folder.
    OutsideRoot {
        resolved: PathBuf,
    },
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
            Self::OutsideRoot { resolved } => write!(
                out,
                "Resolves outside the selected folder ({})",
                resolved.display()
            ),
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
    encoding: CodecEncoding,
    open_version: Option<Version>,
    open_versions: Vec<Version>,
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

    /// The document codec the plan was built with and the writer must
    /// preserve (including explicit Windows-1254 or BOM-less UTF-16).
    pub fn encoding(&self) -> CodecEncoding {
        self.encoding
    }

    /// Version of the first clean open tab for this file, if any.
    pub fn open_version(&self) -> Option<Version> {
        self.open_version
    }

    /// Every clean open tab revision for this file at preview time.
    pub fn open_versions(&self) -> &[Version] {
        &self.open_versions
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

    /// Re-read the file (read-only) and check that its bytes, modification
    /// time and device/inode still match the fingerprint of the plan.
    pub fn is_current(&self) -> io::Result<bool> {
        Ok(TargetFingerprint::read(&self.path)? == self.fingerprint)
    }

    /// Translate this row into the toolkit-independent T048 approval,
    /// carrying the content fingerprint, the device/inode of the descriptor
    /// the preview read, the encoding, the clean tab version and the
    /// selection.
    pub fn to_approved(&self) -> ApprovedFile {
        let edits = self
            .edits
            .iter()
            .map(|edit| FileEdit::new(edit.range.clone(), edit.replacement.clone()))
            .collect();
        let explicit_codec = match self.encoding {
            CodecEncoding::Utf8
            | CodecEncoding::Utf8Bom
            | CodecEncoding::Utf16LeBom
            | CodecEncoding::Utf16BeBom => None,
            other => Some(other),
        };
        let mut approved = ApprovedFile::new(
            self.path.clone(),
            self.fingerprint.content(),
            self.format,
            edits,
        )
        .with_identity(self.fingerprint.identity)
        .with_codec_encoding(explicit_codec)
        .with_selected(self.selected);
        if self.open_versions.is_empty() {
            approved = approved.with_open_version(self.open_version);
        } else {
            approved = approved.with_open_versions(self.open_versions.iter().copied());
        }
        approved
    }

    /// The full proposed text (no BOM) for this file given its raw bytes.
    /// Returns `None` if `bytes` are not the bytes the plan was built from.
    pub fn proposed_text(&self, bytes: &[u8]) -> Option<String> {
        if !TargetFingerprint::of_bytes(bytes, None).same_content(&self.fingerprint) {
            return None;
        }
        let decoded = DecodedText::decode_explicit(bytes, self.encoding).ok()?;
        Some(apply_edits(&decoded.text, &self.edits))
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
    /// Canonical selected folder, when the preview had one.
    root: Option<PathBuf>,
    root_identity: Option<FileIdentity>,
    files: Vec<PreviewFile>,
    excluded: Vec<ExcludedFile>,
    unchanged: Vec<PathBuf>,
}

impl ReplacePreview {
    /// Canonical selected folder the targets were checked against.
    pub fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    /// Device/inode of the selected folder at preview time.
    pub fn root_identity(&self) -> Option<FileIdentity> {
        self.root_identity
    }

    /// The T048 approvals for this preview (selected and deselected rows).
    ///
    /// With a selected folder there is exactly one set, rooted at the
    /// canonical folder with its preview-time identity. Without one, files
    /// are grouped by their canonical parent folder, so each file is still
    /// confined to the directory the preview read it from.
    pub fn approvals(&self) -> Vec<ApprovalSet> {
        if let Some(root) = &self.root {
            let files = self.files.iter().map(PreviewFile::to_approved).collect();
            return vec![
                ApprovalSet::new(root.clone(), files).with_root_identity(self.root_identity)
            ];
        }
        let mut groups: BTreeMap<PathBuf, Vec<ApprovedFile>> = BTreeMap::new();
        for file in &self.files {
            let parent = file
                .path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            let parent = fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
            groups.entry(parent).or_default().push(file.to_approved());
        }
        groups
            .into_iter()
            .map(|(root, files)| {
                let identity = FileIdentity::of_path(&root).ok().flatten();
                ApprovalSet::new(root, files).with_root_identity(identity)
            })
            .collect()
    }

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

    /// Carry walker skip/error diagnostics into the preview's excluded list.
    /// Content and I/O problems (binary, oversized, invalid encoding,
    /// unreadable/non-regular entries) become typed exclusions; policy skips
    /// such as hidden names or excluded globs stay out of the confirmation.
    pub fn add_walk_diagnostics(&mut self, walked: &WalkResult) {
        for skipped in &walked.skipped {
            let reason = match &skipped.reason {
                SkipReason::TooLarge { size, limit } => Some(ExclusionReason::TooLarge {
                    len: *size,
                    limit: *limit,
                }),
                SkipReason::Binary => Some(ExclusionReason::Binary),
                SkipReason::UnsupportedEncoding { .. } => Some(
                    ExclusionReason::UnsupportedEncoding(skipped.reason.to_string()),
                ),
                SkipReason::BrokenSymlink | SkipReason::NotRegularFile => {
                    Some(ExclusionReason::Unreadable(skipped.reason.to_string()))
                }
                SkipReason::Hidden
                | SkipReason::Excluded
                | SkipReason::NotMatchingMask
                | SkipReason::SymlinkDirectory
                | SkipReason::SymlinkCycle { .. }
                | SkipReason::DepthLimit => None,
            };
            if let Some(reason) = reason {
                if !self.excluded.iter().any(|entry| entry.path == skipped.path) {
                    self.excluded.push(ExcludedFile {
                        path: skipped.path.clone(),
                        reason,
                    });
                }
            }
        }
        for error in &walked.errors {
            if !self.excluded.iter().any(|entry| entry.path == error.path) {
                self.excluded.push(ExcludedFile {
                    path: error.path.clone(),
                    reason: ExclusionReason::Unreadable(error.message.clone()),
                });
            }
        }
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

#[derive(Debug)]
enum ReadFailure {
    Io(io::Error),
    TooLarge { len: u64, limit: u64 },
    OutsideRoot(PathBuf),
}

/// Read at most `limit` bytes from `reader`. The bound is enforced while
/// reading (one extra byte is requested to detect overflow), so a source
/// that grows after its size was checked can never be read past the limit.
fn read_limited(reader: impl Read, limit: Option<u64>) -> Result<Vec<u8>, ReadFailure> {
    let mut bytes = Vec::new();
    match limit {
        Some(limit) => {
            reader
                .take(limit.saturating_add(1))
                .read_to_end(&mut bytes)
                .map_err(ReadFailure::Io)?;
            if bytes.len() as u64 > limit {
                return Err(ReadFailure::TooLarge {
                    len: bytes.len() as u64,
                    limit,
                });
            }
        }
        None => {
            let mut reader = reader;
            reader.read_to_end(&mut bytes).map_err(ReadFailure::Io)?;
        }
    }
    Ok(bytes)
}

/// Read one target through a single descriptor.
///
/// The descriptor's own metadata decides whether it is a regular file, its
/// size, modification time and device/inode. With a `root` (canonical
/// selected folder) the canonical target must lie inside it and still be the
/// file the descriptor opened. The byte limit is checked against `fstat`
/// and again while reading.
fn read_target(
    path: &Path,
    limit: Option<u64>,
    root: Option<&Path>,
) -> Result<(TargetFingerprint, Vec<u8>), ReadFailure> {
    // Resolve before opening so an outside target is refused without even
    // opening it (a symlink or FIFO outside the folder cannot stall or be
    // read); the descriptor itself is checked again after opening.
    if let Some(root) = root {
        let resolved = fs::canonicalize(path).map_err(ReadFailure::Io)?;
        if !resolved.starts_with(root) {
            return Err(ReadFailure::OutsideRoot(resolved));
        }
    }
    let handle = open_candidate_file(path).map_err(ReadFailure::Io)?;
    let metadata = handle.metadata().map_err(ReadFailure::Io)?;
    if !metadata.is_file() {
        return Err(ReadFailure::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        )));
    }
    let identity = FileIdentity::of_metadata(&metadata);
    if let Some(root) = root {
        let resolved = fs::canonicalize(path).map_err(ReadFailure::Io)?;
        if !resolved.starts_with(root) {
            return Err(ReadFailure::OutsideRoot(resolved));
        }
        let at_resolved = fs::metadata(&resolved).map_err(ReadFailure::Io)?;
        if FileIdentity::of_metadata(&at_resolved) != identity {
            return Err(ReadFailure::Io(io::Error::other(
                "file was replaced while it was opened",
            )));
        }
    }
    if let Some(limit) = limit {
        if metadata.len() > limit {
            return Err(ReadFailure::TooLarge {
                len: metadata.len(),
                limit,
            });
        }
    }
    let bytes = read_limited(handle, limit)?;
    Ok((
        TargetFingerprint::of_bytes(&bytes, metadata.modified().ok()).with_identity(identity),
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
            ReadFailure::OutsideRoot(resolved) => io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{} is outside the selected folder", resolved.display()),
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

/// Decode the verified target bytes with the clean open tab's selected codec
/// when there is one, or with the legacy BOM/UTF-8 rules for a closed file.
/// Returns the codec, decoded text and legacy format metadata.
fn decode_target(
    bytes: &[u8],
    buffers: &[&OpenBuffer],
) -> Result<(CodecEncoding, String, FileFormat), ExclusionReason> {
    if let Some(first) = buffers.first() {
        let encoding = first.encoding;
        if buffers.iter().any(|buffer| buffer.encoding != encoding) {
            return Err(ExclusionReason::UnsupportedEncoding(
                "open documents use different encodings".to_owned(),
            ));
        }
        let decoded = DecodedText::decode_explicit(bytes, encoding)
            .map_err(|error| ExclusionReason::UnsupportedEncoding(error.to_string()))?;
        let format = crate::encoding::legacy_format_for(encoding, &decoded.text);
        Ok((encoding, decoded.text, format))
    } else {
        let loaded = LoadedText::from_bytes(bytes).map_err(|error| match error {
            StorageError::InvalidEncoding { .. } => {
                ExclusionReason::UnsupportedEncoding(error.to_string())
            }
            error => ExclusionReason::Unreadable(error.to_string()),
        })?;
        let encoding = match loaded.format.encoding {
            rustpad_storage::Encoding::Utf8 => CodecEncoding::Utf8,
            rustpad_storage::Encoding::Utf8Bom => CodecEncoding::Utf8Bom,
            rustpad_storage::Encoding::Utf16LeBom => CodecEncoding::Utf16LeBom,
            rustpad_storage::Encoding::Utf16BeBom => CodecEncoding::Utf16BeBom,
        };
        Ok((encoding, loaded.text, loaded.format))
    }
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
        let compiled = regex::CompiledRegex::compile(&request.query)?;
        compiled.validate_replacement(&request.replacement)?;
        Some(compiled)
    } else {
        None
    };
    // The selected folder must exist; every target is confined to it.
    let (root, root_identity) = match &request.root {
        Some(root) => {
            let metadata = fs::metadata(root).map_err(|_| SearchError::InvalidScope)?;
            if !metadata.is_dir() {
                return Err(SearchError::InvalidScope);
            }
            let canonical = fs::canonicalize(root).map_err(|_| SearchError::InvalidScope)?;
            (Some(canonical), FileIdentity::of_metadata(&metadata))
        }
        None => (None, None),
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
        root: root.clone(),
        root_identity,
        files: Vec::new(),
        excluded: Vec::new(),
        unchanged: Vec::new(),
    };

    for path in candidates {
        cancel.check()?;
        // Confinement is checked before canonical-path deduplication: a
        // symlink inside the folder that points outside must not swallow the
        // diagnostic for the outside candidate it aliases (nor vice versa).
        let resolved = match fs::canonicalize(&path) {
            Ok(resolved) => {
                if let Some(root) = root.as_deref() {
                    if !resolved.starts_with(root) {
                        preview.excluded.push(ExcludedFile {
                            path: path.clone(),
                            reason: ExclusionReason::OutsideRoot {
                                resolved: resolved.clone(),
                            },
                        });
                        continue;
                    }
                }
                Some(resolved)
            }
            Err(_) => None,
        };
        let key = resolved.unwrap_or_else(|| path_key(&path));
        if !seen.insert(key.clone()) {
            continue;
        }
        let mut exclude = |reason| {
            preview.excluded.push(ExcludedFile {
                path: path.clone(),
                reason,
            })
        };
        let buffers: Vec<&OpenBuffer> = open
            .iter()
            .filter(|(open_key, _)| *open_key == key)
            .map(|(_, buffer)| *buffer)
            .collect();
        if let Some(buffer) = buffers.iter().copied().find(|buffer| buffer.dirty) {
            exclude(ExclusionReason::UnsavedChanges {
                version: buffer.version,
            });
            continue;
        }
        let (fingerprint, bytes) = match read_target(&path, request.max_file_size, root.as_deref())
        {
            Ok(read) => read,
            Err(ReadFailure::TooLarge { len, limit }) => {
                exclude(ExclusionReason::TooLarge { len, limit });
                continue;
            }
            Err(ReadFailure::OutsideRoot(resolved)) => {
                exclude(ExclusionReason::OutsideRoot { resolved });
                continue;
            }
            Err(ReadFailure::Io(error)) => {
                exclude(ExclusionReason::Unreadable(error.to_string()));
                continue;
            }
        };
        let (encoding, text, format) = match decode_target(&bytes, &buffers) {
            Ok(decoded) => decoded,
            Err(reason) => {
                exclude(reason);
                continue;
            }
        };
        if text.contains('\0') {
            exclude(ExclusionReason::Binary);
            continue;
        }
        if let Some(buffer) = buffers.iter().copied().find(|buffer| buffer.text != text) {
            exclude(ExclusionReason::ChangedOnDisk {
                version: buffer.version,
            });
            continue;
        }
        let edits = match plan_edits(&text, request, compiled.as_ref(), cancel) {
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
        let hunks = build_hunks(&text, &edits);
        preview.files.push(PreviewFile {
            label: label_for(&path, request.root.as_deref()),
            path,
            fingerprint,
            format,
            encoding,
            open_version: buffers.first().map(|buffer| buffer.version),
            open_versions: buffers.iter().map(|buffer| buffer.version).collect(),
            edits,
            hunks,
            selected: true,
        });
    }
    cancel.check()?;
    Ok(preview)
}
