//! Enumerate searchable files below selected roots (T039).
//!
//! The walker is policy driven and never depends on GTK. It accepts files and
//! directories as roots, deduplicates overlapping inputs and returns typed
//! candidate paths together with skipped-entry diagnostics and I/O errors.
//!
//! Chosen rules:
//! * Symlink directories are not followed unless
//!   [`WalkOptions::follow_symlinks`] is enabled. Symlink files are read through
//!   their target. Directory cycles are detected by canonical identity and
//!   reported as [`SkipReason::SymlinkCycle`].
//! * Names beginning with `.` are hidden and skipped, except that an explicitly
//!   selected root is never hidden. Hidden directories are pruned.
//! * File masks and exclusions are shell-style globs (`*`, `?`, `[abc]`).
//!   A pattern without `/` matches a file or directory basename; a pattern with
//!   `/` matches the path relative to the root, and `**` matches any number of
//!   path segments. Exclusions apply to directories and files and take
//!   precedence over masks. Matching is case-sensitive.
//! * Text detection uses the storage encoding rules: UTF-8 (with optional BOM)
//!   and UTF-16 LE/BE with a BOM. Only a bounded prefix is inspected, so a huge
//!   file is never read completely during enumeration. A NUL byte in a UTF-8
//!   candidate is treated as binary; NUL bytes inside UTF-16 are normal data.
//!   Invalid byte sequences are skipped as unsupported encodings, and files
//!   larger than [`WalkOptions::max_file_size`] are skipped as too large.
//! * Cancellation is checked between roots, directory entries, recursion and
//!   probe chunks. Cancelling returns [`SearchError::Cancelled`] promptly.

use std::collections::HashSet;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read};
use std::ops::Deref;
use std::path::{Component, Path, PathBuf};

use rustpad_storage::{Encoding, StorageError};

use crate::{Cancellation, SearchError};

/// Default upper bound for a file considered searchable (8 MiB).
pub const DEFAULT_MAX_FILE_SIZE: u64 = 8 * 1024 * 1024;
/// Default number of bytes read to detect binary/unsupported data.
pub const DEFAULT_BINARY_PROBE_BYTES: usize = 8192;

/// A path that survived enumeration and is a candidate for searching.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CandidatePath(PathBuf);

impl CandidatePath {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self(path.into())
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn as_path(&self) -> &Path {
        &self.0
    }

    pub fn to_path_buf(&self) -> PathBuf {
        self.0.clone()
    }

    pub fn into_path_buf(self) -> PathBuf {
        self.0
    }
}

impl AsRef<Path> for CandidatePath {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Deref for CandidatePath {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl std::borrow::Borrow<Path> for CandidatePath {
    fn borrow(&self) -> &Path {
        &self.0
    }
}

impl From<PathBuf> for CandidatePath {
    fn from(path: PathBuf) -> Self {
        Self(path)
    }
}

impl From<&Path> for CandidatePath {
    fn from(path: &Path) -> Self {
        Self(path.to_path_buf())
    }
}

impl From<CandidatePath> for PathBuf {
    fn from(path: CandidatePath) -> Self {
        path.0
    }
}

impl fmt::Display for CandidatePath {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "{}", self.0.display())
    }
}

/// Options controlling folder enumeration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalkOptions {
    /// Descend into subdirectories. Root files are still returned.
    pub recursive: bool,
    /// If non-empty, only files matching at least one mask are candidates.
    pub file_masks: Vec<String>,
    /// Excluded globs. Matching files and whole matching directories are skipped.
    pub exclusions: Vec<String>,
    /// Include names beginning with `.`. Explicit roots are always included.
    pub include_hidden: bool,
    /// Follow symlinked directories (with cycle/dedup protection).
    pub follow_symlinks: bool,
    /// Skip files larger than this many bytes; `None` disables the check.
    pub max_file_size: Option<u64>,
    /// Maximum bytes read to classify binary/encoding compatibility.
    pub binary_probe_bytes: usize,
    /// Maximum number of directory levels below the root. `Some(0)` returns
    /// files directly in each root directory but does not descend.
    pub max_depth: Option<usize>,
}

impl Default for WalkOptions {
    fn default() -> Self {
        Self {
            recursive: true,
            file_masks: Vec::new(),
            exclusions: Vec::new(),
            include_hidden: false,
            follow_symlinks: false,
            max_file_size: Some(DEFAULT_MAX_FILE_SIZE),
            binary_probe_bytes: DEFAULT_BINARY_PROBE_BYTES,
            max_depth: None,
        }
    }
}

impl WalkOptions {
    pub fn with_recursive(mut self, recursive: bool) -> Self {
        self.recursive = recursive;
        self
    }

    pub fn with_file_masks<I, S>(mut self, masks: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.file_masks = masks.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_exclusions<I, S>(mut self, exclusions: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.exclusions = exclusions.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_include_hidden(mut self, include_hidden: bool) -> Self {
        self.include_hidden = include_hidden;
        self
    }

    pub fn with_follow_symlinks(mut self, follow_symlinks: bool) -> Self {
        self.follow_symlinks = follow_symlinks;
        self
    }

    pub fn with_max_file_size(mut self, max_file_size: Option<u64>) -> Self {
        self.max_file_size = max_file_size;
        self
    }

    pub fn with_binary_probe_bytes(mut self, bytes: usize) -> Self {
        self.binary_probe_bytes = bytes;
        self
    }

    pub fn with_max_depth(mut self, max_depth: Option<usize>) -> Self {
        self.max_depth = max_depth;
        self
    }
}

/// Why an encountered path was not returned as a candidate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SkipReason {
    Hidden,
    Excluded,
    NotMatchingMask,
    TooLarge {
        size: u64,
        limit: u64,
    },
    Binary,
    UnsupportedEncoding {
        encoding: Encoding,
        byte_offset: usize,
    },
    SymlinkDirectory,
    SymlinkCycle {
        target: PathBuf,
    },
    BrokenSymlink,
    NotRegularFile,
    DepthLimit,
}

impl fmt::Display for SkipReason {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Hidden => out.write_str("hidden"),
            Self::Excluded => out.write_str("excluded"),
            Self::NotMatchingMask => out.write_str("does not match file masks"),
            Self::TooLarge { size, limit } => {
                write!(out, "too large ({size} bytes, limit {limit})")
            }
            Self::Binary => out.write_str("binary data"),
            Self::UnsupportedEncoding {
                encoding,
                byte_offset,
            } => write!(out, "unsupported {encoding:?} text at byte {byte_offset}"),
            Self::SymlinkDirectory => out.write_str("symlinked directory"),
            Self::SymlinkCycle { target } => {
                write!(out, "symlink cycle pointing at {}", target.display())
            }
            Self::BrokenSymlink => out.write_str("broken symlink"),
            Self::NotRegularFile => out.write_str("not a regular file"),
            Self::DepthLimit => out.write_str("depth limit reached"),
        }
    }
}

