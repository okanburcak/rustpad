//! Safe bounded windows over very large files (T082).
//!
//! Large files are never loaded into memory as a whole. [`WindowedFile`]
//! exposes a bounded, read-only byte view through [`WindowedFile::read_window`]
//! and keeps the requested window size and every returned allocation inside a
//! caller-visible budget ([`WindowConfig`], [`DEFAULT_WINDOW_BYTES`],
//! [`MAX_WINDOW_BYTES`]).
//!
//! Three access policies are provided:
//!
//! * [`AccessPolicy::Live`] (the default for [`WindowedFile::open`]) is for
//!   files that may still be written, appended, truncated or replaced. It
//!   never memory-maps the file. Every read re-checks the opened descriptor and
//!   the path's file identity around a bounded `pread`-style read. If the file
//!   was truncated, grew, changed in place, was replaced or was removed, the
//!   read fails with [`WindowError::FileChanged`] instead of returning stale
//!   bytes.
//! * [`AccessPolicy::Stable`] is an explicit promise by the caller that the
//!   source file is immutable for the lifetime of the handle. It may memory-map
//!   one bounded, page-aligned window per read and falls back to the same
//!   bounded buffered read when mapping is unavailable or fails. Identity and
//!   version checks still run between windows so a replaced or truncated path
//!   is reported rather than silently read from an old descriptor.
//! * [`AccessPolicy::Snapshot`] copies the source through a fixed-size buffer
//!   into a private temporary file, verifies the source did not change during
//!   the copy, and only then reads that private snapshot (using bounded
//!   mappings with a buffered fallback). Later truncation or replacement of the
//!   original path cannot crash reads or alter the snapshot.
//!
//! Opening always uses a non-blocking read-only descriptor and inspects that
//! descriptor, so a path swapped for a FIFO or device is rejected instead of
//! blocking the caller. [`WindowedFile::verify_unchanged`] lets search and line
//! index callers reject results computed against an older file version, and
//! [`WindowedFile::reopen`] is the retry path after an accepted reload.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use crate::watch::FileIdentity;

/// Default maximum bytes returned by one window (64 KiB).
pub const DEFAULT_WINDOW_BYTES: usize = 64 * 1024;
/// Hard upper bound accepted for one window (4 MiB). A single line or copy
/// operation must be split into windows rather than allocating past this cap.
pub const MAX_WINDOW_BYTES: usize = 4 * 1024 * 1024;

const SNAPSHOT_CHUNK_BYTES: usize = 64 * 1024;
// Mapping offsets must be multiples of the page size. 64 KiB is a multiple of
// the common page sizes (4 KiB, 16 KiB and 64 KiB); an offset within the first
// aligned page is handled by adding the delta to the mapped address.
const MAP_ALIGNMENT: u64 = 64 * 1024;

/// How the bytes of a source are made safe to read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum AccessPolicy {
    /// A file that may change underneath us. Never memory-mapped; bounded
    /// descriptor reads plus path identity and version checks.
    #[default]
    Live,
    /// The caller promises the source file is not modified or truncated.
    /// Bounded memory-mapped windows are used when available, with a buffered
    /// fallback.
    Stable,
    /// Take a private temporary snapshot of the source first, then read the
    /// snapshot with bounded mappings (or buffered fallback).
    Snapshot,
}

/// Size and access policy for a [`WindowedFile`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowConfig {
    pub policy: AccessPolicy,
    /// Maximum number of bytes returned by one [`WindowedFile::read_window`].
    pub window_bytes: usize,
}

impl Default for WindowConfig {
    fn default() -> Self {
        Self::live()
    }
}

impl WindowConfig {
    pub const fn new(policy: AccessPolicy) -> Self {
        Self {
            policy,
            window_bytes: DEFAULT_WINDOW_BYTES,
        }
    }

    pub const fn live() -> Self {
        Self::new(AccessPolicy::Live)
    }

    pub const fn stable() -> Self {
        Self::new(AccessPolicy::Stable)
    }

    pub const fn snapshot() -> Self {
        Self::new(AccessPolicy::Snapshot)
    }

    pub const fn with_window_bytes(mut self, window_bytes: usize) -> Self {
        self.window_bytes = window_bytes;
        self
    }

    fn validate(self) -> Result<Self, WindowError> {
        if self.window_bytes == 0 || self.window_bytes > MAX_WINDOW_BYTES {
            return Err(WindowError::InvalidWindowSize {
                requested: self.window_bytes,
                max: MAX_WINDOW_BYTES,
            });
        }
        Ok(self)
    }
}

/// What we know about the source at the moment it was opened (or reopened).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceVersion {
    pub len: u64,
    pub modified: Option<SystemTime>,
    /// Unix change time; catches in-place same-size rewrites even when the
    /// modification timestamp has coarse granularity. `None` off Unix.
    pub changed: Option<SystemTime>,
    pub identity: Option<FileIdentity>,
}

/// Which mechanism produced the bytes of a [`FileWindow`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BackingKind {
    /// Bounded read from the descriptor into a private buffer.
    Buffered,
    /// Read from a bounded, read-only memory mapping.
    Mapped,
}

impl BackingKind {
    pub fn is_mapped(self) -> bool {
        matches!(self, BackingKind::Mapped)
    }
}

