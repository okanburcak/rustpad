//! Recent files and reopen-closed support (T057).
//!
//! * [`RecentFiles`] is a bounded, most-recent-first list of local files. Paths
//!   are normalized (relative paths become absolute and `.`/`..` are
//!   collapsed), deduplicated and persisted atomically to a private state file.
//!   Recording an already listed path moves it to the front. Every mutation is
//!   saved immediately when a store path is attached, so clearing history
//!   persists across restarts.
//! * Loading the list never touches the listed files, so missing entries cannot
//!   block startup. [`is_available`] checks one entry on demand,
//!   [`RecentFiles::remove`] forgets one entry and
//!   [`RecentFiles::remove_missing`] forgets every entry whose file is no longer
//!   a readable regular file.
//! * [`ReopenStack`] remembers closed files most-recent-first with the same
//!   deduplication and bound. [`Recents::reopen_closed_with`] skips unavailable
//!   closed entries and only records a file as reopened after the callback
//!   succeeds.
//! * [`wiring::RecentsWiring`] optionally hooks the model to a live `Shell`:
//!   it registers `reopen-closed`, `clear-recents`, `remove-missing-recents` and
//!   `recent-file-<n>` action handlers and can be notified when files are opened
//!   or closed. The command names and shortcut live here so the shared registry
//!   wiring has one source of truth.
//!
//! Persistence format: a `# rustpad recent files v1` header followed by one
//! `1<TAB><hex-encoded path bytes>` record per line. Malformed lines are
//! skipped, so a partially written or hand-edited file still loads whatever
//! entries are valid. Writes go through a temporary file in the same directory
//! and an atomic rename; a failed write leaves the previous history intact.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};

use crate::encoding::{parse_encoding_label, remembered_encoding, Encoding};

mod wiring;

pub use wiring::{install, install_with, RecentsWiring};

/// Default number of remembered recent files.
pub const DEFAULT_LIMIT: usize = 10;
/// Compatibility alias for the recent-file bound.
pub const MAX_RECENT_FILES: usize = DEFAULT_LIMIT;
/// Default number of closed files remembered for Reopen Closed.
pub const DEFAULT_CLOSED_LIMIT: usize = 20;
/// Name of the recent-files file inside the RustPad state directory.
pub const RECENT_FILE_NAME: &str = "recent-files";

/// Action that reopens the most recently closed file.
pub const REOPEN_CLOSED_ACTION: &str = "reopen-closed";
/// Action that forgets every recent file.
pub const CLEAR_RECENTS_ACTION: &str = "clear-recents";
/// Action that forgets recent files that are no longer available.
pub const REMOVE_MISSING_RECENTS_ACTION: &str = "remove-missing-recents";
/// Prefix for per-entry actions (`recent-file-0`, `recent-file-1`, ...).
pub const RECENT_FILE_ACTION_PREFIX: &str = "recent-file-";
/// Default accelerator for Reopen Closed (not claimed by any built-in command).
pub const REOPEN_CLOSED_ACCELERATOR: &str = "<Control><Shift>t";
/// Alias used by some call sites.
pub const REOPEN_ACTION: &str = REOPEN_CLOSED_ACTION;
/// Alias used by some call sites.
pub const CLEAR_ACTION: &str = CLEAR_RECENTS_ACTION;

/// Command descriptors the shell registry can copy for the recent/reopen menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecentCommand {
    pub action: &'static str,
    pub label: &'static str,
    pub accelerator: &'static str,
}

pub const RECENT_COMMANDS: [RecentCommand; 3] = [
    RecentCommand {
        action: REOPEN_CLOSED_ACTION,
        label: "_Reopen Closed File",
        accelerator: REOPEN_CLOSED_ACCELERATOR,
    },
    RecentCommand {
        action: CLEAR_RECENTS_ACTION,
        label: "Clear _Recent Files",
        accelerator: "",
    },
    RecentCommand {
        action: REMOVE_MISSING_RECENTS_ACTION,
        label: "Remove _Missing Recent Files",
        accelerator: "",
    },
];

