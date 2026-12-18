//! Bounded, lazy folder enumeration and the GTK-independent workspace tree
//! model for the folder browser (T062).
//!
//! Every directory is read one level at a time. Enumeration is deliberately
//! bounded in three ways so a folder containing many or unusual entries cannot
//! produce unbounded I/O or widget work:
//!
//! * at most [`EnumerationOptions::max_entries`] visible entries are collected
//!   per directory;
//! * after [`EnumerationOptions::max_scanned`] directory records the scan stops
//!   even if the remaining records are hidden or skipped;
//! * the flattened tree stops at [`EnumerationOptions::max_visible_rows`] rows
//!   and at [`EnumerationOptions::max_depth`] directory levels.
//!
//! Hidden files (names beginning with `.`) are skipped unless requested. The
//! explicitly selected root is always allowed even when its basename is hidden.
//! Symlinks are classified without recursively following directories, and a
//! directory expansion that would resolve to an ancestor (a symlink cycle) is
//! rejected with [`WorkspaceError::SymlinkLoop`]. Missing, non-directory and
//! special paths return typed errors instead of panicking or hanging.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use rustpad_search::Cancellation;

/// Default maximum number of entries returned for one directory.
pub const DEFAULT_MAX_ENTRIES: usize = 1024;
/// Default maximum number of raw directory records inspected per listing.
pub const DEFAULT_MAX_SCANNED_ENTRIES: usize = 8 * 1024;
/// Default maximum directory depth below the root.
pub const DEFAULT_MAX_DEPTH: usize = 64;
/// Default maximum number of rows produced by a flattened tree view.
pub const DEFAULT_MAX_VISIBLE_ROWS: usize = 4096;

/// How an entry behaves in the folder browser.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EntryKind {
    /// A real directory (or the explicitly selected root).
    Directory,
    /// A symlink that resolves to a directory.
    SymlinkDirectory,
    /// A regular file.
    File,
    /// A symlink that resolves to a regular file.
    SymlinkFile,
    /// A symlink whose target is missing.
    BrokenSymlink,
    /// A symlink whose resolution loops or points back to an ancestor.
    SymlinkLoop,
    /// A socket, FIFO, device or other special entry. It is shown but never
    /// opened or expanded.
    Other,
}

impl EntryKind {
    pub fn is_directory(self) -> bool {
        matches!(self, Self::Directory | Self::SymlinkDirectory)
    }

    pub fn is_file(self) -> bool {
        matches!(self, Self::File | Self::SymlinkFile)
    }

    pub fn is_symlink(self) -> bool {
        matches!(
            self,
            Self::SymlinkDirectory | Self::SymlinkFile | Self::BrokenSymlink | Self::SymlinkLoop
        )
    }

    /// Whether the entry can be opened in a tab.
    pub fn is_openable(self) -> bool {
        self.is_file()
    }

    /// Whether the entry can be expanded (or collapsed) in the tree.
    pub fn is_expandable(self) -> bool {
        self.is_directory()
    }
}

/// One entry immediately inside a listed directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectoryEntry {
    pub path: PathBuf,
    pub name: String,
    pub kind: EntryKind,
    pub hidden: bool,
}

/// Result of listing one directory level.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectoryListing {
    pub path: PathBuf,
    pub entries: Vec<DirectoryEntry>,
    /// True when the entry/scanned bound stopped enumeration early.
    pub truncated: bool,
    /// Number of raw directory records inspected.
    pub scanned: usize,
    /// Hidden entries skipped because hidden files were not requested.
    pub hidden_skipped: usize,
    /// Non-fatal per-entry problems (for example an entry that vanished while
    /// it was being classified).
    pub warnings: Vec<String>,
}

/// File enumeration safeguards and visibility options.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnumerationOptions {
    pub include_hidden: bool,
    pub max_entries: usize,
    pub max_scanned: usize,
    pub max_depth: usize,
    pub max_visible_rows: usize,
}

impl Default for EnumerationOptions {
    fn default() -> Self {
        Self {
            include_hidden: false,
            max_entries: DEFAULT_MAX_ENTRIES,
            max_scanned: DEFAULT_MAX_SCANNED_ENTRIES,
            max_depth: DEFAULT_MAX_DEPTH,
            max_visible_rows: DEFAULT_MAX_VISIBLE_ROWS,
        }
    }
}