/// Why a live source no longer matches the version it was opened at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileChange {
    /// The watched path no longer exists.
    Removed,
    /// The path now names a different file (atomic replace or rename-over).
    Replaced {
        expected: Option<FileIdentity>,
        actual: Option<FileIdentity>,
    },
    /// The same file became shorter.
    Truncated { expected_len: u64, actual_len: u64 },
    /// The same file became longer.
    Grown { expected_len: u64, actual_len: u64 },
    /// Same length, but modification metadata changed in place.
    Modified { len: u64 },
}

impl fmt::Display for FileChange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FileChange::Removed => f.write_str("the file was removed"),
            FileChange::Replaced { .. } => f.write_str("the file was replaced by a different file"),
            FileChange::Truncated {
                expected_len,
                actual_len,
            } => write!(
                f,
                "the file was truncated from {expected_len} to {actual_len} bytes"
            ),
            FileChange::Grown {
                expected_len,
                actual_len,
            } => write!(f, "the file grew from {expected_len} to {actual_len} bytes"),
            FileChange::Modified { len } => {
                write!(f, "the file was modified in place ({len} bytes)")
            }
        }
    }
}

/// Errors from opening or reading bounded windows.
#[derive(Debug)]
pub enum WindowError {
    Io(io::Error),
    NotRegularFile(PathBuf),
    InvalidWindowSize {
        requested: usize,
        max: usize,
    },
    RequestTooLarge {
        requested: usize,
        max: usize,
    },
    OffsetOverflow {
        offset: u64,
        len: usize,
    },
    UnexpectedEnd {
        offset: u64,
        requested: usize,
        available: usize,
    },
    /// The source changed since the handle was opened; stale bytes are never
    /// returned. Call [`WindowedFile::reopen`] to adopt the current file.
    FileChanged(FileChange),
}

impl fmt::Display for WindowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WindowError::Io(error) => write!(f, "{error}"),
            WindowError::NotRegularFile(path) => {
                write!(f, "{} is not a regular file", path.display())
            }
            WindowError::InvalidWindowSize { requested, max } => write!(
                f,
                "window size {requested} is outside the supported range 1..={max}"
            ),
            WindowError::RequestTooLarge { requested, max } => write!(
                f,
                "window request of {requested} bytes exceeds the budget of {max} bytes"
            ),
            WindowError::OffsetOverflow { offset, len } => write!(
                f,
                "window offset {offset} plus length {len} overflows a file offset"
            ),
            WindowError::UnexpectedEnd {
                offset,
                requested,
                available,
            } => write!(
                f,
                "wanted {requested} bytes at offset {offset}, but only {available} were read"
            ),
            WindowError::FileChanged(change) => write!(f, "source file changed: {change}"),
        }
    }
}

impl std::error::Error for WindowError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            WindowError::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for WindowError {
    fn from(error: io::Error) -> Self {
        WindowError::Io(error)
    }
}

/// One bounded, read-only slice returned by [`WindowedFile::read_window`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileWindow {
    offset: u64,
    bytes: Vec<u8>,
    file_len: u64,
    version: SourceVersion,
    backing: BackingKind,
}

impl FileWindow {
    pub fn offset(&self) -> u64 {
        self.offset
    }

    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// End offset (exclusive) of the returned bytes.
    pub fn end(&self) -> u64 {
        self.offset.saturating_add(self.bytes.len() as u64)
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    /// Full file length of the version this window came from.
    pub fn file_len(&self) -> u64 {
        self.file_len
    }

    pub fn version(&self) -> &SourceVersion {
        &self.version
    }

    pub fn backing(&self) -> BackingKind {
        self.backing
    }

    /// True when this window ends at or beyond the then-known end of file.
    pub fn is_eof(&self) -> bool {
        self.end() >= self.file_len
    }
}

impl AsRef<[u8]> for FileWindow {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

impl std::ops::Deref for FileWindow {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        &self.bytes
    }
}

/// Familiar alias for callers that refer to a returned window simply as a
/// window.
pub type Window = FileWindow;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Fingerprint {
    len: u64,
    modified: Option<SystemTime>,
    changed: Option<SystemTime>,
    identity: Option<FileIdentity>,
}

impl Fingerprint {
    fn version(&self) -> SourceVersion {
        SourceVersion {
            len: self.len,
            modified: self.modified,
            changed: self.changed,
            identity: self.identity,
        }
    }
}

fn identity_of(meta: &fs::Metadata) -> Option<FileIdentity> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(FileIdentity {
            device: meta.dev(),
            inode: meta.ino(),
        })
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        None
    }
}

fn changed_time_of(meta: &fs::Metadata) -> Option<SystemTime> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let seconds = meta.ctime();
        let nanos = meta.ctime_nsec();
        if seconds >= 0 {
            Some(
                SystemTime::UNIX_EPOCH
                    + std::time::Duration::new(seconds as u64, nanos.clamp(0, 999_999_999) as u32),
            )
        } else {
            SystemTime::UNIX_EPOCH
                .checked_sub(std::time::Duration::new(
                    seconds.unsigned_abs(),
                    nanos.clamp(0, 999_999_999) as u32,
                ))
                .or(Some(SystemTime::UNIX_EPOCH))
        }
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        None
    }
}

fn fingerprint_of(meta: &fs::Metadata) -> Fingerprint {
    Fingerprint {
        len: meta.len(),
        modified: meta.modified().ok(),
        changed: changed_time_of(meta),
        identity: identity_of(meta),
    }
}