/// The action name for the recent entry at `index` (most recent is 0).
pub fn recent_file_action(index: usize) -> String {
    format!("{RECENT_FILE_ACTION_PREFIX}{index}")
}

/// Parse a per-entry action name, with or without the `win.` prefix. Both
/// `recent-file-3` and `open-recent-3` are accepted.
pub fn recent_file_index(action: &str) -> Option<usize> {
    let action = action.strip_prefix("win.").unwrap_or(action);
    let suffix = action
        .strip_prefix(RECENT_FILE_ACTION_PREFIX)
        .or_else(|| action.strip_prefix("open-recent-"))?;
    suffix.parse::<usize>().ok()
}

/// A basename for a recent-file menu row, falling back to the full path.
pub fn display_label(path: &Path) -> String {
    path.file_name()
        .filter(|name| !name.is_empty())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// Whether `path` currently names a readable regular file. This checks the
/// filesystem only when called, never during history loading.
pub fn is_available(path: &Path) -> bool {
    fs::metadata(path)
        .map(|meta| meta.is_file())
        .unwrap_or(false)
}

/// Collapse `.` and `..` without touching the filesystem.
fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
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

/// Make `path` absolute and lexically normalized, without requiring it to
/// exist. Used while loading history so startup does not stat every entry.
pub fn normalize_lexical(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(path),
            Err(_) => path.to_path_buf(),
        }
    };
    lexical_normalize(&absolute)
}

/// Normalize a path for storage and deduplication. Existing parent directories
/// are canonicalized (so relative spellings and symlinked directories collapse
/// to one key), while the final file name is preserved. Missing paths fall
/// back to lexical normalization without error.
pub fn normalize_path(path: &Path) -> PathBuf {
    if path.as_os_str().is_empty() {
        return PathBuf::new();
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if let (Ok(parent), Some(name)) = (fs::canonicalize(parent), path.file_name()) {
        return parent.join(name);
    }
    if let Ok(canonical) = fs::canonicalize(path) {
        return canonical;
    }
    normalize_lexical(path)
}

/// An environment value usable as a base directory: non-empty and absolute.
fn absolute_dir(value: Option<OsString>) -> Option<PathBuf> {
    value
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

/// Resolve the default recent-files store path from XDG/HOME values without
/// touching the filesystem. Empty and relative values are ignored.
///
/// The default is `$XDG_STATE_HOME/rustpad/recent-files`, falling back to
/// `$HOME/.local/state/rustpad/recent-files`, matching the application state
/// directory used by other persistent RustPad data.
pub fn recent_path_for(xdg_state_home: Option<OsString>, home: Option<OsString>) -> PathBuf {
    if let Some(xdg) = absolute_dir(xdg_state_home) {
        return xdg.join("rustpad").join(RECENT_FILE_NAME);
    }
    if let Some(home) = absolute_dir(home) {
        return home
            .join(".local")
            .join("state")
            .join("rustpad")
            .join(RECENT_FILE_NAME);
    }
    std::env::temp_dir()
        .join(format!("rustpad-{}-state", std::process::id()))
        .join(RECENT_FILE_NAME)
}

/// Default persistent recent-files path.
pub fn default_recent_path() -> PathBuf {
    recent_path_for(std::env::var_os("XDG_STATE_HOME"), std::env::var_os("HOME"))
}

/// One display-ready recent-file row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecentEntry {
    pub path: PathBuf,
    pub label: String,
    pub available: bool,
}

impl RecentEntry {
    pub fn detail(&self) -> String {
        self.path.display().to_string()
    }
}

/// A bounded, persisted, most-recent-first list of local files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecentFiles {
    entries: Vec<PathBuf>,
    /// Explicit codec encoding last used to open each path, if any.
    encodings: HashMap<PathBuf, Encoding>,
    limit: usize,
    store_path: Option<PathBuf>,
    last_error: Option<String>,
}

impl Default for RecentFiles {
    fn default() -> Self {
        Self::new()
    }
}

impl RecentFiles {
    /// An in-memory list with [`DEFAULT_LIMIT`] slots and no store path.
    pub fn new() -> Self {
        Self::with_limit(DEFAULT_LIMIT)
    }