impl EnumerationOptions {
    pub fn with_include_hidden(mut self, include_hidden: bool) -> Self {
        self.include_hidden = include_hidden;
        self
    }

    pub fn with_max_entries(mut self, max_entries: usize) -> Self {
        self.max_entries = max_entries.max(1);
        self
    }

    pub fn with_max_scanned(mut self, max_scanned: usize) -> Self {
        self.max_scanned = max_scanned.max(1);
        self
    }

    pub fn with_max_depth(mut self, max_depth: usize) -> Self {
        self.max_depth = max_depth;
        self
    }

    pub fn with_max_visible_rows(mut self, max_visible_rows: usize) -> Self {
        self.max_visible_rows = max_visible_rows.max(1);
        self
    }
}

/// Typed failures of folder listing, expansion, reveal and open validation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkspaceError {
    NotFound(PathBuf),
    NotDirectory(PathBuf),
    NotFile(PathBuf),
    PermissionDenied(PathBuf),
    SymlinkLoop(PathBuf),
    DepthLimit(PathBuf),
    OutsideRoot(PathBuf),
    NoActiveFile,
    Cancelled,
    Io { path: PathBuf, message: String },
}

impl fmt::Display for WorkspaceError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(path) => write!(out, "path not found: {}", path.display()),
            Self::NotDirectory(path) => write!(out, "not a directory: {}", path.display()),
            Self::NotFile(path) => write!(out, "not a regular file: {}", path.display()),
            Self::PermissionDenied(path) => {
                write!(out, "permission denied: {}", path.display())
            }
            Self::SymlinkLoop(path) => {
                write!(out, "symbolic link loop at {}", path.display())
            }
            Self::DepthLimit(path) => {
                write!(out, "folder depth limit reached at {}", path.display())
            }
            Self::OutsideRoot(path) => {
                write!(
                    out,
                    "path is outside the folder workspace: {}",
                    path.display()
                )
            }
            Self::NoActiveFile => out.write_str("no active file to reveal"),
            Self::Cancelled => out.write_str("folder listing cancelled"),
            Self::Io { path, message } => write!(out, "{}: {message}", path.display()),
        }
    }
}

impl std::error::Error for WorkspaceError {}

/// Lexically normalize an absolute path without touching the filesystem.
/// Relative paths are resolved against the current directory.
pub fn normalize_absolute(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(path),
            Err(_) => path.to_path_buf(),
        }
    };
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                let can_pop = out
                    .components()
                    .next_back()
                    .is_some_and(|last| matches!(last, Component::Normal(_)));
                if can_pop {
                    out.pop();
                } else if !out.is_absolute() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

fn is_hidden_name(name: &str) -> bool {
    name.starts_with('.')
}

fn is_loop_error(error: &io::Error) -> bool {
    #[cfg(unix)]
    {
        // ELOOP on Linux is 40 and on macOS is 62. Ubuntu is the target, and
        // the raw check covers platforms where the error kind is still Other.
        if matches!(error.raw_os_error(), Some(40) | Some(62)) {
            return true;
        }
    }
    let text = error.to_string().to_ascii_lowercase();
    text.contains("too many levels of symbolic links")
        || text.contains("symbolic link loop")
        || text.contains("filesystem loop")
}

fn map_io(path: &Path, error: io::Error) -> WorkspaceError {
    if is_loop_error(&error) {
        return WorkspaceError::SymlinkLoop(path.to_path_buf());
    }
    match error.kind() {
        io::ErrorKind::NotFound => WorkspaceError::NotFound(path.to_path_buf()),
        io::ErrorKind::PermissionDenied => WorkspaceError::PermissionDenied(path.to_path_buf()),
        _ => WorkspaceError::Io {
            path: path.to_path_buf(),
            message: error.to_string(),
        },
    }
}