fn classify_change(expected: &Fingerprint, actual: &Fingerprint) -> FileChange {
    if actual.len < expected.len {
        FileChange::Truncated {
            expected_len: expected.len,
            actual_len: actual.len,
        }
    } else if actual.len > expected.len {
        FileChange::Grown {
            expected_len: expected.len,
            actual_len: actual.len,
        }
    } else {
        FileChange::Modified { len: actual.len }
    }
}

/// A bounded, read-only view over one file. Holds only a descriptor, metadata
/// and (for snapshots) a private temporary descriptor; the file contents are
/// never stored in this struct.
pub struct WindowedFile {
    path: PathBuf,
    file: File,
    policy: AccessPolicy,
    window_bytes: usize,
    baseline_meta: Fingerprint,
    baseline_version: SourceVersion,
    snapshot_path: Option<PathBuf>,
    check_source_path: bool,
}

impl fmt::Debug for WindowedFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WindowedFile")
            .field("path", &self.path)
            .field("policy", &self.policy)
            .field("window_bytes", &self.window_bytes)
            .field("version", &self.baseline_version)
            .finish()
    }
}

impl Drop for WindowedFile {
    fn drop(&mut self) {
        if let Some(path) = &self.snapshot_path {
            let _ = fs::remove_file(path);
        }
    }
}

impl WindowedFile {
    /// Open a live file with the default 64 KiB window budget. Reads use
    /// bounded buffered descriptor reads and never memory-map the file.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, WindowError> {
        Self::open_with(path, WindowConfig::live())
    }

    /// Explicit live policy; see [`AccessPolicy::Live`].
    pub fn open_live(path: impl AsRef<Path>) -> Result<Self, WindowError> {
        Self::open_with(path, WindowConfig::live())
    }

    /// Open a source that the caller promises is stable/immutable. Only this
    /// and [`Self::open_snapshot`] may memory-map data, and mapping failures
    /// fall back to bounded descriptor reads.
    pub fn open_stable(path: impl AsRef<Path>) -> Result<Self, WindowError> {
        Self::open_with(path, WindowConfig::stable())
    }

    /// Copy the source in bounded chunks to a private temporary file and read
    /// that snapshot. Later changes to the source cannot affect this handle.
    pub fn open_snapshot(path: impl AsRef<Path>) -> Result<Self, WindowError> {
        Self::open_with(path, WindowConfig::snapshot())
    }

    /// Open with an explicit policy and window budget.
    pub fn open_with(path: impl AsRef<Path>, config: WindowConfig) -> Result<Self, WindowError> {
        let config = config.validate()?;
        let path = path.as_ref().to_path_buf();
        let file = open_read_only_nonblocking(&path)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(WindowError::NotRegularFile(path));
        }
        let source_fp = fingerprint_of(&meta);
        // Verify the descriptor still matches the path we opened it from.
        check_source_current(&path, &file, &source_fp)?;

        match config.policy {
            AccessPolicy::Live | AccessPolicy::Stable => {
                let version = source_fp.version();
                Ok(Self {
                    path,
                    file,
                    policy: config.policy,
                    window_bytes: config.window_bytes,
                    baseline_meta: source_fp,
                    baseline_version: version,
                    snapshot_path: None,
                    check_source_path: true,
                })
            }
            AccessPolicy::Snapshot => {
                let (snapshot_file, snapshot_path) = create_snapshot(&path, &file, &source_fp)?;
                let snapshot_meta = snapshot_file.metadata()?;
                let snapshot_fp = fingerprint_of(&snapshot_meta);
                let version = snapshot_fp.version();
                Ok(Self {
                    path,
                    file: snapshot_file,
                    policy: AccessPolicy::Snapshot,
                    window_bytes: config.window_bytes,
                    baseline_meta: snapshot_fp,
                    baseline_version: version,
                    snapshot_path,
                    check_source_path: false,
                })
            }
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn policy(&self) -> AccessPolicy {
        self.policy
    }

    pub fn config(&self) -> WindowConfig {
        WindowConfig {
            policy: self.policy,
            window_bytes: self.window_bytes,
        }
    }

    /// Maximum bytes a single [`Self::read_window`] call may return.
    pub fn window_bytes(&self) -> usize {
        self.window_bytes
    }

    pub fn window_budget(&self) -> usize {
        self.window_bytes
    }

    /// Length of the file version this handle was opened at.
    pub fn len(&self) -> u64 {
        self.baseline_version.len
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn version(&self) -> &SourceVersion {
        &self.baseline_version
    }

    /// Check that the source still matches the opened version without reading
    /// any file data. Returns [`WindowError::FileChanged`] when stale results
    /// must be rejected.
    pub fn verify_unchanged(&self) -> Result<(), WindowError> {
        self.verify_current().map(|_| ())
    }

    /// Reopen the path with the same policy and window budget. On error the
    /// existing handle is left untouched, so callers can keep showing the last
    /// good version until a reload is approved and succeeds.
    pub fn reopen(&mut self) -> Result<(), WindowError> {
        let fresh = Self::open_with(&self.path, self.config())?;
        *self = fresh;
        Ok(())
    }

    /// Read one bounded window at `offset`, up to `len` bytes. `len` must fit
    /// the configured budget. Windows may be shorter at EOF; offsets at or
    /// past EOF return an empty window. Any detected source change discards
    /// the bytes and returns [`WindowError::FileChanged`].
    pub fn read_window(&self, offset: u64, len: usize) -> Result<FileWindow, WindowError> {
        if len > self.window_bytes {
            return Err(WindowError::RequestTooLarge {
                requested: len,
                max: self.window_bytes,
            });
        }
        if len > 0 {
            offset
                .checked_add(len as u64)
                .ok_or(WindowError::OffsetOverflow { offset, len })?;
        }

        let current = self.verify_current()?;
        if len == 0 {
            return Ok(FileWindow {
                offset,
                bytes: Vec::new(),
                file_len: current.len,
                version: self.baseline_version.clone(),
                backing: BackingKind::Buffered,
            });
        }

        let available = current.len.saturating_sub(offset);
        let to_read = (len as u64).min(available) as usize;
        if to_read == 0 {
            return Ok(FileWindow {
                offset,
                bytes: Vec::new(),
                file_len: current.len,
                version: self.baseline_version.clone(),
                backing: BackingKind::Buffered,
            });
        }

        let (bytes, backing) = match self.policy {
            AccessPolicy::Live => (
                read_at_until_full(&self.file, offset, to_read)?,
                BackingKind::Buffered,
            ),
            AccessPolicy::Stable | AccessPolicy::Snapshot => {
                read_with_fallback(&self.file, offset, to_read, mmap_read)?
            }
        };

        // Re-check after the read so a truncate/replace racing this window is
        // reported and the bytes above are discarded rather than returned.
        let after = self.verify_current()?;
        if bytes.len() != to_read {
            return Err(WindowError::UnexpectedEnd {
                offset,
                requested: to_read,
                available: bytes.len(),
            });
        }
        Ok(FileWindow {
            offset,
            bytes,
            file_len: after.len,
            version: self.baseline_version.clone(),
            backing,
        })
    }

    /// Like [`Self::read_window`], but fails if the window is cut short by EOF.
    pub fn read_exact(&self, offset: u64, len: usize) -> Result<FileWindow, WindowError> {
        let window = self.read_window(offset, len)?;
        if window.len() != len {
            return Err(WindowError::UnexpectedEnd {
                offset,
                requested: len,
                available: window.len(),
            });
        }
        Ok(window)
    }

    fn verify_current(&self) -> Result<Fingerprint, WindowError> {
        if self.check_source_path {
            check_source_current(&self.path, &self.file, &self.baseline_meta)
        } else {
            let meta = self.file.metadata()?;
            let current = fingerprint_of(&meta);
            if current == self.baseline_meta {
                Ok(current)
            } else {
                Err(WindowError::FileChanged(classify_change(
                    &self.baseline_meta,
                    &current,
                )))
            }
        }
    }
}

fn check_source_current(
    path: &Path,
    descriptor: &File,
    baseline: &Fingerprint,
) -> Result<Fingerprint, WindowError> {
    let descriptor_meta = descriptor.metadata()?;
    let path_meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(WindowError::FileChanged(FileChange::Removed));
        }
        Err(error) => return Err(error.into()),
    };
    if !path_meta.is_file() {
        return Err(WindowError::FileChanged(FileChange::Replaced {
            expected: baseline.identity,
            actual: identity_of(&path_meta),
        }));
    }
    let descriptor_identity = identity_of(&descriptor_meta);
    let path_identity = identity_of(&path_meta);
    if let (Some(descriptor_id), Some(path_id)) = (descriptor_identity, path_identity) {
        if descriptor_id != path_id {
            return Err(WindowError::FileChanged(FileChange::Replaced {
                expected: Some(descriptor_id),
                actual: Some(path_id),
            }));
        }
    } else {
        let descriptor_fp = fingerprint_of(&descriptor_meta);
        let path_fp = fingerprint_of(&path_meta);
        if descriptor_fp.len != path_fp.len
            || descriptor_fp.modified != path_fp.modified
            || descriptor_fp.changed != path_fp.changed
        {
            return Err(WindowError::FileChanged(FileChange::Replaced {
                expected: baseline.identity,
                actual: path_identity,
            }));
        }
    }

    let current = fingerprint_of(&descriptor_meta);
    if current == *baseline {
        Ok(current)
    } else {
        Err(WindowError::FileChanged(classify_change(
            baseline, &current,
        )))
    }
}