    /// An in-memory list keeping at most `limit` entries (at least one).
    pub fn with_limit(limit: usize) -> Self {
        Self {
            entries: Vec::new(),
            encodings: HashMap::new(),
            limit: limit.max(1),
            store_path: None,
            last_error: None,
        }
    }

    /// Load the list at `path` and keep saving mutations back to it. A missing
    /// file yields an empty list; malformed records are skipped; only an
    /// unreadable file (other than `NotFound`) returns an error.
    pub fn load(path: impl AsRef<Path>) -> io::Result<Self> {
        let store_path = path.as_ref().to_path_buf();
        let mut list = Self::with_limit(DEFAULT_LIMIT);
        list.store_path = Some(store_path.clone());
        let bytes = match fs::read(&store_path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(list),
            Err(error) => return Err(error),
        };
        let text = match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(_) => {
                list.last_error = Some("recent-files store is not valid UTF-8".to_owned());
                return Ok(list);
            }
        };
        let mut seen = HashSet::new();
        for line in text.lines() {
            let line = line.strip_suffix('\r').unwrap_or(line);
            if line.trim().is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((raw, encoding)) = decode_record(line) else {
                continue;
            };
            let path = normalize_lexical(&raw);
            if path.as_os_str().is_empty() || !seen.insert(path.clone()) {
                continue;
            }
            if let Some(encoding) = encoding {
                list.encodings.insert(path.clone(), encoding);
            }
            list.entries.push(path);
            if list.entries.len() >= list.limit {
                break;
            }
        }
        Ok(list)
    }

    /// Infallible variant of [`RecentFiles::load`] for startup.
    pub fn load_or_empty(path: impl AsRef<Path>) -> Self {
        let path = path.as_ref().to_path_buf();
        match Self::load(&path) {
            Ok(list) => list,
            Err(error) => {
                let mut list = Self::with_limit(DEFAULT_LIMIT);
                list.store_path = Some(path);
                list.last_error = Some(error.to_string());
                list
            }
        }
    }

    /// Load from [`default_recent_path`] without failing startup.
    pub fn load_default() -> Self {
        Self::load_or_empty(default_recent_path())
    }

    /// Alias for [`RecentFiles::load`].
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        Self::load(path)
    }

    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Change the bound, dropping the oldest entries if needed.
    pub fn set_limit(&mut self, limit: usize) {
        let limit = limit.max(1);
        if limit == self.limit {
            return;
        }
        self.limit = limit;
        let before = self.entries.len();
        self.entries.truncate(self.limit);
        self.encodings.retain(|key, _| self.entries.contains(key));
        if self.entries.len() != before {
            self.persist_best_effort();
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Entries, most recent first.
    pub fn entries(&self) -> Vec<PathBuf> {
        self.entries.clone()
    }

    /// Borrow the entries, most recent first.
    pub fn as_slice(&self) -> &[PathBuf] {
        &self.entries
    }

    /// The explicit codec encoding remembered for `path`, if one was recorded.
    pub fn encoding_for(&self, path: &Path) -> Option<Encoding> {
        let key = normalize_path(path);
        let lexical = normalize_lexical(path);
        let entry = self.entries.iter().find(|entry| {
            entry.as_path() == key.as_path()
                || entry.as_path() == path
                || entry.as_path() == lexical.as_path()
        })?;
        self.encodings.get(entry).copied()
    }

    /// Display rows, most recent first, with availability checked on demand.
    pub fn items(&self) -> Vec<RecentEntry> {
        self.entries
            .iter()
            .map(|path| RecentEntry {
                path: path.clone(),
                label: display_label(path),
                available: is_available(path),
            })
            .collect()
    }

    pub fn contains(&self, path: &Path) -> bool {
        let key = normalize_path(path);
        self.entries.contains(&key)
    }

    pub fn position(&self, path: &Path) -> Option<usize> {
        let key = normalize_path(path);
        self.entries.iter().position(|entry| *entry == key)
    }

    /// Whether the file at `path` is currently available (see [`is_available`]).
    pub fn path_available(&self, path: &Path) -> bool {
        is_available(path)
    }

    pub fn store_path(&self) -> Option<&Path> {
        self.store_path.as_deref()
    }

    /// Also available as [`Self::store_path`].
    pub fn path(&self) -> Option<&Path> {
        self.store_path()
    }

    pub fn set_store_path(&mut self, path: Option<PathBuf>) {
        self.store_path = path;
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Remember `path` as the most recent file. An existing entry is moved to
    /// the front instead of duplicated; the list is truncated to the bound.
    /// Returns whether the path was stored (empty paths are ignored).
    pub fn record(&mut self, path: impl AsRef<Path>) -> bool {
        let path = normalize_path(path.as_ref());
        if path.as_os_str().is_empty() {
            return false;
        }
        self.entries.retain(|existing| *existing != path);
        self.entries.insert(0, path);
        self.entries.truncate(self.limit);
        self.encodings.retain(|key, _| self.entries.contains(key));
        self.persist_best_effort();
        true
    }

    /// Remember `path` with the codec encoding it was opened/saved with.
    /// Passing `None` clears any previously remembered encoding for the path.
    pub fn record_with_encoding(
        &mut self,
        path: impl AsRef<Path>,
        encoding: Option<Encoding>,
    ) -> bool {
        let path = normalize_path(path.as_ref());
        if path.as_os_str().is_empty() {
            return false;
        }
        self.entries.retain(|existing| *existing != path);
        self.entries.insert(0, path.clone());
        match encoding.and_then(remembered_encoding) {
            Some(encoding) => {
                self.encodings.insert(path, encoding);
            }
            None => {
                self.encodings.remove(&path);
            }
        }
        self.entries.truncate(self.limit);
        self.encodings.retain(|key, _| self.entries.contains(key));
        self.persist_best_effort();
        true
    }

    /// Alias for [`Self::record`], used after a successful Open or Save As.
    pub fn note_opened(&mut self, path: impl AsRef<Path>) -> bool {
        self.record(path)
    }

    /// Alias for [`Self::record`].
    pub fn add(&mut self, path: impl AsRef<Path>) -> bool {
        self.record(path)
    }

    /// Alias for [`Self::record`], for callers that describe reopening an
    /// existing recent path as touching it.
    pub fn touch(&mut self, path: impl AsRef<Path>) -> bool {
        self.record(path)
    }

    /// Reopen an available file through `open`. The path moves to the front
    /// only when `open` succeeds; on failure the history is left unchanged.
    pub fn reopen_with<T, E>(
        &mut self,
        path: &Path,
        open: impl FnOnce(&Path) -> Result<T, E>,
    ) -> Result<T, E> {
        let result = open(path);
        if result.is_ok() {
            self.record(path);
        }
        result
    }

    /// Alias for [`Self::reopen_with`].
    pub fn open_with<T, E>(
        &mut self,
        path: &Path,
        open: impl FnOnce(&Path) -> Result<T, E>,
    ) -> Result<T, E> {
        self.reopen_with(path, open)
    }

    /// Reopen a recent entry without an external opener: verifies the path is
    /// an available regular file, then moves it to the front. Missing or
    /// non-file entries return an error and do not change the list.
    pub fn reopen(&mut self, path: impl AsRef<Path>) -> io::Result<PathBuf> {
        let path = path.as_ref();
        let metadata = fs::metadata(path)?;
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not a regular file", path.display()),
            ));
        }
        self.record(path);
        Ok(normalize_path(path))
    }

    /// Forget one entry (compared after path normalization).
    pub fn remove(&mut self, path: &Path) -> bool {
        let key = normalize_path(path);
        let before = self.entries.len();
        self.entries
            .retain(|entry| entry.as_path() != key.as_path() && entry.as_path() != path);
        if self.entries.len() == before {
            return false;
        }
        self.encodings.remove(&key);
        self.encodings.remove(path);
        self.encodings.retain(|key, _| self.entries.contains(key));
        self.persist_best_effort();
        true
    }

    /// Forget the entry at `index`, returning its path.
    pub fn remove_at(&mut self, index: usize) -> Option<PathBuf> {
        if index >= self.entries.len() {
            return None;
        }
        let removed = self.entries.remove(index);
        self.encodings.remove(&removed);
        self.persist_best_effort();
        Some(removed)
    }

    /// Forget every entry whose file is missing, is not a regular file or
    /// cannot be statted. Returns the removed paths in list order.
    pub fn remove_missing(&mut self) -> Vec<PathBuf> {
        let mut removed = Vec::new();
        let mut kept = Vec::with_capacity(self.entries.len());
        for path in self.entries.drain(..) {
            if is_available(&path) {
                kept.push(path);
            } else {
                self.encodings.remove(&path);
                removed.push(path);
            }
        }
        self.entries = kept;
        if !removed.is_empty() {
            self.persist_best_effort();
        }
        removed
    }

    /// Alias for [`Self::remove_missing`].
    pub fn prune_missing(&mut self) -> Vec<PathBuf> {
        self.remove_missing()
    }

    /// Forget every entry and persist the empty history.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.encodings.clear();
        self.persist_best_effort();
    }

    /// Persist the current entries to the attached store path. Without a store
    /// path this is an `InvalidInput` error (the in-memory list is unchanged).
    pub fn save(&self) -> io::Result<()> {
        let path = self.store_path.as_deref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "no recent-files store path is attached",
            )
        })?;
        write_recent_file(path, &self.entries, &self.encodings)
    }

    /// Attach `path` as the store path and immediately save the list there.
    pub fn save_as(&mut self, path: impl AsRef<Path>) -> io::Result<()> {
        self.store_path = Some(path.as_ref().to_path_buf());
        match self.save() {
            Ok(()) => {
                self.last_error = None;
                Ok(())
            }
            Err(error) => {
                self.last_error = Some(error.to_string());
                Err(error)
            }
        }
    }

    /// Reload entries from the attached store path, keeping the current bound.
    pub fn reload(&mut self) -> io::Result<()> {
        let Some(path) = self.store_path.clone() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no recent-files store path is attached",
            ));
        };
        let limit = self.limit;
        let reloaded = Self::load(&path)?;
        self.entries = reloaded.entries;
        self.entries.truncate(limit);
        self.encodings = reloaded.encodings;
        self.encodings.retain(|key, _| self.entries.contains(key));
        self.last_error = reloaded.last_error;
        Ok(())
    }

    fn persist_best_effort(&mut self) {
        if self.store_path.is_none() {
            return;
        }
        match self.save() {
            Ok(()) => self.last_error = None,
            Err(error) => self.last_error = Some(error.to_string()),
        }
    }
}