/// Validate that `path` resolves to a directory and does not resolve to one
/// of its own lexical ancestors (a symlink cycle).
fn verify_directory(path: &Path) -> Result<PathBuf, WorkspaceError> {
    let metadata = fs::metadata(path).map_err(|error| map_io(path, error))?;
    if !metadata.is_dir() {
        return Err(WorkspaceError::NotDirectory(path.to_path_buf()));
    }
    let canonical = fs::canonicalize(path).map_err(|error| map_io(path, error))?;
    let mut ancestor = path.parent();
    while let Some(parent) = ancestor {
        if parent.as_os_str().is_empty() {
            break;
        }
        if fs::canonicalize(parent).is_ok_and(|parent_canonical| parent_canonical == canonical) {
            return Err(WorkspaceError::SymlinkLoop(path.to_path_buf()));
        }
        ancestor = parent.parent();
    }
    Ok(canonical)
}

/// List one directory level under the configured bounds.
///
/// Directories sort before files, with case-insensitive names and a lexical
/// path tie-breaker. Symlinked directories are classified but never followed
/// recursively here; expanding them later performs the cycle check.
pub fn list_directory(
    path: &Path,
    options: &EnumerationOptions,
) -> Result<DirectoryListing, WorkspaceError> {
    list_directory_cancellable(path, options, &Cancellation::default())
}

/// List one directory level under the configured bounds, checking
/// `cancellation` throughout iteration so a cancelled folder panel job stops
/// promptly instead of finishing a large directory scan.
pub fn list_directory_cancellable(
    path: &Path,
    options: &EnumerationOptions,
    cancellation: &Cancellation,
) -> Result<DirectoryListing, WorkspaceError> {
    if cancellation.is_cancelled() {
        return Err(WorkspaceError::Cancelled);
    }
    let path = normalize_absolute(path);
    verify_directory(&path)?;
    if cancellation.is_cancelled() {
        return Err(WorkspaceError::Cancelled);
    }
    let reader = fs::read_dir(&path).map_err(|error| map_io(&path, error))?;
    let max_entries = options.max_entries.max(1);
    let max_scanned = options.max_scanned.max(max_entries);

    let mut entries = Vec::new();
    let mut warnings = Vec::new();
    let mut scanned = 0usize;
    let mut hidden_skipped = 0usize;
    let mut truncated = false;

    for item in reader {
        if cancellation.is_cancelled() {
            return Err(WorkspaceError::Cancelled);
        }
        if scanned >= max_scanned {
            truncated = true;
            break;
        }
        scanned += 1;
        let entry = match item {
            Ok(entry) => entry,
            Err(error) => {
                warnings.push(error.to_string());
                continue;
            }
        };
        let name_os = entry.file_name();
        let name = name_os.to_string_lossy().into_owned();
        let hidden = is_hidden_name(&name);
        if hidden && !options.include_hidden {
            hidden_skipped += 1;
            continue;
        }
        let entry_path = entry.path();
        if cancellation.is_cancelled() {
            return Err(WorkspaceError::Cancelled);
        }
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(error) => {
                warnings.push(format!("{}: {error}", entry_path.display()));
                continue;
            }
        };
        let kind = if file_type.is_symlink() {
            match fs::metadata(&entry_path) {
                Ok(metadata) if metadata.is_dir() => EntryKind::SymlinkDirectory,
                Ok(metadata) if metadata.is_file() => EntryKind::SymlinkFile,
                Ok(_) => EntryKind::Other,
                Err(error) if is_loop_error(&error) => EntryKind::SymlinkLoop,
                Err(_) => EntryKind::BrokenSymlink,
            }
        } else if file_type.is_dir() {
            EntryKind::Directory
        } else if file_type.is_file() {
            EntryKind::File
        } else {
            EntryKind::Other
        };
        entries.push(DirectoryEntry {
            path: entry_path,
            name,
            kind,
            hidden,
        });
    }
    if cancellation.is_cancelled() {
        return Err(WorkspaceError::Cancelled);
    }

    entries.sort_by(|a, b| {
        let rank = |kind: EntryKind| match kind {
            EntryKind::Directory | EntryKind::SymlinkDirectory => 0,
            EntryKind::File | EntryKind::SymlinkFile => 1,
            EntryKind::BrokenSymlink | EntryKind::SymlinkLoop => 2,
            EntryKind::Other => 3,
        };
        rank(a.kind)
            .cmp(&rank(b.kind))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.path.cmp(&b.path))
    });
    // Keep the globally first entries in display order, not merely the first
    // records the filesystem happened to return. The scan itself stays
    // bounded by `max_scanned`.
    if entries.len() > max_entries {
        entries.truncate(max_entries);
        truncated = true;
    }
    if cancellation.is_cancelled() {
        return Err(WorkspaceError::Cancelled);
    }

    Ok(DirectoryListing {
        path,
        entries,
        truncated,
        scanned,
        hidden_skipped,
        warnings,
    })
}