/// A skipped entry diagnostic. Directories pruned by policy are reported too,
/// since their whole subtree is omitted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkippedFile {
    pub path: PathBuf,
    pub reason: SkipReason,
}

/// An I/O error encountered while reading a selected path. It does not abort
/// the walk; the remaining roots are still enumerated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalkError {
    pub path: PathBuf,
    pub kind: io::ErrorKind,
    pub message: String,
}

impl fmt::Display for WalkError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "{}: {}", self.path.display(), self.message)
    }
}

impl std::error::Error for WalkError {}

/// Result of walking one or more roots.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WalkResult {
    /// Searchable candidates, sorted by path, each path appearing once.
    pub candidates: Vec<CandidatePath>,
    /// Skipped entries with reasons, sorted by path.
    pub skipped: Vec<SkippedFile>,
    /// I/O errors, sorted by path.
    pub errors: Vec<WalkError>,
    /// Number of distinct directories that were read.
    pub directories_visited: usize,
    /// Duplicate files/directories removed because an overlapping root or
    /// symlink alias already selected them.
    pub duplicates_removed: usize,
}

impl WalkResult {
    pub fn files(&self) -> &[CandidatePath] {
        &self.candidates
    }

    pub fn paths(&self) -> impl Iterator<Item = &Path> + '_ {
        self.candidates.iter().map(CandidatePath::path)
    }

    pub fn into_candidates(self) -> Vec<CandidatePath> {
        self.candidates
    }

    pub fn skipped_count(&self) -> usize {
        self.skipped.len()
    }

    pub fn error_count(&self) -> usize {
        self.errors.len()
    }

    /// True when nothing was skipped and no I/O error occurred.
    pub fn is_clean(&self) -> bool {
        self.skipped.is_empty() && self.errors.is_empty()
    }
}

/// Walk `roots` with `options`. Cancellation returns `Err(SearchError::Cancelled)`.
pub fn walk<I, P>(
    roots: I,
    options: &WalkOptions,
    cancel: &Cancellation,
) -> Result<WalkResult, SearchError>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    let mut walker = Walker::new(options, cancel);
    for root in roots {
        cancel.check()?;
        walker.walk_root(root.as_ref())?;
    }
    Ok(walker.finish())
}

/// Alias for [`walk`], named after the T039 operation.
pub fn enumerate_searchable_files<I, P>(
    roots: I,
    options: &WalkOptions,
    cancel: &Cancellation,
) -> Result<WalkResult, SearchError>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    walk(roots, options, cancel)
}

/// Alias for [`walk`].
pub fn enumerate<I, P>(
    roots: I,
    options: &WalkOptions,
    cancel: &Cancellation,
) -> Result<WalkResult, SearchError>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    walk(roots, options, cancel)
}

struct Walker<'a> {
    options: &'a WalkOptions,
    masks: Vec<CompiledPattern>,
    exclusions: Vec<CompiledPattern>,
    cancel: &'a Cancellation,
    result: WalkResult,
    seen_files: HashSet<PathBuf>,
    seen_dirs: HashSet<PathBuf>,
    ancestors: HashSet<PathBuf>,
}

impl<'a> Walker<'a> {
    fn new(options: &'a WalkOptions, cancel: &'a Cancellation) -> Self {
        Self {
            options,
            masks: options
                .file_masks
                .iter()
                .map(|pattern| CompiledPattern::new(pattern))
                .collect(),
            exclusions: options
                .exclusions
                .iter()
                .map(|pattern| CompiledPattern::new(pattern))
                .collect(),
            cancel,
            result: WalkResult::default(),
            seen_files: HashSet::new(),
            seen_dirs: HashSet::new(),
            ancestors: HashSet::new(),
        }
    }

    fn finish(mut self) -> WalkResult {
        self.result.candidates.sort();
        self.result.skipped.sort_by(|a, b| a.path.cmp(&b.path));
        self.result.errors.sort_by(|a, b| a.path.cmp(&b.path));
        self.result
    }

    fn push_skip(&mut self, path: &Path, reason: SkipReason) {
        self.result.skipped.push(SkippedFile {
            path: path.to_path_buf(),
            reason,
        });
    }

    fn push_io_error(&mut self, path: &Path, error: io::Error) {
        self.result.errors.push(WalkError {
            path: path.to_path_buf(),
            kind: error.kind(),
            message: error.to_string(),
        });
    }