/// A closed file remembered by Reopen Closed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClosedFile {
    pub path: PathBuf,
    pub title: String,
    /// The codec encoding the tab used when it was closed, if known.
    pub encoding: Option<Encoding>,
}

impl ClosedFile {
    pub fn new(path: impl AsRef<Path>) -> Self {
        let path = normalize_path(path.as_ref());
        let title = display_label(&path);
        Self {
            path,
            title,
            encoding: None,
        }
    }

    pub fn with_encoding(mut self, encoding: Option<Encoding>) -> Self {
        self.encoding = encoding.and_then(remembered_encoding);
        self
    }
}

/// A bounded, deduplicated stack of closed files, most recent first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReopenStack {
    closed: Vec<ClosedFile>,
    limit: usize,
}

impl Default for ReopenStack {
    fn default() -> Self {
        Self::new()
    }
}

impl ReopenStack {
    pub fn new() -> Self {
        Self::with_limit(DEFAULT_CLOSED_LIMIT)
    }

    pub fn with_limit(limit: usize) -> Self {
        Self {
            closed: Vec::new(),
            limit: limit.max(1),
        }
    }

    pub fn limit(&self) -> usize {
        self.limit
    }

    pub fn set_limit(&mut self, limit: usize) {
        self.limit = limit.max(1);
        self.closed.truncate(self.limit);
    }