fn open_read_only_nonblocking(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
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

        options.custom_flags(O_NONBLOCK);
    }
    options.open(path)
}

fn create_snapshot_file() -> io::Result<(PathBuf, File, bool)> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir();
    loop {
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!(
            ".rustpad-t082-snapshot-{}-{number}.tmp",
            std::process::id()
        ));
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&path) {
            Ok(file) => {
                #[cfg(unix)]
                {
                    if fs::remove_file(&path).is_ok() {
                        return Ok((path, file, true));
                    }
                }
                return Ok((path, file, false));
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
}

fn create_snapshot(
    path: &Path,
    source: &File,
    baseline: &Fingerprint,
) -> Result<(File, Option<PathBuf>), WindowError> {
    let (temp_path, mut target, unlinked) = create_snapshot_file()?;
    let outcome = (|| -> Result<(), WindowError> {
        let mut buffer = vec![0u8; SNAPSHOT_CHUNK_BYTES];
        let mut offset = 0u64;
        while offset < baseline.len {
            let wanted = ((baseline.len - offset) as usize).min(buffer.len());
            let read = loop {
                match read_at_some(source, offset, &mut buffer[..wanted]) {
                    Ok(0) => break 0,
                    Ok(n) => break n,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error.into()),
                }
            };
            if read == 0 {
                break;
            }
            target.write_all(&buffer[..read])?;
            offset += read as u64;
        }
        target.flush()?;
        // If the source was truncated, grown or replaced during the copy,
        // discard the partial snapshot and report the change.
        check_source_current(path, source, baseline)?;
        Ok(())
    })();
    if let Err(error) = outcome {
        drop(target);
        let _ = fs::remove_file(&temp_path);
        return Err(error);
    }
    Ok((target, if unlinked { None } else { Some(temp_path) }))
}