    fn walk_root(&mut self, root: &Path) -> Result<(), SearchError> {
        self.cancel.check()?;
        let symlink_metadata = match fs::symlink_metadata(root) {
            Ok(metadata) => metadata,
            Err(error) => {
                self.push_io_error(root, error);
                return Ok(());
            }
        };
        let file_type = symlink_metadata.file_type();
        if file_type.is_symlink() {
            let target_metadata = match fs::metadata(root) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    self.push_skip(root, SkipReason::BrokenSymlink);
                    return Ok(());
                }
                Err(error) => {
                    self.push_io_error(root, error);
                    return Ok(());
                }
            };
            if target_metadata.is_dir() {
                if !self.options.follow_symlinks {
                    self.push_skip(root, SkipReason::SymlinkDirectory);
                    return Ok(());
                }
                self.enter_root_dir(root)?;
            } else if target_metadata.is_file() {
                let name = root_name(root);
                self.process_file(
                    root,
                    &name,
                    Path::new(name.as_str()),
                    Some(target_metadata),
                    true,
                )?;
            } else {
                self.push_skip(root, SkipReason::NotRegularFile);
            }
        } else if file_type.is_dir() {
            self.enter_root_dir(root)?;
        } else if file_type.is_file() {
            let name = root_name(root);
            self.process_file(root, &name, Path::new(name.as_str()), None, true)?;
        } else {
            self.push_skip(root, SkipReason::NotRegularFile);
        }
        Ok(())
    }

    fn enter_root_dir(&mut self, root: &Path) -> Result<(), SearchError> {
        let canonical = match fs::canonicalize(root) {
            Ok(canonical) => canonical,
            Err(error) => {
                self.push_io_error(root, error);
                return Ok(());
            }
        };
        if self.ancestors.contains(&canonical) {
            self.push_skip(root, SkipReason::SymlinkCycle { target: canonical });
            return Ok(());
        }
        if !self.seen_dirs.insert(canonical.clone()) {
            self.result.duplicates_removed += 1;
            return Ok(());
        }
        self.ancestors.insert(canonical.clone());
        self.result.directories_visited += 1;
        let outcome = self.walk_dir(root, Path::new(""), 0);
        self.ancestors.remove(&canonical);
        outcome
    }

    fn walk_dir(&mut self, dir: &Path, relative: &Path, depth: usize) -> Result<(), SearchError> {
        self.cancel.check()?;
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) => {
                self.push_io_error(dir, error);
                return Ok(());
            }
        };
        for entry in entries {
            self.cancel.check()?;
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    self.push_io_error(dir, error);
                    continue;
                }
            };
            let path = entry.path();
            let name_os = entry.file_name();
            let name = name_os.to_string_lossy().into_owned();
            let relative_child = relative.join(&name_os);

            if !self.options.include_hidden && is_hidden_name(&name) {
                self.push_skip(&path, SkipReason::Hidden);
                continue;
            }
            if self.is_excluded(&name, &relative_child) {
                self.push_skip(&path, SkipReason::Excluded);
                continue;
            }

            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(error) => {
                    self.push_io_error(&path, error);
                    continue;
                }
            };
            if file_type.is_dir() {
                if !self.options.recursive {
                    self.push_skip(&path, SkipReason::DepthLimit);
                    continue;
                }
                if self.at_depth_limit(depth) {
                    self.push_skip(&path, SkipReason::DepthLimit);
                    continue;
                }
                self.enter_child_dir(&path, &relative_child, depth + 1)?;
            } else if file_type.is_symlink() {
                self.walk_symlink(&path, &name, &relative_child, depth)?;
            } else if file_type.is_file() {
                self.process_file(&path, &name, &relative_child, None, false)?;
            } else {
                self.push_skip(&path, SkipReason::NotRegularFile);
            }
        }
        Ok(())
    }

    fn enter_child_dir(
        &mut self,
        path: &Path,
        relative: &Path,
        depth: usize,
    ) -> Result<(), SearchError> {
        let canonical = match fs::canonicalize(path) {
            Ok(canonical) => canonical,
            Err(error) => {
                self.push_io_error(path, error);
                return Ok(());
            }
        };
        if self.ancestors.contains(&canonical) {
            self.push_skip(path, SkipReason::SymlinkCycle { target: canonical });
            return Ok(());
        }
        if !self.seen_dirs.insert(canonical.clone()) {
            self.result.duplicates_removed += 1;
            return Ok(());
        }
        self.ancestors.insert(canonical.clone());
        self.result.directories_visited += 1;
        let outcome = self.walk_dir(path, relative, depth);
        self.ancestors.remove(&canonical);
        outcome
    }

    fn walk_symlink(
        &mut self,
        path: &Path,
        name: &str,
        relative: &Path,
        depth: usize,
    ) -> Result<(), SearchError> {
        let target_metadata = match fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.push_skip(path, SkipReason::BrokenSymlink);
                return Ok(());
            }
            Err(error) => {
                self.push_io_error(path, error);
                return Ok(());
            }
        };
        if target_metadata.is_dir() {
            if !self.options.follow_symlinks {
                self.push_skip(path, SkipReason::SymlinkDirectory);
                return Ok(());
            }
            if !self.options.recursive || self.at_depth_limit(depth) {
                self.push_skip(path, SkipReason::DepthLimit);
                return Ok(());
            }
            let canonical = match fs::canonicalize(path) {
                Ok(canonical) => canonical,
                Err(error) => {
                    self.push_io_error(path, error);
                    return Ok(());
                }
            };
            if self.ancestors.contains(&canonical) {
                self.push_skip(path, SkipReason::SymlinkCycle { target: canonical });
                return Ok(());
            }
            if !self.seen_dirs.insert(canonical.clone()) {
                self.result.duplicates_removed += 1;
                return Ok(());
            }
            self.ancestors.insert(canonical.clone());
            self.result.directories_visited += 1;
            let outcome = self.walk_dir(path, relative, depth + 1);
            self.ancestors.remove(&canonical);
            outcome
        } else if target_metadata.is_file() {
            self.process_file(path, name, relative, Some(target_metadata), false)
        } else {
            self.push_skip(path, SkipReason::NotRegularFile);
            Ok(())
        }
    }

    fn process_file(
        &mut self,
        path: &Path,
        name: &str,
        relative: &Path,
        known_metadata: Option<fs::Metadata>,
        explicit_root: bool,
    ) -> Result<(), SearchError> {
        if !explicit_root && !self.options.include_hidden && is_hidden_name(name) {
            self.push_skip(path, SkipReason::Hidden);
            return Ok(());
        }
        if self.is_excluded(name, relative) {
            self.push_skip(path, SkipReason::Excluded);
            return Ok(());
        }

        let metadata = match known_metadata {
            Some(metadata) => metadata,
            None => match fs::metadata(path) {
                Ok(metadata) => metadata,
                Err(error) => {
                    self.push_io_error(path, error);
                    return Ok(());
                }
            },
        };
        if !metadata.is_file() {
            self.push_skip(path, SkipReason::NotRegularFile);
            return Ok(());
        }
        if let Some(limit) = self.options.max_file_size {
            let size = metadata.len();
            if size > limit {
                self.push_skip(path, SkipReason::TooLarge { size, limit });
                return Ok(());
            }
        }

        let canonical = match fs::canonicalize(path) {
            Ok(canonical) => canonical,
            Err(error) => {
                self.push_io_error(path, error);
                return Ok(());
            }
        };
        if !self.seen_files.insert(canonical) {
            self.result.duplicates_removed += 1;
            return Ok(());
        }

        self.cancel.check()?;
        let probe_limit = self.options.binary_probe_bytes.max(4);
        let (bytes, size) =
            match read_probe(path, self.options.max_file_size, probe_limit, self.cancel) {
                Ok(probe) => probe,
                Err(ProbeError::Cancelled) => return Err(SearchError::Cancelled),
                Err(ProbeError::Io(error)) => {
                    self.push_io_error(path, error);
                    return Ok(());
                }
                Err(ProbeError::Skip(reason)) => {
                    self.push_skip(path, reason);
                    return Ok(());
                }
            };
        let truncated = size > bytes.len() as u64;
        if let Err(reason) = check_probe(&bytes, truncated) {
            self.push_skip(path, reason);
            return Ok(());
        }
        // Binary/encoding diagnostics take precedence over a mask miss, so a
        // masked-out binary is still reported as binary rather than silently
        // reclassified as merely not matching the mask.
        if !self.masks.is_empty() && !self.masks.iter().any(|mask| mask.matches(name, relative)) {
            self.push_skip(path, SkipReason::NotMatchingMask);
            return Ok(());
        }
        self.result
            .candidates
            .push(CandidatePath::new(path.to_path_buf()));
        Ok(())
    }

    fn at_depth_limit(&self, depth: usize) -> bool {
        self.options
            .max_depth
            .is_some_and(|maximum| depth >= maximum)
    }

    fn is_excluded(&self, name: &str, relative: &Path) -> bool {
        self.exclusions
            .iter()
            .any(|pattern| pattern.matches(name, relative))
    }
}