    pub fn len(&self) -> usize {
        self.closed.len()
    }

    pub fn is_empty(&self) -> bool {
        self.closed.is_empty()
    }

    /// Closed files, most recently closed first.
    pub fn entries(&self) -> Vec<ClosedFile> {
        self.closed.clone()
    }

    pub fn peek(&self) -> Option<&ClosedFile> {
        self.closed.first()
    }

    /// Remember `path` as just closed. Re-closing the same path replaces its
    /// older occurrence instead of duplicating it.
    pub fn record(&mut self, path: impl AsRef<Path>) -> bool {
        let closed = ClosedFile::new(path);
        if closed.path.as_os_str().is_empty() {
            return false;
        }
        self.closed.retain(|existing| existing.path != closed.path);
        self.closed.insert(0, closed);
        self.closed.truncate(self.limit);
        true
    }

    /// Remember `path` as just closed together with the codec encoding the
    /// tab used, so Reopen Closed can decode it again.
    pub fn record_with_encoding(
        &mut self,
        path: impl AsRef<Path>,
        encoding: Option<Encoding>,
    ) -> bool {
        let closed = ClosedFile::new(path).with_encoding(encoding);
        if closed.path.as_os_str().is_empty() {
            return false;
        }
        self.closed.retain(|existing| existing.path != closed.path);
        self.closed.insert(0, closed);
        self.closed.truncate(self.limit);
        true
    }