/// Validate a path for opening in a tab. Missing paths, directories, special
/// files and symlink loops return a typed error without touching any buffer.
pub fn check_openable(path: &Path) -> Result<(), WorkspaceError> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(()),
        Ok(metadata) if metadata.is_dir() => Err(WorkspaceError::NotDirectory(path.to_path_buf())),
        Ok(_) => Err(WorkspaceError::NotFile(path.to_path_buf())),
        Err(error) => Err(map_io(path, error)),
    }
}

#[derive(Clone, Debug, Default)]
struct DirNode {
    listing: Option<DirectoryListing>,
    loading: bool,
    error: Option<String>,
}

/// One flattened, visible tree row produced by [`FolderModel::visible_rows`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VisibleRow {
    pub path: PathBuf,
    pub name: String,
    pub depth: usize,
    pub kind: EntryKind,
    pub hidden: bool,
    pub expanded: bool,
    pub loading: bool,
    pub error: Option<String>,
    /// True when this entry's directory has at least one displayable child in
    /// its last listing (the browser can still expand any directory lazily).
    pub has_children: bool,
}

/// Lazy folder tree model. It never reads the filesystem from `visible_rows`;
/// callers decide whether to use the synchronous helpers (tests, small tools)
/// or feed results from background workers into [`FolderModel::begin_load`]
/// and [`FolderModel::apply_load`] (the GTK panel).
#[derive(Clone, Debug)]
pub struct FolderModel {
    root: PathBuf,
    options: EnumerationOptions,
    nodes: BTreeMap<PathBuf, DirNode>,
    expanded: BTreeSet<PathBuf>,
    selected: Option<PathBuf>,
}

/// Convenience alias used by callers that name the model after the ticket.
pub type WorkspaceModel = FolderModel;

impl FolderModel {
    pub fn new(root: impl AsRef<Path>) -> Self {
        Self::with_options(root, EnumerationOptions::default())
    }

    pub fn with_options(root: impl AsRef<Path>, options: EnumerationOptions) -> Self {
        let root = normalize_absolute(root.as_ref());
        let mut expanded = BTreeSet::new();
        expanded.insert(root.clone());
        let mut nodes = BTreeMap::new();
        nodes.insert(root.clone(), DirNode::default());
        Self {
            root,
            options,
            nodes,
            expanded,
            selected: None,
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Change the folder shown by this model. The new root must be an
    /// existing directory; cached listings, expansion state and selection
    /// from the previous folder are discarded.
    pub fn set_root(&mut self, root: impl AsRef<Path>) -> Result<(), WorkspaceError> {
        let root = normalize_absolute(root.as_ref());
        match fs::metadata(&root) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(WorkspaceError::NotDirectory(root)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(WorkspaceError::NotFound(root))
            }
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                return Err(WorkspaceError::PermissionDenied(root))
            }
            Err(error) => {
                return Err(WorkspaceError::Io {
                    path: root,
                    message: error.to_string(),
                })
            }
        }
        self.root = root.clone();
        self.nodes.clear();
        self.nodes.insert(root.clone(), DirNode::default());
        self.expanded.clear();
        self.expanded.insert(root);
        self.selected = None;
        Ok(())
    }

    pub fn options(&self) -> &EnumerationOptions {
        &self.options
    }

    pub fn include_hidden(&self) -> bool {
        self.options.include_hidden
    }

    pub fn set_options(&mut self, options: EnumerationOptions) {
        let hidden_changed = self.options.include_hidden != options.include_hidden;
        self.options = options;
        if hidden_changed && self.options.include_hidden {
            self.invalidate();
        }
    }