fn root_name(root: &Path) -> String {
    root.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| root.to_string_lossy().into_owned())
}

fn is_hidden_name(name: &str) -> bool {
    name.starts_with('.') && name != "." && name != ".."
}

enum ProbeError {
    Cancelled,
    Io(io::Error),
    Skip(SkipReason),
}

/// Open a candidate file read-only with `O_NONBLOCK` on Unix.
///
/// A concurrent rename can replace the inspected regular file with a FIFO
/// between metadata lookup and open. The non-blocking flag keeps that open
/// from stalling; callers recheck the opened descriptor before reading. This
/// is shared by the walker (T039), folder search (T045), the preview (T047)
/// and the folder writer's read checks (T048).
pub fn open_candidate_file(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        #[cfg(any(target_os = "linux", target_os = "android"))]
        const O_NONBLOCK: i32 = 0o4000;
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd",
            target_os = "dragonfly"
        ))]
        const O_NONBLOCK: i32 = 0x0004;
        #[cfg(not(any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd",
            target_os = "dragonfly"
        )))]
        const O_NONBLOCK: i32 = 0;

        fs::OpenOptions::new()
            .read(true)
            .custom_flags(O_NONBLOCK)
            .open(path)
    }
    #[cfg(not(unix))]
    {
        File::open(path)
    }
}

fn read_probe(
    path: &Path,
    max_file_size: Option<u64>,
    probe_limit: usize,
    cancel: &Cancellation,
) -> Result<(Vec<u8>, u64), ProbeError> {
    cancel_check(cancel)?;
    let file = open_candidate_file(path).map_err(ProbeError::Io)?;
    // Inspect the opened descriptor, not the pathname again: the pathname may
    // have been swapped during open. Symlink following happened intentionally
    // in open(), matching the walker's symlink file rules.
    let metadata = file.metadata().map_err(ProbeError::Io)?;
    cancel_check(cancel)?;
    if !metadata.is_file() {
        return Err(ProbeError::Skip(SkipReason::NotRegularFile));
    }
    let size = metadata.len();
    if let Some(limit) = max_file_size {
        if size > limit {
            return Err(ProbeError::Skip(SkipReason::TooLarge { size, limit }));
        }
    }
    let limit = size.min(probe_limit as u64) as usize;
    let mut reader = file.take(limit as u64);
    let mut bytes = Vec::with_capacity(limit);
    let mut chunk = [0u8; 4096];
    while bytes.len() < limit {
        cancel_check(cancel)?;
        let wanted = (limit - bytes.len()).min(chunk.len());
        let read = reader.read(&mut chunk[..wanted]).map_err(ProbeError::Io)?;
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..read]);
    }
    Ok((bytes, size))
}

fn cancel_check(cancel: &Cancellation) -> Result<(), ProbeError> {
    if cancel.is_cancelled() {
        Err(ProbeError::Cancelled)
    } else {
        Ok(())
    }
}