    /// Put an already-taken entry back at the front of the stack (used when a
    /// reopen attempt fails so the closed entry is not lost).
    pub fn restore(&mut self, mut closed: ClosedFile) -> bool {
        if closed.path.as_os_str().is_empty() {
            return false;
        }
        closed.encoding = closed.encoding.and_then(remembered_encoding);
        self.closed.retain(|existing| existing.path != closed.path);
        self.closed.insert(0, closed);
        self.closed.truncate(self.limit);
        true
    }

    /// Remember a closed file with a caller-supplied display title.
    pub fn record_with_title(&mut self, path: impl AsRef<Path>, title: impl Into<String>) -> bool {
        let mut closed = ClosedFile::new(path);
        if closed.path.as_os_str().is_empty() {
            return false;
        }
        let title = title.into();
        if !title.is_empty() {
            closed.title = title;
        }
        self.closed.retain(|existing| existing.path != closed.path);
        self.closed.insert(0, closed);
        self.closed.truncate(self.limit);
        true
    }

    /// Alias for [`Self::record`].
    pub fn push(&mut self, path: impl AsRef<Path>) -> bool {
        self.record(path)
    }

    /// Remove and return the most recently closed file.
    pub fn take(&mut self) -> Option<ClosedFile> {
        if self.closed.is_empty() {
            None
        } else {
            Some(self.closed.remove(0))
        }
    }

    /// Alias for [`Self::take`].
    pub fn pop(&mut self) -> Option<ClosedFile> {
        self.take()
    }

    pub fn remove(&mut self, path: &Path) -> bool {
        let key = normalize_path(path);
        let before = self.closed.len();
        self.closed.retain(|entry| entry.path != key);
        self.closed.len() != before
    }

    pub fn clear(&mut self) {
        self.closed.clear();
    }
}

/// Why Reopen Closed could not open a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReopenError {
    NothingToReopen { skipped: Vec<PathBuf> },
    OpenFailed { path: PathBuf, error: String },
}

impl fmt::Display for ReopenError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReopenError::NothingToReopen { skipped } if skipped.is_empty() => {
                out.write_str("no closed files to reopen")
            }
            ReopenError::NothingToReopen { skipped } => write!(
                out,
                "no available closed files to reopen ({} unavailable)",
                skipped.len()
            ),
            ReopenError::OpenFailed { path, error } => {
                write!(out, "could not reopen {}: {error}", path.display())
            }
        }
    }
}

impl std::error::Error for ReopenError {}

/// Combined recent-files and reopen-closed state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Recents {
    recent: RecentFiles,
    closed: ReopenStack,
}