    /// Update the hidden-files option without doing filesystem I/O. The panel
    /// uses this before scheduling background reloads.
    pub fn set_include_hidden_lazy(&mut self, include_hidden: bool) {
        if self.options.include_hidden == include_hidden {
            return;
        }
        self.options.include_hidden = include_hidden;
        // Turning hidden entries on requires new listings that include them.
        // Turning them off can filter the cached listings immediately.
        if include_hidden {
            self.invalidate();
        }
    }

    /// Update the hidden-files option and synchronously reload every currently
    /// loaded directory so the tree is immediately consistent.
    pub fn set_include_hidden(&mut self, include_hidden: bool) {
        if self.options.include_hidden == include_hidden {
            return;
        }
        let dirs = self.expanded_or_loaded_directories();
        self.options.include_hidden = include_hidden;
        self.invalidate();
        for directory in dirs {
            let _ = self.load_sync_node(&directory);
        }
    }

    pub fn is_expanded(&self, path: &Path) -> bool {
        self.expanded.contains(&normalize_absolute(path))
    }

    pub fn is_loading(&self, path: &Path) -> bool {
        self.nodes
            .get(&normalize_absolute(path))
            .is_some_and(|node| node.loading)
    }

    pub fn is_any_loading(&self) -> bool {
        self.nodes.values().any(|node| node.loading)
    }

    pub fn error_for(&self, path: &Path) -> Option<String> {
        self.nodes
            .get(&normalize_absolute(path))
            .and_then(|node| node.error.clone())
    }

    pub fn root_error(&self) -> Option<String> {
        self.error_for(&self.root)
    }

    pub fn listing_for(&self, path: &Path) -> Option<&DirectoryListing> {
        self.nodes
            .get(&normalize_absolute(path))
            .and_then(|node| node.listing.as_ref())
    }

    pub fn selected(&self) -> Option<&Path> {
        self.selected.as_deref()
    }

    pub fn select(&mut self, path: Option<&Path>) {
        self.selected = path.map(normalize_absolute);
    }

    /// Drop all cached listings and errors, preserving the expanded set and the
    /// selection. The root node is recreated so it can be loaded again.
    pub fn invalidate(&mut self) {
        self.nodes.clear();
        self.nodes.insert(self.root.clone(), DirNode::default());
        self.expanded.insert(self.root.clone());
    }

    /// Expanded directories plus any directory with a cached listing, sorted
    /// root-first and then shallowest-first so reloads populate parents before
    /// children.
    pub fn expanded_or_loaded_directories(&self) -> Vec<PathBuf> {
        let mut dirs: BTreeSet<PathBuf> = self.expanded.clone();
        for (path, node) in &self.nodes {
            if node.listing.is_some() {
                dirs.insert(path.clone());
            }
        }
        let mut dirs: Vec<PathBuf> = dirs.into_iter().collect();
        dirs.sort_by(|a, b| {
            let depth = |path: &Path| path.components().count();
            depth(a).cmp(&depth(b)).then_with(|| a.cmp(b))
        });
        dirs
    }