/// Classify a bounded prefix using the storage encoding rules.
fn check_probe(bytes: &[u8], truncated: bool) -> Result<(), SkipReason> {
    let encoding = Encoding::detect(bytes);
    if matches!(encoding, Encoding::Utf8 | Encoding::Utf8Bom) && bytes.contains(&0) {
        return Err(SkipReason::Binary);
    }
    if !truncated {
        return match encoding.decode(bytes) {
            Ok(_) => Ok(()),
            Err(StorageError::InvalidEncoding {
                encoding,
                byte_offset,
            }) => Err(SkipReason::UnsupportedEncoding {
                encoding,
                byte_offset,
            }),
            // `Encoding::decode` has no I/O path.
            Err(StorageError::Io(_)) => Ok(()),
        };
    }

    let bom = encoding.bom();
    let bom_len = bom.len();
    let body = bytes.strip_prefix(bom).unwrap_or(bytes);
    match encoding {
        Encoding::Utf8 | Encoding::Utf8Bom => match std::str::from_utf8(body) {
            Ok(_) => Ok(()),
            Err(error) if error.error_len().is_none() => Ok(()),
            Err(error) => Err(SkipReason::UnsupportedEncoding {
                encoding,
                byte_offset: bom_len + error.valid_up_to(),
            }),
        },
        Encoding::Utf16LeBom | Encoding::Utf16BeBom => {
            let usable = body.len() & !1;
            let units = body[..usable].as_chunks::<2>().0.iter().map(|pair| {
                if encoding == Encoding::Utf16LeBom {
                    u16::from_le_bytes([pair[0], pair[1]])
                } else {
                    u16::from_be_bytes([pair[0], pair[1]])
                }
            });
            let mut at = 0usize;
            for decoded in char::decode_utf16(units) {
                match decoded {
                    Ok(ch) => at += ch.len_utf16() * 2,
                    Err(error) => {
                        let unit = error.unpaired_surrogate();
                        let trailing_high = (0xD800..=0xDBFF).contains(&unit) && at + 2 == usable;
                        if trailing_high {
                            return Ok(());
                        }
                        return Err(SkipReason::UnsupportedEncoding {
                            encoding,
                            byte_offset: bom_len + at,
                        });
                    }
                }
            }
            Ok(())
        }
    }
}

// --- Shell-style glob matching ------------------------------------------------

#[derive(Clone, Debug)]
struct CompiledPattern {
    raw: String,
    has_slash: bool,
    segments: Vec<PatternSegment>,
}

impl CompiledPattern {
    fn new(pattern: &str) -> Self {
        let has_slash = pattern.contains('/');
        let segments = pattern
            .split('/')
            .filter(|segment| !segment.is_empty())
            .map(PatternSegment::new)
            .collect();
        Self {
            raw: pattern.to_owned(),
            has_slash,
            segments,
        }
    }

    fn matches(&self, name: &str, relative: &Path) -> bool {
        if self.has_slash {
            let components = relative_components(relative);
            segments_match(&self.segments, &components)
        } else if self.segments.len() == 1 {
            self.segments[0].matches(name)
        } else {
            // Only possible for an empty pattern.
            self.raw.is_empty() && name.is_empty()
        }
    }
}

#[derive(Clone, Debug)]
struct PatternSegment {
    double_star: bool,
    tokens: Vec<Token>,
}

impl PatternSegment {
    fn new(segment: &str) -> Self {
        if segment == "**" {
            return Self {
                double_star: true,
                tokens: Vec::new(),
            };
        }
        Self {
            double_star: false,
            tokens: parse_tokens(segment),
        }
    }

    fn matches(&self, text: &str) -> bool {
        if self.double_star {
            // A standalone `**` in a basename position matches any name that
            // does not contain a path separator (names never do).
            return true;
        }
        wildcard_tokens_match(&self.tokens, text)
    }
}

#[derive(Clone, Debug)]
enum Token {
    Star,
    Any,
    Literal(char),
    Class {
        negated: bool,
        items: Vec<ClassItem>,
    },
}

#[derive(Clone, Debug)]
enum ClassItem {
    Char(char),
    Range(char, char),
}

impl Token {
    fn matches(&self, ch: char) -> bool {
        match self {
            Token::Star => true,
            Token::Any => true,
            Token::Literal(expected) => *expected == ch,
            Token::Class { negated, items } => {
                let hit = items.iter().any(|item| match *item {
                    ClassItem::Char(expected) => expected == ch,
                    ClassItem::Range(start, end) => start <= ch && ch <= end,
                });
                hit != *negated
            }
        }
    }
}

fn parse_tokens(segment: &str) -> Vec<Token> {
    let chars: Vec<char> = segment.chars().collect();
    let mut tokens = Vec::new();
    let mut index = 0usize;
    while index < chars.len() {
        match chars[index] {
            '*' => {
                while index < chars.len() && chars[index] == '*' {
                    index += 1;
                }
                tokens.push(Token::Star);
            }
            '?' => {
                tokens.push(Token::Any);
                index += 1;
            }
            '[' => {
                if let Some((token, next)) = parse_class(&chars, index) {
                    tokens.push(token);
                    index = next;
                } else {
                    tokens.push(Token::Literal('['));
                    index += 1;
                }
            }
            ch => {
                tokens.push(Token::Literal(ch));
                index += 1;
            }
        }
    }
    tokens
}

fn parse_class(chars: &[char], start: usize) -> Option<(Token, usize)> {
    let mut index = start + 1;
    if index >= chars.len() {
        return None;
    }
    let negated = chars[index] == '!' || chars[index] == '^';
    if negated {
        index += 1;
    }
    let content_start = index;
    let mut close = None;
    let mut scan = index;
    while scan < chars.len() {
        if chars[scan] == ']' && scan > content_start {
            close = Some(scan);
            break;
        }
        scan += 1;
    }
    let close = close?;
    let content = &chars[content_start..close];
    let mut items = Vec::new();
    let mut cursor = 0usize;
    while cursor < content.len() {
        if cursor + 2 < content.len() && content[cursor + 1] == '-' && content[cursor + 2] != ']' {
            items.push(ClassItem::Range(content[cursor], content[cursor + 2]));
            cursor += 3;
        } else {
            items.push(ClassItem::Char(content[cursor]));
            cursor += 1;
        }
    }
    if items.is_empty() {
        return None;
    }
    Some((Token::Class { negated, items }, close + 1))
}