impl Recents {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_limit(limit: usize) -> Self {
        Self {
            recent: RecentFiles::with_limit(limit),
            closed: ReopenStack::default(),
        }
    }

    /// Load persisted recent files from `path`; the reopen-closed stack starts
    /// empty for this session.
    pub fn load(path: impl AsRef<Path>) -> io::Result<Self> {
        Ok(Self {
            recent: RecentFiles::load(path)?,
            closed: ReopenStack::default(),
        })
    }

    /// Infallible startup load from the default state path.
    pub fn load_default() -> Self {
        Self {
            recent: RecentFiles::load_default(),
            closed: ReopenStack::default(),
        }
    }

    pub fn recent(&self) -> &RecentFiles {
        &self.recent
    }

    pub fn recent_mut(&mut self) -> &mut RecentFiles {
        &mut self.recent
    }

    pub fn closed(&self) -> &ReopenStack {
        &self.closed
    }

    pub fn closed_mut(&mut self) -> &mut ReopenStack {
        &mut self.closed
    }

    pub fn limit(&self) -> usize {
        self.recent.limit()
    }

    pub fn entries(&self) -> Vec<PathBuf> {
        self.recent.entries()
    }

    pub fn encoding_for(&self, path: &Path) -> Option<Encoding> {
        self.recent.encoding_for(path)
    }

    pub fn items(&self) -> Vec<RecentEntry> {
        self.recent.items()
    }

    pub fn len(&self) -> usize {
        self.recent.len()
    }

    pub fn is_empty(&self) -> bool {
        self.recent.is_empty()
    }

    pub fn record(&mut self, path: impl AsRef<Path>) -> bool {
        self.recent.record(path)
    }

    pub fn record_with_encoding(
        &mut self,
        path: impl AsRef<Path>,
        encoding: Option<Encoding>,
    ) -> bool {
        self.recent.record_with_encoding(path, encoding)
    }

    pub fn note_opened(&mut self, path: impl AsRef<Path>) -> bool {
        self.recent.note_opened(path)
    }

    pub fn reopen(&mut self, path: impl AsRef<Path>) -> io::Result<PathBuf> {
        self.recent.reopen(path)
    }

    pub fn reopen_with<T, E>(
        &mut self,
        path: &Path,
        open: impl FnOnce(&Path) -> Result<T, E>,
    ) -> Result<T, E> {
        self.recent.reopen_with(path, open)
    }

    pub fn remove(&mut self, path: &Path) -> bool {
        self.recent.remove(path)
    }

    pub fn remove_at(&mut self, index: usize) -> Option<PathBuf> {
        self.recent.remove_at(index)
    }

    pub fn remove_missing(&mut self) -> Vec<PathBuf> {
        self.recent.remove_missing()
    }

    pub fn prune_missing(&mut self) -> Vec<PathBuf> {
        self.recent.remove_missing()
    }

    pub fn clear(&mut self) {
        self.recent.clear();
    }

    pub fn save(&self) -> io::Result<()> {
        self.recent.save()
    }

    pub fn last_error(&self) -> Option<&str> {
        self.recent.last_error()
    }

    pub fn record_closed(&mut self, path: impl AsRef<Path>) -> bool {
        self.closed.record(path)
    }

    pub fn record_closed_with_encoding(
        &mut self,
        path: impl AsRef<Path>,
        encoding: Option<Encoding>,
    ) -> bool {
        self.closed.record_with_encoding(path, encoding)
    }

    /// Restore an already-taken closed entry to the front of the stack.
    pub fn restore_closed(&mut self, closed: ClosedFile) -> bool {
        self.closed.restore(closed)
    }

    pub fn closed_entries(&self) -> Vec<ClosedFile> {
        self.closed.entries()
    }

    pub fn peek_closed(&self) -> Option<ClosedFile> {
        self.closed.peek().cloned()
    }

    pub fn take_closed(&mut self) -> Option<ClosedFile> {
        self.closed.take()
    }

    pub fn clear_closed(&mut self) {
        self.closed.clear();
    }