fn read_at_until_full(file: &File, offset: u64, len: usize) -> Result<Vec<u8>, WindowError> {
    let mut bytes = vec![0u8; len];
    let mut done = 0usize;
    while done < len {
        match read_at_some(file, offset + done as u64, &mut bytes[done..]) {
            Ok(0) => break,
            Ok(read) => done += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
    bytes.truncate(done);
    Ok(bytes)
}

fn read_with_fallback<F>(
    file: &File,
    offset: u64,
    len: usize,
    mapper: F,
) -> Result<(Vec<u8>, BackingKind), WindowError>
where
    F: FnOnce(&File, u64, usize) -> io::Result<Vec<u8>>,
{
    match mapper(file, offset, len) {
        Ok(bytes) if bytes.len() == len => Ok((bytes, BackingKind::Mapped)),
        Ok(_) | Err(_) => {
            let bytes = read_at_until_full(file, offset, len)?;
            Ok((bytes, BackingKind::Buffered))
        }
    }
}

#[cfg(unix)]
fn read_at_some(file: &File, offset: u64, buffer: &mut [u8]) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;
    file.read_at(buffer, offset)
}

#[cfg(not(unix))]
fn read_at_some(file: &File, offset: u64, buffer: &mut [u8]) -> io::Result<usize> {
    use std::io::{Read, Seek, SeekFrom};
    let mut copy = file.try_clone()?;
    copy.seek(SeekFrom::Start(offset))?;
    copy.read(buffer)
}

#[cfg(unix)]
fn mmap_read(file: &File, offset: u64, len: usize) -> io::Result<Vec<u8>> {
    use std::ffi::c_void;
    use std::os::raw::c_long;
    use std::os::unix::io::AsRawFd;
    use std::ptr::null_mut;

    extern "C" {
        fn mmap(
            addr: *mut c_void,
            length: usize,
            prot: i32,
            flags: i32,
            fd: i32,
            offset: c_long,
        ) -> *mut c_void;
        fn munmap(addr: *mut c_void, length: usize) -> i32;
    }

    const PROT_READ: i32 = 1;
    const MAP_PRIVATE: i32 = 2;

    if len == 0 {
        return Ok(Vec::new());
    }
    let aligned = offset - (offset % MAP_ALIGNMENT);
    let delta = (offset - aligned) as usize;
    let map_len = delta.checked_add(len).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "memory-mapped window length overflow",
        )
    })?;
    // SAFETY: mapping one bounded read-only private region of this open
    // descriptor. The offset is a multiple of MAP_ALIGNMENT (a multiple of
    // common page sizes), the mapped length covers delta + len, and the
    // mapping is unmapped before returning the copied bytes.
    let base = unsafe {
        mmap(
            null_mut(),
            map_len,
            PROT_READ,
            MAP_PRIVATE,
            file.as_raw_fd(),
            aligned as c_long,
        )
    };
    if base as usize == usize::MAX {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `delta + len <= map_len` by construction and the mapping is
    // readable for `map_len` bytes. The mapping remains valid until `munmap`
    // below, and we copy out before unmapping.
    let bytes = unsafe { std::slice::from_raw_parts((base as *const u8).add(delta), len) }.to_vec();
    // SAFETY: unmapping the exact base and length returned by mmap above.
    let _ = unsafe { munmap(base, map_len) };
    Ok(bytes)
}