fn wildcard_tokens_match(tokens: &[Token], text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let mut current = vec![false; chars.len() + 1];
    current[0] = true;
    for token in tokens {
        let mut next = vec![false; chars.len() + 1];
        if matches!(token, Token::Star) {
            next[0] = current[0];
            for at in 1..=chars.len() {
                next[at] = current[at] || next[at - 1];
            }
        } else {
            for at in 0..chars.len() {
                if current[at] && token.matches(chars[at]) {
                    next[at + 1] = true;
                }
            }
        }
        current = next;
    }
    current[chars.len()]
}

fn relative_components(relative: &Path) -> Vec<String> {
    relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect()
}

fn segments_match(pattern: &[PatternSegment], path: &[String]) -> bool {
    let mut memo: Vec<Vec<Option<bool>>> = vec![vec![None; path.len() + 1]; pattern.len() + 1];
    segments_match_at(pattern, path, 0, 0, &mut memo)
}

fn segments_match_at(
    pattern: &[PatternSegment],
    path: &[String],
    pattern_index: usize,
    path_index: usize,
    memo: &mut [Vec<Option<bool>>],
) -> bool {
    if let Some(answer) = memo[pattern_index][path_index] {
        return answer;
    }
    let answer = if pattern_index == pattern.len() {
        path_index == path.len()
    } else if pattern[pattern_index].double_star {
        segments_match_at(pattern, path, pattern_index + 1, path_index, memo)
            || (path_index < path.len()
                && segments_match_at(pattern, path, pattern_index, path_index + 1, memo))
    } else if path_index < path.len() && pattern[pattern_index].matches(&path[path_index]) {
        segments_match_at(pattern, path, pattern_index + 1, path_index + 1, memo)
    } else {
        false
    };
    memo[pattern_index][path_index] = Some(answer);
    answer
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            static N: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "rustpad-t039-{tag}-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn join(&self, relative: &str) -> PathBuf {
            self.0.join(relative)
        }

        fn write(&self, relative: &str, bytes: &[u8]) -> PathBuf {
            let path = self.join(relative);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&path, bytes).unwrap();
            path
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn names(result: &WalkResult, root: &Path) -> Vec<String> {
        let mut names: Vec<String> = result
            .paths()
            .map(|path| {
                path.strip_prefix(root)
                    .unwrap_or(path)
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        names.sort();
        names
    }

    fn reason_for<'a>(result: &'a WalkResult, path: &Path) -> Option<&'a SkipReason> {
        result
            .skipped
            .iter()
            .find(|skipped| skipped.path == path)
            .map(|skipped| &skipped.reason)
    }

    #[test]
    fn t039_glob_masks_and_exclusions_cover_names_and_relative_paths() {
        let basename = CompiledPattern::new("*.rs");
        assert!(basename.matches("main.rs", Path::new("src/main.rs")));
        assert!(!basename.matches("main.txt", Path::new("src/main.txt")));

        let nested = CompiledPattern::new("src/**/*.rs");
        assert!(nested.matches("lib.rs", Path::new("src/lib.rs")));
        assert!(nested.matches("a.rs", Path::new("src/deep/a.rs")));
        assert!(!nested.matches("a.rs", Path::new("other/deep/a.rs")));

        let class = CompiledPattern::new("[!a-c]?.txt");
        assert!(class.matches("d1.txt", Path::new("d1.txt")));
        assert!(!class.matches("a1.txt", Path::new("a1.txt")));
        assert!(!class.matches("d12.txt", Path::new("d12.txt")));
    }

    #[cfg(unix)]
    #[test]
    fn t039_directory_fixture_produces_expected_set_and_diagnostics_once() {
        use rustpad_storage::Encoding;

        let scratch = Scratch::new("fixture");
        let root = scratch.path();
        scratch.write("keep.rs", b"fn keep() {}\n");
        scratch.write("notes.txt", b"notes\n");
        scratch.write(".secret.rs", b"hidden\n");
        scratch.write("blob.bin", b"abc\0def");
        scratch.write("bad.rs", b"ok\xFFbad");
        scratch.write("huge.rs", &vec![b'x'; 512]);
        scratch.write("skip.rs", b"excluded\n");
        scratch.write("nested/deep.rs", b"deep\n");
        scratch.write("nested/skip.rs", b"excluded nested\n");
        scratch.write("nested/ignored.toml", b"masked\n");
        scratch.write("vendor/third.rs", b"vendored\n");
        // UTF-16 LE with BOM must be accepted by the storage encoding rules.
        let utf16 = Encoding::Utf16LeBom.encode("utf-16 text\n");
        scratch.write("utf16.rs", &utf16);

        let options = WalkOptions::default()
            .with_file_masks(["*.rs", "*.txt"])
            .with_exclusions(["skip.rs", "vendor"])
            .with_max_file_size(Some(256));
        // Duplicate and overlapping roots: every candidate must appear once.
        let roots = [
            root.to_path_buf(),
            root.to_path_buf(),
            scratch.join("nested"),
            scratch.join("keep.rs"),
        ];
        let cancel = Cancellation::default();
        let result = walk(roots, &options, &cancel).unwrap();

        assert_eq!(
            names(&result, root),
            vec![
                "keep.rs".to_owned(),
                "nested/deep.rs".to_owned(),
                "notes.txt".to_owned(),
                "utf16.rs".to_owned(),
            ]
        );
        assert_eq!(result.errors.len(), 0, "{:?}", result.errors);
        assert!(result.duplicates_removed >= 2, "duplicates not counted");
        assert_eq!(result.directories_visited, 2);

        // Explicitly inspect each diagnostic category.
        assert_eq!(
            reason_for(&result, &scratch.join(".secret.rs")),
            Some(&SkipReason::Hidden)
        );
        assert_eq!(
            reason_for(&result, &scratch.join("blob.bin")),
            Some(&SkipReason::Binary)
        );
        assert!(matches!(
            reason_for(&result, &scratch.join("bad.rs")),
            Some(SkipReason::UnsupportedEncoding { .. })
        ));
        assert_eq!(
            reason_for(&result, &scratch.join("huge.rs")),
            Some(&SkipReason::TooLarge {
                size: 512,
                limit: 256
            })
        );
        assert_eq!(
            reason_for(&result, &scratch.join("skip.rs")),
            Some(&SkipReason::Excluded)
        );
        assert_eq!(
            reason_for(&result, &scratch.join("nested/skip.rs")),
            Some(&SkipReason::Excluded)
        );
        assert_eq!(
            reason_for(&result, &scratch.join("vendor")),
            Some(&SkipReason::Excluded)
        );
        assert_eq!(
            reason_for(&result, &scratch.join("notes.txt")),
            None,
            "notes.txt matches a mask and is a candidate"
        );
        // notes.txt actually matches *.txt; nested/ignored.toml was mask-skipped.
        assert_eq!(
            reason_for(&result, &scratch.join("nested/ignored.toml")),
            Some(&SkipReason::NotMatchingMask)
        );
        assert_eq!(result.skipped_count(), 8);
        assert_eq!(result.error_count(), 0);

        // Hidden files/directories can be enabled explicitly.
        let with_hidden = WalkOptions::default()
            .with_include_hidden(true)
            .with_exclusions(["skip.rs", "vendor"])
            .with_max_file_size(Some(1024));
        let second = walk([root], &with_hidden, &cancel).unwrap();
        let hidden_names = names(&second, root);
        assert!(hidden_names.contains(&".secret.rs".to_owned()));
        assert!(!hidden_names.contains(&"blob.bin".to_owned()));
        assert!(!hidden_names.contains(&"skip.rs".to_owned()));
    }

    #[cfg(unix)]
    #[test]
    fn t039_unreadable_paths_and_broken_links_are_reported_explicitly() {
        use std::os::unix::fs::symlink;

        let scratch = Scratch::new("errors");
        let root = scratch.path();
        scratch.write("visible.rs", b"ok\n");
        let dangling = scratch.join("dangling.rs");
        symlink(scratch.join("does-not-exist.rs"), &dangling).unwrap();

        let cancel = Cancellation::default();
        let missing = scratch.join("missing-directory");
        let result = walk(
            [root.to_path_buf(), missing.clone()],
            &WalkOptions::default(),
            &cancel,
        )
        .unwrap();
        assert_eq!(names(&result, root), vec!["visible.rs".to_owned()]);
        assert_eq!(
            reason_for(&result, &dangling),
            Some(&SkipReason::BrokenSymlink)
        );
        let error = result
            .errors
            .iter()
            .find(|error| error.path == missing)
            .expect("missing root must be reported as an error");
        assert_eq!(error.kind, io::ErrorKind::NotFound);

        // A directory the process cannot read is an error, not a fatal walk.
        // Root bypasses permissions on some systems, so only assert when the
        // OS actually enforces the mode.
        let locked = scratch.join("locked");
        fs::create_dir_all(&locked).unwrap();
        scratch.write("locked/inner.rs", b"inner\n");
        let mut permissions = fs::metadata(&locked).unwrap().permissions();
        use std::os::unix::fs::PermissionsExt;
        permissions.set_mode(0o000);
        fs::set_permissions(&locked, permissions).unwrap();
        let accessible = fs::read_dir(&locked).is_ok();
        let locked_result = walk([locked.clone()], &WalkOptions::default(), &cancel).unwrap();
        let mut restore = fs::metadata(&locked).unwrap().permissions();
        restore.set_mode(0o700);
        fs::set_permissions(&locked, restore).unwrap();
        if !accessible {
            assert!(locked_result
                .errors
                .iter()
                .any(|error| error.path == locked));
            assert!(locked_result.candidates.is_empty());
        }
    }

    #[cfg(unix)]
    #[test]
    fn t039_symlink_directories_cycles_and_aliases_are_bounded() {
        use std::os::unix::fs::symlink;

        let scratch = Scratch::new("links");
        let root = scratch.join("root");
        fs::create_dir_all(&root).unwrap();
        scratch.write("root/real.rs", b"real\n");
        scratch.write("outside/shared.rs", b"shared\n");
        scratch.write("shared-target/in-shared.rs", b"in shared\n");
        // A file symlink outside the root points at another file: it should be
        // deduplicated by identity.
        let file_alias = scratch.join("root/alias.rs");
        symlink(scratch.join("root/real.rs"), &file_alias).unwrap();
        // A file symlink to a target outside the root is followed as a file.
        let external_file = scratch.join("root/external.rs");
        symlink(scratch.join("outside/shared.rs"), &external_file).unwrap();
        // Directory symlink to a sibling directory and a cycle back to the root.
        symlink(
            scratch.join("shared-target"),
            scratch.join("root/shared-dir"),
        )
        .unwrap();
        symlink(&root, scratch.join("root/loop")).unwrap();
        symlink(scratch.join("missing"), scratch.join("root/broken")).unwrap();

        let cancel = Cancellation::default();
        let options = WalkOptions::default();
        let result = walk([root.clone()], &options, &cancel).unwrap();
        let listed = names(&result, &root);
        assert_eq!(
            listed
                .iter()
                .filter(|name| *name == "real.rs" || *name == "alias.rs")
                .count(),
            1,
            "alias to real.rs must appear once: {listed:?}"
        );
        assert!(listed.contains(&"external.rs".to_owned()));
        assert!(!listed.contains(&"shared-dir/in-shared.rs".to_owned()));
        assert!(!listed.contains(&"loop/real.rs".to_owned()));
        assert_eq!(
            reason_for(&result, &scratch.join("root/shared-dir")),
            Some(&SkipReason::SymlinkDirectory)
        );
        assert_eq!(
            reason_for(&result, &scratch.join("root/loop")),
            Some(&SkipReason::SymlinkDirectory)
        );
        assert_eq!(
            reason_for(&result, &scratch.join("root/broken")),
            Some(&SkipReason::BrokenSymlink)
        );
        assert_eq!(result.errors.len(), 0, "{:?}", result.errors);

        // Following symlinks traverses external directories but stops at the
        // cycle instead of recursing forever; each file still appears once.
        let followed_options = WalkOptions::default().with_follow_symlinks(true);
        let followed = walk([root.clone()], &followed_options, &cancel).unwrap();
        let followed_names = names(&followed, &root);
        assert!(followed_names.contains(&"shared-dir/in-shared.rs".to_owned()));
        assert_eq!(
            followed_names
                .iter()
                .filter(|name| *name == "shared-dir/in-shared.rs")
                .count(),
            1
        );
        assert_eq!(
            reason_for(&followed, &scratch.join("root/loop")),
            Some(&SkipReason::SymlinkCycle {
                target: fs::canonicalize(&root).unwrap()
            })
        );
        assert!(!followed_names.iter().any(|name| name.starts_with("loop/")));
    }

    #[test]
    fn t039_recursion_can_be_disabled_and_depth_is_bounded() {
        let scratch = Scratch::new("depth");
        scratch.write("top.rs", b"top\n");
        scratch.write("one/mid.rs", b"mid\n");
        scratch.write("one/two/deep.rs", b"deep\n");
        let cancel = Cancellation::default();

        let flat = walk(
            [scratch.path()],
            &WalkOptions::default().with_recursive(false),
            &cancel,
        )
        .unwrap();
        assert_eq!(names(&flat, scratch.path()), vec!["top.rs".to_owned()]);
        assert_eq!(
            reason_for(&flat, &scratch.join("one")),
            Some(&SkipReason::DepthLimit)
        );

        let shallow = walk(
            [scratch.path()],
            &WalkOptions::default().with_max_depth(Some(1)),
            &cancel,
        )
        .unwrap();
        assert_eq!(
            names(&shallow, scratch.path()),
            vec!["one/mid.rs".to_owned(), "top.rs".to_owned()]
        );
        assert_eq!(
            reason_for(&shallow, &scratch.join("one/two")),
            Some(&SkipReason::DepthLimit)
        );
    }

    #[test]
    fn t039_cancellation_of_a_large_walk_is_prompt() {
        let scratch = Scratch::new("cancel");
        // A pre-cancelled walk does not touch the filesystem.
        let cancelled = Cancellation::default();
        cancelled.cancel();
        assert_eq!(
            walk([scratch.path()], &WalkOptions::default(), &cancelled),
            Err(SearchError::Cancelled)
        );

        let many = scratch.join("many");
        fs::create_dir_all(&many).unwrap();
        for index in 0..3000 {
            fs::write(many.join(format!("file-{index:04}.txt")), b"text\n").unwrap();
        }
        let cancel = Cancellation::default();
        let cancel_from_thread = cancel.clone();
        let root = scratch.path().to_path_buf();
        let handle = std::thread::spawn(move || {
            let started = Instant::now();
            let outcome = walk([root], &WalkOptions::default(), &cancel);
            (outcome, started.elapsed())
        });
        std::thread::sleep(Duration::from_millis(1));
        cancel_from_thread.cancel();
        let (outcome, elapsed) = handle.join().unwrap();
        assert_eq!(outcome, Err(SearchError::Cancelled));
        assert!(
            elapsed < Duration::from_secs(2),
            "cancelled walk took {elapsed:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn t039_binary_probe_is_bounded_and_tolerates_probe_boundary() {
        // A truncated UTF-8 probe ending mid-character is still searchable.
        let bytes = "abc\u{1F600}".as_bytes();
        let prefix = &bytes[..bytes.len() - 2];
        assert_eq!(check_probe(prefix, true), Ok(()));
        assert!(matches!(
            check_probe(prefix, false),
            Err(SkipReason::UnsupportedEncoding { .. })
        ));
        // A complete UTF-8 NUL byte marks binary; UTF-16 NUL bytes do not.
        assert_eq!(check_probe(b"a\0b", false), Err(SkipReason::Binary));
        let utf16 = Encoding::Utf16LeBom.encode("A");
        assert_eq!(check_probe(&utf16, false), Ok(()));
        // Truncated UTF-16 high surrogate at the probe boundary is tolerated.
        let high = [0xFF, 0xFE, 0x00, 0xD8];
        assert_eq!(check_probe(&high, true), Ok(()));
        assert!(matches!(
            check_probe(&high, false),
            Err(SkipReason::UnsupportedEncoding { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn t039_special_files_are_rejected_and_probe_honors_cancellation() {
        let scratch = Scratch::new("special");
        let fifo = scratch.join("pipe.rs");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("run mkfifo");
        assert!(status.success(), "mkfifo failed");

        let cancel = Cancellation::default();
        let started = Instant::now();
        let result = walk([scratch.path()], &WalkOptions::default(), &cancel).unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "walking past a FIFO stalled"
        );
        assert_eq!(
            reason_for(&result, &fifo),
            Some(&SkipReason::NotRegularFile)
        );
        assert!(result.candidates.is_empty());

        // Even if a path is replaced after inspection, opening/probing it must
        // not block and the descriptor metadata must reject the special file.
        let started = Instant::now();
        let direct = read_probe(
            &fifo,
            Some(DEFAULT_MAX_FILE_SIZE),
            DEFAULT_BINARY_PROBE_BYTES,
            &cancel,
        );
        assert!(matches!(
            direct,
            Err(ProbeError::Skip(SkipReason::NotRegularFile))
        ));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "probing a FIFO stalled"
        );

        let data = scratch.write("data.rs", b"text\n");
        let cancelled = Cancellation::default();
        cancelled.cancel();
        assert!(matches!(
            read_probe(
                &data,
                Some(DEFAULT_MAX_FILE_SIZE),
                DEFAULT_BINARY_PROBE_BYTES,
                &cancelled
            ),
            Err(ProbeError::Cancelled)
        ));
        assert_eq!(
            walk([scratch.path()], &WalkOptions::default(), &cancelled),
            Err(SearchError::Cancelled)
        );
    }
}