    /// Expanded directories in root-first ordering.
    pub fn expanded_directories(&self) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = self
            .expanded
            .iter()
            .filter(|path| path.starts_with(&self.root))
            .cloned()
            .collect();
        dirs.sort_by(|a, b| {
            let depth = |path: &Path| path.components().count();
            depth(a).cmp(&depth(b)).then_with(|| a.cmp(b))
        });
        dirs
    }

    fn resolve_under_root(&self, path: &Path) -> Result<PathBuf, WorkspaceError> {
        let normalized = normalize_absolute(path);
        if normalized.starts_with(&self.root) {
            return Ok(normalized);
        }
        // A tab opened through a symlinked spelling may have a canonical path
        // while the workspace root keeps the selected spelling. Accept that
        // only when the canonical target is actually below the canonical root.
        let canonical_match = fs::canonicalize(&normalized)
            .ok()
            .zip(fs::canonicalize(&self.root).ok())
            .and_then(|(canonical_path, canonical_root)| {
                canonical_path
                    .strip_prefix(&canonical_root)
                    .ok()
                    .map(|relative| self.root.join(relative))
            });
        if let Some(mapped) = canonical_match {
            return Ok(mapped);
        }
        Err(WorkspaceError::OutsideRoot(normalized))
    }

    fn relative_depth(&self, path: &Path) -> usize {
        path.strip_prefix(&self.root)
            .map(|relative| relative.components().count())
            .unwrap_or(0)
    }

    fn record_error(&mut self, path: &Path, error: &WorkspaceError) {
        let node = self.nodes.entry(path.to_path_buf()).or_default();
        node.listing = None;
        node.loading = false;
        node.error = Some(error.to_string());
        if path != self.root {
            self.expanded.remove(path);
        }
    }

    fn load_sync_node(&mut self, path: &Path) -> Result<(), WorkspaceError> {
        let path = self.resolve_under_root(path)?;
        let depth = self.relative_depth(&path);
        if depth > self.options.max_depth {
            let error = WorkspaceError::DepthLimit(path.clone());
            self.record_error(&path, &error);
            return Err(error);
        }
        match list_directory(&path, &self.options) {
            Ok(listing) => {
                let node = self.nodes.entry(path.clone()).or_default();
                node.listing = Some(listing);
                node.loading = false;
                node.error = None;
                self.expanded.insert(path);
                Ok(())
            }
            Err(error) => {
                self.record_error(&path, &error);
                Err(error)
            }
        }
    }

    /// Synchronously load and expand one directory. Prefer the panel's async
    /// `expand_path` in GTK code; this helper is for tests and small tools.
    pub fn expand(&mut self, path: &Path) -> Result<(), WorkspaceError> {
        self.load_sync_node(path)
    }

    /// Mark a directory expanded and loading before a background enumeration.
    /// Returns the normalized path to pass to [`FolderModel::apply_load`].
    pub fn begin_load(&mut self, path: &Path) -> Result<PathBuf, WorkspaceError> {
        let path = self.resolve_under_root(path)?;
        let depth = self.relative_depth(&path);
        if depth > self.options.max_depth {
            return Err(WorkspaceError::DepthLimit(path));
        }
        let node = self.nodes.entry(path.clone()).or_default();
        node.loading = true;
        node.error = None;
        self.expanded.insert(path.clone());
        Ok(path)
    }

    /// Apply the result of one background enumeration. Returns the error text
    /// when loading failed, after recording it on the node.
    pub fn apply_load(
        &mut self,
        path: &Path,
        result: Result<DirectoryListing, WorkspaceError>,
    ) -> Option<String> {
        let path = normalize_absolute(path);
        match result {
            Ok(listing) => {
                let node = self.nodes.entry(path.clone()).or_default();
                node.listing = Some(listing);
                node.loading = false;
                node.error = None;
                self.expanded.insert(path);
                None
            }
            Err(error) => {
                let message = error.to_string();
                self.record_error(&path, &error);
                Some(message)
            }
        }
    }

    /// Clear a pending background load mark without applying any result.
    pub fn clear_loading(&mut self, path: &Path) {
        let path = normalize_absolute(path);
        if let Some(node) = self.nodes.get_mut(&path) {
            node.loading = false;
        }
    }

    pub fn collapse(&mut self, path: &Path) {
        let path = normalize_absolute(path);
        if path == self.root {
            return;
        }
        self.expanded.remove(&path);
        if let Some(node) = self.nodes.get_mut(&path) {
            node.loading = false;
        }
    }

    /// Synchronously reload all currently expanded/loaded directories.
    pub fn reload(&mut self) -> Result<(), WorkspaceError> {
        let dirs = self.expanded_or_loaded_directories();
        self.invalidate();
        let mut root_error = None;
        for directory in dirs {
            let result = self.load_sync_node(&directory);
            if directory == self.root && result.is_err() {
                root_error = result.err();
            }
        }
        match root_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// Flatten the currently loaded part of the tree into display rows. Hidden
    /// filtering is applied again here so toggling hidden files off can hide
    /// cached entries immediately without a reload.
    pub fn visible_rows(&self) -> Vec<VisibleRow> {
        let mut rows = Vec::new();
        let mut truncated = false;
        let mut active_dirs = BTreeSet::new();
        self.collect_rows(&self.root, 0, &mut rows, &mut truncated, &mut active_dirs);
        rows
    }

    fn collect_rows(
        &self,
        directory: &Path,
        depth: usize,
        rows: &mut Vec<VisibleRow>,
        truncated: &mut bool,
        active_dirs: &mut BTreeSet<PathBuf>,
    ) {
        if *truncated || rows.len() >= self.options.max_visible_rows {
            *truncated = true;
            return;
        }
        if !active_dirs.insert(directory.to_path_buf()) {
            return;
        }
        let Some(listing) = self
            .nodes
            .get(directory)
            .and_then(|node| node.listing.clone())
        else {
            active_dirs.remove(directory);
            return;
        };
        for entry in listing.entries {
            if rows.len() >= self.options.max_visible_rows {
                *truncated = true;
                break;
            }
            if entry.hidden && !self.options.include_hidden {
                continue;
            }
            let node = self.nodes.get(&entry.path);
            let loading = node.is_some_and(|node| node.loading);
            let error = node.and_then(|node| node.error.clone());
            let expanded = self.expanded.contains(&entry.path);
            let has_children = node
                .and_then(|node| node.listing.as_ref())
                .is_some_and(|listing| {
                    listing
                        .entries
                        .iter()
                        .any(|child| self.options.include_hidden || !child.hidden)
                });
            rows.push(VisibleRow {
                path: entry.path.clone(),
                name: entry.name,
                depth,
                kind: entry.kind,
                hidden: entry.hidden,
                expanded,
                loading,
                error,
                has_children,
            });
            if entry.kind.is_directory()
                && expanded
                && depth < self.options.max_depth
                && rows.len() < self.options.max_visible_rows
            {
                self.collect_rows(&entry.path, depth + 1, rows, truncated, active_dirs);
            }
        }
        active_dirs.remove(directory);
    }

    /// Expand every ancestor of `path` and select the target row. This is a
    /// synchronous, bounded operation; a missing target or a path outside the
    /// workspace is reported without changing the selection.
    pub fn reveal(&mut self, path: &Path) -> Result<(), WorkspaceError> {
        let target = self.resolve_under_root(path)?;
        if target == self.root {
            let root = self.root.clone();
            self.load_sync_node(&root)?;
            self.selected = None;
            return Ok(());
        }
        let relative = target
            .strip_prefix(&self.root)
            .map_err(|_| WorkspaceError::OutsideRoot(target.clone()))?
            .to_path_buf();
        let components: Vec<OsString> = relative
            .components()
            .filter_map(|component| match component {
                Component::Normal(name) => Some(name.to_os_string()),
                _ => None,
            })
            .collect();
        if components.is_empty() {
            return Err(WorkspaceError::NotFound(target));
        }

        let root = self.root.clone();
        self.load_sync_node(&root)?;
        let mut current = root;
        for (index, component) in components.iter().enumerate() {
            current.push(component);
            if index + 1 == components.len() {
                let parent = current
                    .parent()
                    .map(Path::to_path_buf)
                    .ok_or_else(|| WorkspaceError::NotFound(current.clone()))?;
                let kind = {
                    let listing = self
                        .nodes
                        .get(&parent)
                        .and_then(|node| node.listing.as_ref())
                        .ok_or_else(|| WorkspaceError::NotFound(current.clone()))?;
                    listing
                        .entries
                        .iter()
                        .find(|entry| entry.path == current)
                        .map(|entry| entry.kind)
                        .ok_or_else(|| WorkspaceError::NotFound(current.clone()))?
                };
                if kind.is_directory() {
                    self.load_sync_node(&current)?;
                } else if !kind.is_file() {
                    return Err(WorkspaceError::NotFile(current));
                }
                self.selected = Some(current);
                return Ok(());
            }
            let parent = current
                .parent()
                .map(Path::to_path_buf)
                .ok_or_else(|| WorkspaceError::NotFound(current.clone()))?;
            let kind = {
                let listing = self
                    .nodes
                    .get(&parent)
                    .and_then(|node| node.listing.as_ref())
                    .ok_or_else(|| WorkspaceError::NotFound(current.clone()))?;
                listing
                    .entries
                    .iter()
                    .find(|entry| entry.path == current)
                    .map(|entry| entry.kind)
                    .ok_or_else(|| WorkspaceError::NotFound(current.clone()))?
            };
            if !kind.is_directory() {
                return Err(WorkspaceError::NotDirectory(current));
            }
            self.load_sync_node(&current)?;
        }
        Err(WorkspaceError::NotFound(target))
    }
}