#[cfg(not(unix))]
fn mmap_read(_file: &File, _offset: u64, _len: usize) -> io::Result<Vec<u8>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "memory mapping is not available on this platform",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, SeekFrom, Write};
    use std::sync::atomic::AtomicU64;

    #[cfg(target_os = "linux")]
    fn rss_kib() -> Option<u64> {
        let status = fs::read_to_string("/proc/self/status").ok()?;
        status.lines().find_map(|line| {
            let rest = line.strip_prefix("VmRSS:")?;
            rest.split_whitespace().next()?.parse().ok()
        })
    }

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let directory = std::env::temp_dir().join(format!(
                "rustpad-t082-{tag}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&directory);
            fs::create_dir_all(&directory).unwrap();
            Self(directory)
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn t082_bounded_windows_read_spans_of_large_file_at_boundaries() {
        const FILE_LEN: u64 = 1 << 30; // 1 GiB, sparse on common filesystems.
        let scratch = Scratch::new("large");
        let path = scratch.path("large.bin");

        // Place deterministic markers at the start, across a 64 KiB window
        // boundary, in the middle and at the very end, leaving sparse zeros
        // elsewhere so the test itself stays small and fast.
        let markers: Vec<(u64, Vec<u8>)> = vec![
            (0, b"start-marker-0000".to_vec()),
            (
                DEFAULT_WINDOW_BYTES as u64 - 8,
                b"crosses-64k-boundary!".to_vec(),
            ),
            ((FILE_LEN / 2) - 6, b"middle-marker-xyz".to_vec()),
            (FILE_LEN - 17, b"tail-marker-12345".to_vec()),
        ];
        {
            let mut file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&path)
                .unwrap();
            file.set_len(FILE_LEN).unwrap();
            for (offset, bytes) in &markers {
                file.seek(SeekFrom::Start(*offset)).unwrap();
                file.write_all(bytes).unwrap();
            }
            file.sync_all().unwrap();
        }
        let expected_byte = |offset: u64| -> u8 {
            for (start, bytes) in &markers {
                if offset >= *start && offset < *start + bytes.len() as u64 {
                    return bytes[(offset - *start) as usize];
                }
            }
            0
        };

        let windowed = WindowedFile::open(&path).unwrap();
        assert_eq!(windowed.policy(), AccessPolicy::Live);
        assert_eq!(windowed.window_budget(), DEFAULT_WINDOW_BYTES);
        assert_eq!(windowed.len(), FILE_LEN);

        for (offset, bytes) in &markers {
            let window = windowed.read_exact(*offset, bytes.len()).unwrap();
            assert_eq!(window.offset(), *offset);
            assert_eq!(window.as_bytes(), bytes.as_slice());
            assert_eq!(window.backing(), BackingKind::Buffered);
            assert_eq!(window.file_len(), FILE_LEN);
            assert_eq!(window.version(), windowed.version());
        }

        // Boundary requests at the beginning, around the window budget, and
        // at/after EOF.
        let boundaries: &[(u64, usize)] = &[
            (0, 1),
            (0, DEFAULT_WINDOW_BYTES),
            (DEFAULT_WINDOW_BYTES as u64 - 1, 2),
            (DEFAULT_WINDOW_BYTES as u64, DEFAULT_WINDOW_BYTES),
            (FILE_LEN / 2, DEFAULT_WINDOW_BYTES),
            (FILE_LEN - DEFAULT_WINDOW_BYTES as u64, DEFAULT_WINDOW_BYTES),
            (FILE_LEN - 1, DEFAULT_WINDOW_BYTES),
            (FILE_LEN, DEFAULT_WINDOW_BYTES),
            (FILE_LEN + 100, DEFAULT_WINDOW_BYTES),
        ];
        for &(offset, len) in boundaries {
            let window = windowed.read_window(offset, len).unwrap();
            assert!(window.len() <= DEFAULT_WINDOW_BYTES);
            let expected_len = (FILE_LEN.saturating_sub(offset) as usize).min(len);
            assert_eq!(window.len(), expected_len, "offset {offset} len {len}");
            for (index, byte) in window.as_bytes().iter().enumerate() {
                assert_eq!(
                    *byte,
                    expected_byte(offset + index as u64),
                    "byte at {}",
                    offset + index as u64
                );
            }
            if offset >= FILE_LEN {
                assert!(window.is_empty());
                assert!(window.is_eof());
            }
        }

        // Deterministic pseudo-random spans across the whole 1 GiB file.
        #[cfg(target_os = "linux")]
        let rss_before = rss_kib();
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut max_seen = 0usize;
        for iteration in 0..64u64 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let offset = state % FILE_LEN;
            let len = (((state >> 32) as usize) % DEFAULT_WINDOW_BYTES) + 1;
            let window = windowed.read_window(offset, len).unwrap();
            max_seen = max_seen.max(window.len());
            assert!(window.len() <= DEFAULT_WINDOW_BYTES);
            assert_eq!(window.offset(), offset);
            let expected_len = (FILE_LEN - offset) as usize;
            assert_eq!(window.len(), len.min(expected_len), "iteration {iteration}");
            for (index, byte) in window.as_bytes().iter().enumerate() {
                assert_eq!(
                    *byte,
                    expected_byte(offset + index as u64),
                    "iteration {iteration} byte {}",
                    offset + index as u64
                );
            }
        }
        assert!(max_seen > 0 && max_seen <= DEFAULT_WINDOW_BYTES);
        #[cfg(target_os = "linux")]
        if let (Some(before), Some(after)) = (rss_before, rss_kib()) {
            // A full-file read would grow RSS by roughly 1 GiB. Reading many
            // bounded windows must leave resident memory essentially flat;
            // allow headroom for allocator caches and parallel tests.
            assert!(
                after <= before + 256 * 1024,
                "RSS grew from {before} KiB to {after} KiB while reading 1 GiB in windows"
            );
        }
        assert!(windowed.verify_unchanged().is_ok());

        // Requests over the visible budget and overflowing offsets are errors
        // rather than oversized allocations.
        assert!(matches!(
            windowed.read_window(0, DEFAULT_WINDOW_BYTES + 1),
            Err(WindowError::RequestTooLarge { .. })
        ));
        assert!(matches!(
            windowed.read_window(u64::MAX, 2),
            Err(WindowError::OffsetOverflow { .. })
        ));
    }

    #[test]
    fn t082_utf8_and_crlf_cross_window_boundaries() {
        let scratch = Scratch::new("boundaries");
        let path = scratch.path("mixed.txt");
        let text = "aé🦀文\r\nb\r\nİstanbul\nno-final\n";
        fs::write(&path, text.as_bytes()).unwrap();

        let windowed =
            WindowedFile::open_with(&path, WindowConfig::live().with_window_bytes(7)).unwrap();
        let mut rebuilt = Vec::new();
        let mut offset = 0u64;
        while offset < windowed.len() {
            let window = windowed.read_window(offset, 7).unwrap();
            assert!(window.len() <= 7);
            rebuilt.extend_from_slice(window.as_bytes());
            offset = window.end();
        }
        assert_eq!(rebuilt, text.as_bytes());
        assert_eq!(String::from_utf8(rebuilt).unwrap(), text);
        assert!(text.ends_with('\n'));
        // Reading at the final byte and one past EOF does not invent bytes.
        let last = windowed.read_window(windowed.len() - 1, 7).unwrap();
        assert_eq!(last.as_bytes(), b"\n");
        assert!(last.is_eof());
        let past = windowed.read_window(windowed.len(), 7).unwrap();
        assert!(past.is_empty());

        // Missing final newline is preserved too.
        let no_final = scratch.path("no-final.txt");
        fs::write(&no_final, "line1\r\nline2").unwrap();
        let windowed =
            WindowedFile::open_with(&no_final, WindowConfig::live().with_window_bytes(4)).unwrap();
        let end = windowed.read_window(windowed.len() - 3, 4).unwrap();
        assert_eq!(end.as_bytes(), b"ne2");
        assert!(end.is_eof());
        assert_eq!(fs::read(&no_final).unwrap(), b"line1\r\nline2");
    }

    #[test]
    fn t082_truncation_and_replacement_reject_stale_windows() {
        let scratch = Scratch::new("changes");
        let path = scratch.path("live.log");
        let original: Vec<u8> = (0..2048u32).map(|n| (n % 251) as u8).collect();
        fs::write(&path, &original).unwrap();

        let mut windowed = WindowedFile::open(&path).unwrap();
        assert_eq!(windowed.len(), original.len() as u64);
        let first = windowed.read_window(0, 128).unwrap();
        assert_eq!(first.as_bytes(), &original[..128]);

        // Truncate in place (same inode): both an early window and a window
        // near the old end must fail instead of returning old bytes.
        OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(100)
            .unwrap();
        for offset in [0u64, 900u64, 2040u64] {
            match windowed.read_window(offset, 128) {
                Err(WindowError::FileChanged(FileChange::Truncated {
                    expected_len,
                    actual_len,
                })) => {
                    assert_eq!(expected_len, original.len() as u64);
                    assert_eq!(actual_len, 100);
                }
                other => panic!("offset {offset}: expected truncation, got {other:?}"),
            }
        }
        assert!(matches!(
            windowed.verify_unchanged(),
            Err(WindowError::FileChanged(FileChange::Truncated { .. }))
        ));

        // Reopen adopts the truncated version; no stale tail remains.
        windowed.reopen().unwrap();
        assert_eq!(windowed.len(), 100);
        let after_truncate = windowed.read_window(0, 128).unwrap();
        assert_eq!(after_truncate.as_bytes(), &original[..100]);
        assert!(windowed.read_window(100, 16).unwrap().is_empty());

        // Growing the same file is reported too.
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"appended")
            .unwrap();
        assert!(matches!(
            windowed.read_window(0, 16),
            Err(WindowError::FileChanged(FileChange::Grown { .. }))
        ));
        windowed.reopen().unwrap();
        assert_eq!(windowed.len(), 108);
        assert_eq!(
            windowed.read_window(100, 16).unwrap().as_bytes(),
            b"appended"
        );

        // Same-size in-place modification is detected via change metadata.
        let before = fs::read(&path).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let mut rewritten = before.clone();
        rewritten[0] ^= 0xFF;
        fs::write(&path, &rewritten).unwrap();
        assert!(matches!(
            windowed.read_window(0, 16),
            Err(WindowError::FileChanged(FileChange::Modified { .. }))
        ));
        windowed.reopen().unwrap();
        assert_eq!(
            windowed.read_window(0, 1).unwrap().as_bytes(),
            &[rewritten[0]]
        );

        // Atomic replacement: old descriptor must never leak stale bytes.
        let stale_bytes = fs::read(&path).unwrap();
        let replacement = scratch.path("replacement.tmp");
        let fresh = b"new-file-after-replacement\n".repeat(8);
        fs::write(&replacement, &fresh).unwrap();
        fs::rename(&replacement, &path).unwrap();
        match windowed.read_window(0, 32) {
            Err(WindowError::FileChanged(FileChange::Replaced { .. })) => {}
            other => panic!("expected replacement error, got {other:?}"),
        }
        assert!(!fresh.starts_with(&stale_bytes[..fresh.len().min(stale_bytes.len())]));
        windowed.reopen().unwrap();
        assert_eq!(windowed.len(), fresh.len() as u64);
        assert_eq!(
            windowed.read_window(0, 32).unwrap().as_bytes(),
            &fresh[..32]
        );

        // Removal is distinct from replacement, and a failed reopen keeps the
        // existing handle intact for the caller to recover or close.
        fs::remove_file(&path).unwrap();
        assert!(matches!(
            windowed.read_window(0, 16),
            Err(WindowError::FileChanged(FileChange::Removed))
        ));
        assert!(matches!(windowed.reopen(), Err(WindowError::Io(_))));
        assert_eq!(windowed.len(), fresh.len() as u64);
        assert!(matches!(
            windowed.verify_unchanged(),
            Err(WindowError::FileChanged(FileChange::Removed))
        ));
    }

    #[test]
    fn t082_live_reads_are_buffered_and_snapshot_is_isolated() {
        let scratch = Scratch::new("mapping");
        let path = scratch.path("data.bin");
        let pattern: Vec<u8> = (0..200_000u32).map(|n| (n % 239) as u8).collect();
        fs::write(&path, &pattern).unwrap();

        // Default live policy never maps, even for a writable source.
        let live = WindowedFile::open(&path).unwrap();
        let live_window = live.read_window(64 * 1024 - 17, 4096).unwrap();
        assert_eq!(live_window.backing(), BackingKind::Buffered);
        assert_eq!(
            live_window.as_bytes(),
            &pattern[64 * 1024 - 17..64 * 1024 - 17 + 4096]
        );

        // Stable mapping reads exact unaligned spans across 64 KiB alignment
        // boundaries; the mapped bytes match the buffered source.
        let stable = WindowedFile::open_stable(&path).unwrap();
        for &(offset, len) in &[
            (0u64, 1024usize),
            (64 * 1024 - 17, 4096),
            (64 * 1024 - 1, 8192),
            (128 * 1024 + 13, 32_768),
        ] {
            let mapped = stable.read_exact(offset, len).unwrap();
            #[cfg(unix)]
            assert_eq!(mapped.backing(), BackingKind::Mapped);
            assert_eq!(
                mapped.as_bytes(),
                &pattern[offset as usize..offset as usize + len]
            );
        }

        // Snapshot freezes the opened version in a private file. Truncating
        // and replacing the source afterwards neither crashes nor changes it.
        let snapshot = WindowedFile::open_snapshot(&path).unwrap();
        assert_eq!(snapshot.policy(), AccessPolicy::Snapshot);
        assert_eq!(snapshot.len(), pattern.len() as u64);
        let snapshot_window = snapshot.read_window(1000, 4096).unwrap();
        #[cfg(unix)]
        assert_eq!(snapshot_window.backing(), BackingKind::Mapped);
        assert_eq!(snapshot_window.as_bytes(), &pattern[1000..1000 + 4096]);

        OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(10)
            .unwrap();
        let replacement = scratch.path("data.new");
        fs::write(&replacement, b"replacement bytes").unwrap();
        fs::rename(&replacement, &path).unwrap();

        let still = snapshot.read_window(1000, 4096).unwrap();
        assert_eq!(still.as_bytes(), &pattern[1000..1000 + 4096]);
        assert!(snapshot.verify_unchanged().is_ok());
        assert!(snapshot.read_window(snapshot.len(), 16).unwrap().is_empty());

        // Stable still detects that the path was replaced between windows.
        match stable.read_window(0, 16) {
            Err(WindowError::FileChanged(FileChange::Replaced { .. })) => {}
            other => panic!("stable replacement must be reported, got {other:?}"),
        }
    }

    #[test]
    fn t082_snapshot_file_creation_returns_private_handle() {
        let (path, file, unlinked) = create_snapshot_file().unwrap();
        assert!(file.metadata().unwrap().is_file());
        #[cfg(unix)]
        {
            assert!(unlinked, "private snapshot file should be unlinked");
            assert!(fs::metadata(&path).is_err());
        }
        #[cfg(not(unix))]
        {
            assert!(!unlinked);
            drop(file);
            let _ = fs::remove_file(&path);
        }
    }

    #[test]
    fn t082_mapping_failure_falls_back_to_bounded_buffered_read() {
        let scratch = Scratch::new("fallback");
        let path = scratch.path("fallback.bin");
        let data: Vec<u8> = (0..70_000u32).map(|n| (n % 253) as u8).collect();
        fs::write(&path, &data).unwrap();
        let file = File::open(&path).unwrap();

        let (bytes, backing) = read_with_fallback(&file, 65_500, 1024, |_, _, _| {
            Err(io::Error::other("forced mapping failure"))
        })
        .unwrap();
        assert_eq!(backing, BackingKind::Buffered);
        assert_eq!(bytes, &data[65_500..65_500 + 1024]);

        // A partial mapper result is rejected rather than returned short.
        let (bytes, backing) =
            read_with_fallback(&file, 0, 64, |_, _, _| Ok(vec![1, 2, 3])).unwrap();
        assert_eq!(backing, BackingKind::Buffered);
        assert_eq!(bytes, &data[..64]);
    }

    #[test]
    fn t082_non_regular_paths_and_invalid_requests_are_rejected() {
        let scratch = Scratch::new("invalid");
        let missing = scratch.path("missing.txt");
        assert!(matches!(
            WindowedFile::open(&missing),
            Err(WindowError::Io(_))
        ));
        assert!(matches!(
            WindowedFile::open(&scratch.0),
            Err(WindowError::NotRegularFile(_))
        ));
        for size in [0usize, MAX_WINDOW_BYTES + 1] {
            assert!(matches!(
                WindowedFile::open_with(
                    &scratch.path("unused"),
                    WindowConfig::live().with_window_bytes(size)
                ),
                Err(WindowError::InvalidWindowSize { .. })
            ));
        }

        let path = scratch.path("small.txt");
        fs::write(&path, b"0123456789").unwrap();
        let windowed =
            WindowedFile::open_with(&path, WindowConfig::live().with_window_bytes(4)).unwrap();
        assert!(matches!(
            windowed.read_window(0, 5),
            Err(WindowError::RequestTooLarge { .. })
        ));
        assert!(matches!(
            windowed.read_exact(8, 4),
            Err(WindowError::UnexpectedEnd { .. })
        ));
        assert_eq!(windowed.read_window(8, 4).unwrap().as_bytes(), b"89");

        #[cfg(unix)]
        {
            let fifo = scratch.path("pipe.fifo");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .expect("run mkfifo");
            assert!(status.success(), "mkfifo failed");
            // Opening a FIFO must not block waiting for a writer; the opened
            // descriptor is inspected and rejected as non-regular.
            assert!(matches!(
                WindowedFile::open(&fifo),
                Err(WindowError::NotRegularFile(_))
            ));
        }
    }
}