    /// Reopen the newest available closed file through `open`. Unavailable
    /// (missing or non-file) entries are skipped and dropped; the first entry
    /// that opens successfully is recorded as most recent in [`Self::recent`].
    pub fn reopen_closed_with<T>(
        &mut self,
        mut open: impl FnMut(&Path) -> Result<T, String>,
    ) -> Result<T, ReopenError> {
        let mut skipped = Vec::new();
        loop {
            let Some(closed) = self.closed.take() else {
                return Err(ReopenError::NothingToReopen { skipped });
            };
            if !is_available(&closed.path) {
                skipped.push(closed.path);
                continue;
            }
            match open(&closed.path) {
                Ok(value) => {
                    self.recent
                        .record_with_encoding(&closed.path, closed.encoding);
                    return Ok(value);
                }
                Err(error) => {
                    return Err(ReopenError::OpenFailed {
                        path: closed.path,
                        error,
                    });
                }
            }
        }
    }

    /// Pop the newest available closed file and record it as recent without
    /// opening it. Useful for callers that open the path themselves.
    pub fn reopen_last_closed(&mut self) -> Result<PathBuf, ReopenError> {
        let mut skipped = Vec::new();
        loop {
            let Some(closed) = self.closed.take() else {
                return Err(ReopenError::NothingToReopen { skipped });
            };
            if !is_available(&closed.path) {
                skipped.push(closed.path);
                continue;
            }
            self.recent
                .record_with_encoding(&closed.path, closed.encoding);
            return Ok(closed.path);
        }
    }
}

// ---------------------------------------------------------------------------
// Persistence format
// ---------------------------------------------------------------------------

const HEADER: &str = "# rustpad recent files v1";

fn path_bytes(path: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        path.to_string_lossy().into_owned().into_bytes()
    }
}

fn path_to_hex(path: &Path) -> String {
    use std::fmt::Write as _;
    let bytes = path_bytes(path);
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn hex_to_path(text: &str) -> Option<PathBuf> {
    if !text.len().is_multiple_of(2) || !text.is_ascii() {
        return None;
    }
    let mut bytes = Vec::with_capacity(text.len() / 2);
    for pair in text.as_bytes().as_chunks::<2>().0 {
        let high = (pair[0] as char).to_digit(16)?;
        let low = (pair[1] as char).to_digit(16)?;
        bytes.push(((high << 4) | low) as u8);
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Some(PathBuf::from(OsString::from_vec(bytes)))
    }
    #[cfg(not(unix))]
    {
        String::from_utf8(bytes).ok().map(PathBuf::from)
    }
}

fn decode_record(line: &str) -> Option<(PathBuf, Option<Encoding>)> {
    let mut parts = line.split('\t');
    let version = parts.next()?;
    if version != "1" {
        return None;
    }
    let path = hex_to_path(parts.next()?.trim())?;
    let encoding = parts
        .next()
        .and_then(|label| parse_encoding_label(label.trim()))
        .and_then(remembered_encoding);
    Some((path, encoding))
}

fn encode_history(entries: &[PathBuf], encodings: &HashMap<PathBuf, Encoding>) -> String {
    let mut text = String::from(HEADER);
    text.push('\n');
    for entry in entries {
        text.push_str("1\t");
        text.push_str(&path_to_hex(entry));
        if let Some(encoding) = encodings.get(entry).copied() {
            text.push('\t');
            text.push_str(encoding.label());
        }
        text.push('\n');
    }
    text
}

fn ensure_parent_dir(path: &Path) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let metadata = fs::metadata(parent)?;
    if !metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a directory", parent.display()),
        ));
    }
    Ok(())
}

fn write_recent_file(
    path: &Path,
    entries: &[PathBuf],
    encodings: &HashMap<PathBuf, Encoding>,
) -> io::Result<()> {
    ensure_parent_dir(path)?;
    let text = encode_history(entries, encodings);
    rustpad_storage::files::replace(path, text.as_bytes(), |file, bytes| file.write_all(bytes))
        .map_err(|error| match error {
            rustpad_storage::StorageError::Io(error) => error,
            other => io::Error::other(other.to_string()),
        })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
