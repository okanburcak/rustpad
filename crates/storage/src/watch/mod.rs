//! Watching an open file for external changes (T055).
//!
//! `FileWatcher` is a small, dependency-free polling watcher built on the
//! standard library. One poll compares the current on-disk snapshot (metadata,
//! file identity and a content digest) with the previous snapshot and reports
//! at most one meaningful [`WatchEvent`]. Repeated polls without a change are
//! quiet, and several writes that happen between polls collapse into one
//! notification.
//!
//! The watcher is shared safely: cloning a `FileWatcher` yields another handle
//! to the same state, so split views of one document observe one stream of
//! events. It never runs its own thread and never blocks the caller beyond
//! reading the watched file; callers choose how often to poll.
//!
//! Editor saves are distinguished from external updates in two ways:
//!
//! * Before writing, call [`FileWatcher::expect_save_bytes`] (or
//!   [`FileWatcher::expect_self_save_text`]). The next poll that sees exactly
//!   those bytes adopts them as the new baseline and emits no event, even if the
//!   save is an atomic rename.
//! * After an already completed save, [`FileWatcher::note_self_save`] rebases
//!   the snapshot immediately.
//!
//! Both mechanisms rely on the content written by the editor, not merely on a
//! timestamp, so an external edit that happens to race with a save is reported
//! instead of being mistaken for the editor's own write.

use std::collections::VecDeque;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use crate::files::{encode_checked, observed_oversized_length, open_regular_nonblocking};
use crate::{FileFormat, StorageError};

/// Stable identity of a file on filesystems that expose one (device + inode on
/// Unix). Atomic replacement changes this identity even when the path stays the
/// same and the bytes are unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FileIdentity {
    pub device: u64,
    pub inode: u64,
}

/// Observable state of the watched file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileVersion {
    pub len: u64,
    pub modified: Option<SystemTime>,
    pub digest: u64,
    pub identity: Option<FileIdentity>,
}

impl FileVersion {
    /// The version described by bytes that were already read from a
    /// descriptor with the given metadata. Performs no I/O, so a background
    /// open can compute the watcher baseline off the UI thread.
    pub fn of_loaded_bytes(
        bytes: &[u8],
        modified: Option<SystemTime>,
        identity: Option<FileIdentity>,
    ) -> Self {
        Self {
            len: bytes.len() as u64,
            modified,
            digest: digest(bytes),
            identity,
        }
    }
}

/// What happened to the watched path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    /// The path appeared where no file existed before.
    Created,
    /// Existing file content or metadata changed in place.
    Modified,
    /// The same file (same identity) grew and kept its previous bytes.
    Appended { added: u64 },
    /// The path now names a different file, typically an atomic
    /// rename-over-target save or replacement.
    Replaced,
    /// The watched path no longer exists.
    Removed,
    /// The watched path was renamed to another name in the same directory.
    Renamed { to: PathBuf },
}

/// One meaningful notification emitted by [`FileWatcher::poll`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchEvent {
    /// The watched path (the old path for [`ChangeKind::Renamed`] and
    /// [`ChangeKind::Removed`]).
    pub path: PathBuf,
    pub kind: ChangeKind,
    /// State of the watched path after the change, or `None` once it is gone.
    pub version: Option<FileVersion>,
}

impl WatchEvent {
    pub fn kind(&self) -> &ChangeKind {
        &self.kind
    }

    /// True when the file was deleted/moved away and has no new version.
    pub fn is_gone(&self) -> bool {
        self.version.is_none()
    }
}

/// Backwards-friendly alias used by some callers.
pub type FileEvent = WatchEvent;

#[derive(Clone, Debug)]
struct Snapshot {
    exists: bool,
    version: Option<FileVersion>,
}

impl Snapshot {
    fn missing() -> Self {
        Self {
            exists: false,
            version: None,
        }
    }

    fn capture(path: &Path) -> Self {
        Self::capture_within(path, None).unwrap_or_else(|_| Self::missing())
    }

    fn capture_bounded(path: &Path, limit: u64) -> Result<Self, u64> {
        Self::capture_within(path, Some(limit))
    }

    fn capture_within(path: &Path, limit: Option<u64>) -> Result<Self, u64> {
        let Some((mut file, meta)) = open_regular_nonblocking(path).ok() else {
            return Ok(Self::missing());
        };
        if let Some(limit) = limit {
            if meta.len() > limit {
                return Err(meta.len());
            }
        }
        let stream_limit = limit.map(|limit| limit.saturating_add(1));
        let Ok((len, digest)) = stream_digest(&mut file, stream_limit) else {
            return Ok(Self::missing());
        };
        if let Some(limit) = limit {
            if len > limit {
                return Err(observed_oversized_length(&file, meta.len().max(len)));
            }
        }
        let modified = meta.modified().ok();
        let identity = identity_of(&meta);
        Ok(Self {
            exists: true,
            version: Some(FileVersion {
                len,
                modified,
                digest,
                identity,
            }),
        })
    }
}

impl PartialEq for Snapshot {
    fn eq(&self, other: &Self) -> bool {
        self.exists == other.exists && self.version == other.version
    }
}

impl Eq for Snapshot {}

#[cfg(unix)]
fn identity_of(meta: &fs::Metadata) -> Option<FileIdentity> {
    use std::os::unix::fs::MetadataExt;
    Some(FileIdentity {
        device: meta.dev(),
        inode: meta.ino(),
    })
}

#[cfg(not(unix))]
fn identity_of(_meta: &fs::Metadata) -> Option<FileIdentity> {
    None
}

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
const STREAM_BUFFER: usize = 8 * 1024;

fn fnv_update(mut hash: u64, bytes: &[u8]) -> u64 {
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

/// FNV-1a 64-bit digest. Used only for equality checks between snapshots, not
/// for security.
fn digest(bytes: &[u8]) -> u64 {
    fnv_update(FNV_OFFSET, bytes)
}

/// Stream a full file or only its first `limit` bytes through a fixed-size
/// buffer. Returns `(bytes read, digest)`.
fn stream_digest(file: &mut fs::File, limit: Option<u64>) -> io::Result<(u64, u64)> {
    let mut hash = FNV_OFFSET;
    let mut total = 0u64;
    let mut buffer = [0u8; STREAM_BUFFER];
    loop {
        let wanted = match limit {
            Some(limit) => {
                if total >= limit {
                    break;
                }
                (limit - total).min(STREAM_BUFFER as u64) as usize
            }
            None => STREAM_BUFFER,
        };
        let read = match file.read(&mut buffer[..wanted]) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        hash = fnv_update(hash, &buffer[..read]);
        total += read as u64;
    }
    Ok((total, hash))
}

/// Verify that the file's first `prefix_len` bytes still match `prefix_digest`,
/// streaming only the prefix instead of allocating the whole file.
fn prefix_matches(path: &Path, prefix_len: u64, prefix_digest: u64, total_len: u64) -> bool {
    let Some((mut file, meta)) = open_regular_nonblocking(path).ok() else {
        return false;
    };
    if meta.len() != total_len {
        return false;
    }
    match stream_digest(&mut file, Some(prefix_len)) {
        Ok((read, digest)) => read == prefix_len && digest == prefix_digest,
        Err(_) => false,
    }
}

#[derive(Clone, Copy, Debug)]
struct ExpectedSave {
    len: u64,
    digest: u64,
}

impl ExpectedSave {
    fn from_bytes(bytes: &[u8]) -> Self {
        Self {
            len: bytes.len() as u64,
            digest: digest(bytes),
        }
    }

    fn matches(&self, version: &FileVersion) -> bool {
        self.len == version.len && self.digest == version.digest
    }
}

struct State {
    path: PathBuf,
    baseline: Snapshot,
    pending_self_saves: VecDeque<ExpectedSave>,
}

/// Handle to the watch state of one open document. Clones share the same
/// state, which lets split views share a single watcher.
#[derive(Clone)]
pub struct FileWatcher {
    state: Arc<Mutex<State>>,
}

impl std::fmt::Debug for FileWatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("FileWatcher")
            .field("path", &state.path)
            .field("pending_self_saves", &state.pending_self_saves.len())
            .finish()
    }
}

impl FileWatcher {
    /// Start watching `path`. The current contents become the baseline, so no
    /// event is reported until the file changes.
    pub fn new(path: impl AsRef<Path>) -> Self {
        let path = path.as_ref();
        Self::with_baseline(path, Snapshot::capture(path))
    }

    /// Watch `path` with a baseline that was already captured (for example
    /// by an asynchronous open worker from the bytes it decoded), without
    /// reading the file again. A disk change after that capture is reported
    /// by the next poll.
    pub fn with_loaded_version(path: impl AsRef<Path>, version: FileVersion) -> Self {
        Self::with_baseline(
            path.as_ref(),
            Snapshot {
                exists: true,
                version: Some(version),
            },
        )
    }

    /// Watch an acknowledged missing file without absorbing a replacement
    /// that might already have appeared since it was observed.
    pub fn with_missing_version(path: impl AsRef<Path>) -> Self {
        Self::with_baseline(path.as_ref(), Snapshot::missing())
    }

    fn with_baseline(path: &Path, baseline: Snapshot) -> Self {
        Self {
            state: Arc::new(Mutex::new(State {
                path: path.to_path_buf(),
                baseline,
                pending_self_saves: VecDeque::new(),
            })),
        }
    }

    /// Replace the baseline of this (possibly shared) watcher with an
    /// already captured version, without I/O. Pending self-save expectations
    /// are cleared, as with [`Self::rebase_to_bytes`].
    pub fn rebase_to_version(&self, version: FileVersion) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.baseline = Snapshot {
            exists: true,
            version: Some(version),
        };
        state.pending_self_saves.clear();
    }

    /// Record a missing version without inspecting the path again.
    pub fn rebase_to_missing(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.baseline = Snapshot::missing();
        state.pending_self_saves.clear();
    }

    pub fn path(&self) -> PathBuf {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .path
            .clone()
    }

    /// Point the watcher at a new path (for example after Save As) and reset
    /// the baseline to that file's current state.
    pub fn set_path(&self, path: impl AsRef<Path>) {
        let path = path.as_ref().to_path_buf();
        let baseline = Snapshot::capture(&path);
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.path = path;
        state.baseline = baseline;
        state.pending_self_saves.clear();
    }

    /// Adopt the current on-disk state as the baseline without emitting an
    /// event. Useful after an explicitly approved reload.
    pub fn refresh(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.baseline = Snapshot::capture(&state.path);
        state.pending_self_saves.clear();
    }

    /// Make `bytes` (the exact content the editor buffer was decoded from or
    /// just wrote) the baseline. When the file on disk still holds exactly
    /// these bytes this equals [`Self::refresh`]. When it already differs —
    /// another program wrote between the editor's read and this call — the
    /// baseline keeps the editor's bytes, so the next [`Self::poll`] reports
    /// that change instead of silently absorbing it. Returns whether the disk
    /// currently matches `bytes`.
    pub fn rebase_to_bytes(&self, bytes: &[u8]) -> bool {
        self.rebase_to_matching_bytes(bytes).is_some()
    }

    /// Like [`Self::rebase_to_bytes`], returning descriptor metadata only if
    /// the file still matches the supplied bytes. A file that grew since the
    /// editor read or wrote it is never hashed beyond the expected length.
    pub fn rebase_to_matching_bytes(&self, bytes: &[u8]) -> Option<FileVersion> {
        let expected = ExpectedSave::from_bytes(bytes);
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let current = Snapshot::capture_bounded(&state.path, expected.len)
            .unwrap_or_else(|_| Snapshot::missing());
        let matched = current
            .version
            .as_ref()
            .filter(|version| expected.matches(version))
            .cloned();
        state.baseline = if matched.is_some() {
            current
        } else {
            Snapshot {
                exists: true,
                version: Some(FileVersion {
                    len: expected.len,
                    modified: None,
                    digest: expected.digest,
                    identity: current
                        .version
                        .as_ref()
                        .and_then(|version| version.identity),
                }),
            }
        };
        state.pending_self_saves.clear();
        matched
    }

    /// Record the exact bytes the editor is about to write. A subsequent poll
    /// that observes these bytes suppresses the event and advances the
    /// baseline. Call this before the write so a poll racing the save cannot
    /// mistake it for an external update.
    pub fn expect_save_bytes(&self, bytes: &[u8]) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .pending_self_saves
            .push_back(ExpectedSave::from_bytes(bytes));
        // Bound stale expectations from cancelled/failed saves.
        while state.pending_self_saves.len() > 8 {
            state.pending_self_saves.pop_front();
        }
    }

    /// Convenience wrapper that encodes `text` with `format` exactly as the
    /// storage layer will write it. Returns an encoding error without queuing
    /// anything when the bytes would not round-trip.
    pub fn expect_self_save_text(
        &self,
        text: &str,
        format: FileFormat,
    ) -> Result<(), StorageError> {
        let bytes = encode_checked(text, format)?;
        self.expect_save_bytes(&bytes);
        Ok(())
    }

    /// Alias for [`Self::expect_save_bytes`].
    pub fn expect_save(&self, bytes: &[u8]) {
        self.expect_save_bytes(bytes);
    }

    /// Rebase to the current on-disk state after a save already finished.
    pub fn note_self_save(&self) {
        self.refresh();
    }

    /// Rebase only if the current file contains `bytes`. Otherwise queue the
    /// bytes as an expected save and return `false` (the write may still be in
    /// flight or may have failed).
    pub fn note_self_save_bytes(&self, bytes: &[u8]) -> bool {
        let expected = ExpectedSave::from_bytes(bytes);
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let current = Snapshot::capture(&state.path);
        if current
            .version
            .as_ref()
            .is_some_and(|version| expected.matches(version))
        {
            state.baseline = current;
            state.pending_self_saves.clear();
            true
        } else {
            state.pending_self_saves.push_back(expected);
            while state.pending_self_saves.len() > 8 {
                state.pending_self_saves.pop_front();
            }
            false
        }
    }

    /// Alias for [`Self::note_self_save`].
    pub fn note_save(&self) {
        self.note_self_save();
    }

    /// Check the watched path once. Returns at most one event per observed
    /// change and never reports the same state twice.
    pub fn poll(&self) -> Option<WatchEvent> {
        self.poll_with_limit(None).ok().flatten()
    }

    /// Check the watched path once without reading more than `limit + 1`
    /// bytes. If the opened file is larger than `limit` (or grows past it
    /// while being read), returns `Err(observed_length)` without changing the
    /// baseline or pending self-save expectations.
    pub fn poll_bounded(&self, limit: u64) -> Result<Option<WatchEvent>, u64> {
        self.poll_with_limit(Some(limit))
    }

    fn poll_with_limit(&self, limit: Option<u64>) -> Result<Option<WatchEvent>, u64> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let current = Snapshot::capture_within(&state.path, limit)?;

        if current == state.baseline {
            return Ok(None);
        }

        // A self-save whose bytes match exactly is not an external update.
        if let Some(version) = &current.version {
            if state
                .pending_self_saves
                .iter()
                .any(|expected| expected.matches(version))
            {
                state.baseline = current;
                state.pending_self_saves.clear();
                return Ok(None);
            }
        }

        // Any observed change invalidates expectations for saves that did not
        // produce these bytes.
        state.pending_self_saves.clear();

        let previous = std::mem::replace(&mut state.baseline, current.clone());
        let kind = classify(&state.path, &previous, &current);
        Ok(Some(WatchEvent {
            path: state.path.clone(),
            kind,
            version: current.version,
        }))
    }
}

fn classify(path: &Path, previous: &Snapshot, current: &Snapshot) -> ChangeKind {
    match (&previous.version, &current.version) {
        (None, Some(_)) => ChangeKind::Created,
        (Some(old), None) => {
            if let Some(to) = find_renamed_destination(path, old.identity) {
                ChangeKind::Renamed { to }
            } else {
                ChangeKind::Removed
            }
        }
        (Some(old), Some(new)) => {
            if old.identity.is_some() && new.identity.is_some() && old.identity != new.identity {
                return ChangeKind::Replaced;
            }
            if new.len > old.len {
                // Same identity (or no identity support): verify that the old
                // prefix is untouched before calling this a pure append. Hash
                // only the prefix through a bounded streaming reader so a large
                // log is never allocated in full.
                if prefix_matches(path, old.len, old.digest, new.len) {
                    return ChangeKind::Appended {
                        added: new.len - old.len,
                    };
                }
            }
            ChangeKind::Modified
        }
        (None, None) => ChangeKind::Removed,
    }
}

/// When a watched path disappears, look for the same file identity under a
/// different name in the same directory, which detects a simple rename.
fn find_renamed_destination(path: &Path, identity: Option<FileIdentity>) -> Option<PathBuf> {
    let identity = identity?;
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let old_name = path.file_name()?;
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        if entry.file_name() == old_name {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_file() && identity_of(&meta) == Some(identity) {
            return Some(entry.path());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::LocalFiles;
    use crate::{FileStore, LineEnding};
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            static N: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "rustpad-t055-{tag}-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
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
    fn t055_external_write_reports_one_modified_event() {
        let scratch = Scratch::new("modified");
        let path = scratch.path("doc.txt");
        fs::write(&path, b"one\n").unwrap();
        let watcher = FileWatcher::new(&path);

        assert_eq!(watcher.poll(), None);
        fs::write(&path, b"two\n").unwrap();
        let event = watcher.poll().expect("change reported");
        assert_eq!(event.path, path);
        assert_eq!(event.kind, ChangeKind::Modified);
        assert!(event.version.is_some());
        // Duplicate polling does not repeat the notification.
        assert_eq!(watcher.poll(), None);
        assert_eq!(watcher.poll(), None);
    }

    #[test]
    fn t066_rebase_to_loaded_bytes_reports_writes_after_the_read() {
        let scratch = Scratch::new("rebase-bytes");
        let path = scratch.path("app.log");
        fs::write(&path, b"line\n").unwrap();
        // The editor read these bytes ...
        let loaded = fs::read(&path).unwrap();
        // ... another program appended before the baseline was taken ...
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"line\n").unwrap();
        file.sync_all().unwrap();
        drop(file);
        let watcher = FileWatcher::new(&path);
        assert!(!watcher.rebase_to_bytes(&loaded));
        // ... so the append is still reported instead of being absorbed.
        let event = watcher.poll().expect("write after the read reported");
        assert_eq!(event.kind, ChangeKind::Appended { added: 5 });
        assert_eq!(watcher.poll(), None);

        // When the disk still matches, rebasing is quiet like `refresh`.
        let current = fs::read(&path).unwrap();
        assert!(watcher.rebase_to_bytes(&current));
        assert_eq!(watcher.poll(), None);
    }

    #[test]
    fn t055_append_is_distinguished_and_prefix_rewrite_is_not_append() {
        let scratch = Scratch::new("append");
        let path = scratch.path("log.txt");
        fs::write(&path, b"first\n").unwrap();
        let watcher = FileWatcher::new(&path);

        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"second\n").unwrap();
        file.sync_all().unwrap();
        drop(file);
        let event = watcher.poll().expect("append reported");
        assert_eq!(event.kind, ChangeKind::Appended { added: 7 });
        assert_eq!(watcher.poll(), None);

        // Growing a file by replacing part of the prefix is a modification.
        fs::write(&path, b"FIRST\nsecond\nmore\n").unwrap();
        let event = watcher.poll().expect("rewrite reported");
        assert_eq!(event.kind, ChangeKind::Modified);
        assert_eq!(watcher.poll(), None);
    }

    #[test]
    fn t055_atomic_replacement_and_removal_each_report_once() {
        let scratch = Scratch::new("replace");
        let path = scratch.path("data.json");
        fs::write(&path, b"{\"v\":1}\n").unwrap();
        let watcher = FileWatcher::new(&path);
        let old_inode = watcher.poll();
        assert_eq!(old_inode, None);

        // Atomic replacement: write a sibling then rename it over the target.
        let temp = scratch.path("data.json.tmp");
        fs::write(&temp, b"{\"v\":2}\n").unwrap();
        fs::rename(&temp, &path).unwrap();
        let event = watcher.poll().expect("replacement reported");
        assert_eq!(event.kind, ChangeKind::Replaced);
        assert!(event.version.is_some());
        assert_eq!(watcher.poll(), None);

        fs::remove_file(&path).unwrap();
        let event = watcher.poll().expect("removal reported");
        assert_eq!(event.kind, ChangeKind::Removed);
        assert!(event.is_gone());
        // Removal is not reported twice even though the path stays absent.
        assert_eq!(watcher.poll(), None);
    }

    #[test]
    fn t055_rename_creation_and_missing_initial_file() {
        let scratch = Scratch::new("rename");
        let path = scratch.path("old.txt");
        let moved = scratch.path("new.txt");
        fs::write(&path, b"moving\n").unwrap();
        let watcher = FileWatcher::new(&path);

        fs::rename(&path, &moved).unwrap();
        let event = watcher.poll().expect("rename reported");
        assert_eq!(event.kind, ChangeKind::Renamed { to: moved.clone() });
        assert_eq!(watcher.poll(), None);

        // A watcher started before the file exists reports creation once.
        let fresh = scratch.path("fresh.txt");
        let creating = FileWatcher::new(&fresh);
        assert_eq!(creating.poll(), None);
        fs::write(&fresh, b"new\n").unwrap();
        let event = creating.poll().expect("creation reported");
        assert_eq!(event.kind, ChangeKind::Created);
        assert_eq!(creating.poll(), None);
    }

    #[test]
    fn t055_multiple_writes_between_polls_collapse_to_one_event() {
        let scratch = Scratch::new("collapse");
        let path = scratch.path("burst.txt");
        fs::write(&path, b"0").unwrap();
        let watcher = FileWatcher::new(&path);

        for n in 1..=20 {
            fs::write(&path, format!("{n}")).unwrap();
        }
        let event = watcher.poll().expect("one event");
        assert!(matches!(
            event.kind,
            ChangeKind::Modified | ChangeKind::Appended { .. }
        ));
        assert_eq!(watcher.poll(), None);
    }

    #[test]
    fn t055_editor_save_is_suppressed_without_reload_loop() {
        let scratch = Scratch::new("selfsave");
        let path = scratch.path("note.txt");
        let initial = "hello\r\n";
        fs::write(&path, initial).unwrap();
        let watcher = FileWatcher::new(&path);

        // Simulate the normal editor flow: announce the exact bytes that will
        // be written, perform the real atomic save, then poll repeatedly.
        let edited = "hello\r\nworld\r\n";
        let format = FileFormat {
            encoding: crate::Encoding::Utf8,
            line_ending: LineEnding::CrLf,
        };
        watcher.expect_self_save_text(edited, format).unwrap();
        LocalFiles.save(&path, edited, format).unwrap();
        assert_eq!(watcher.poll(), None, "own save must not reload");
        assert_eq!(watcher.poll(), None, "no reload loop");
        assert_eq!(fs::read_to_string(&path).unwrap(), edited);

        // Post-save rebasing also suppresses the editor's own write.
        watcher
            .expect_self_save_text("third\n", FileFormat::default())
            .unwrap();
        LocalFiles
            .save(&path, "third\n", FileFormat::default())
            .unwrap();
        watcher.note_self_save();
        assert_eq!(watcher.poll(), None);

        // A real external edit is still reported after self-saves.
        fs::write(&path, "external\n").unwrap();
        let event = watcher.poll().expect("external edit reported");
        assert_eq!(event.kind, ChangeKind::Modified);
        assert_eq!(watcher.poll(), None);
    }

    #[test]
    fn t055_external_edit_racing_a_queued_self_save_is_not_suppressed() {
        let scratch = Scratch::new("race");
        let path = scratch.path("race.txt");
        fs::write(&path, b"base\n").unwrap();
        let watcher = FileWatcher::new(&path);

        watcher.expect_save_bytes(b"editor\n");
        // An external writer changes the file before the editor's save lands.
        fs::write(&path, b"external\n").unwrap();
        let event = watcher.poll().expect("external change reported");
        assert_eq!(event.kind, ChangeKind::Modified);
        assert_eq!(watcher.poll(), None);

        // The stale expectation was discarded, so a later identical external
        // write cannot be mistaken for the old self-save.
        fs::write(&path, b"editor\n").unwrap();
        let event = watcher.poll().expect("later write reported");
        assert_eq!(event.kind, ChangeKind::Modified);
    }

    #[cfg(unix)]
    #[test]
    fn t055_bounded_regular_file_watcher() {
        let scratch = Scratch::new("bounded");
        let path = scratch.path("stream.bin");
        // Larger than the fixed 8 KiB streaming buffer so both the full digest
        // and the append-prefix digest cross buffer boundaries.
        let mut initial = vec![b'a'; 24 * 1024];
        initial.extend_from_slice(b"tail\n");
        fs::write(&path, &initial).unwrap();
        let watcher = FileWatcher::new(&path);
        assert_eq!(watcher.poll(), None);

        // Real append: the prefix digest is streamed, not read in full.
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(&vec![b'b'; 20 * 1024]).unwrap();
        file.sync_all().unwrap();
        drop(file);
        let event = watcher.poll().expect("large append reported");
        assert_eq!(event.kind, ChangeKind::Appended { added: 20480 });
        assert_eq!(watcher.poll(), None);

        // Real atomic replacement is still reported as a replacement even when
        // the new file has a longer size and shares the same first bytes.
        let temp = scratch.path("stream.bin.tmp");
        let mut replacement = initial.clone();
        replacement.extend_from_slice(&vec![b'c'; 4096]);
        fs::write(&temp, &replacement).unwrap();
        fs::rename(&temp, &path).unwrap();
        let event = watcher.poll().expect("large replacement reported");
        assert_eq!(event.kind, ChangeKind::Replaced);
        assert_eq!(watcher.poll(), None);

        // A FIFO must never block the watcher and is not treated as a regular
        // file: replacing the watched file with one reports removal.
        let fifo = scratch.path("stream.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("run mkfifo");
        assert!(status.success(), "mkfifo failed");

        let fifo_watcher = FileWatcher::new(&fifo);
        assert_eq!(fifo_watcher.poll(), None);
        assert!(fifo_watcher.path() == fifo);

        fs::remove_file(&path).unwrap();
        fs::rename(&fifo, &path).unwrap();
        let event = watcher.poll().expect("replacement by FIFO reported");
        assert_eq!(event.kind, ChangeKind::Removed);
        assert!(event.is_gone());
        assert_eq!(watcher.poll(), None);
        // Polling the FIFO directly still does not block or emit events.
        assert_eq!(fifo_watcher.poll(), None);
    }

    #[test]
    fn t055_watcher_handles_are_shared_and_can_rebase_to_save_as_path() {
        let scratch = Scratch::new("shared");
        let path = scratch.path("a.txt");
        let other = scratch.path("b.txt");
        fs::write(&path, b"a\n").unwrap();
        fs::write(&other, b"b\n").unwrap();
        let watcher = FileWatcher::new(&path);
        let split_view = watcher.clone();

        fs::write(&path, b"a changed\n").unwrap();
        let event = split_view.poll().expect("shared watcher reports");
        assert_eq!(event.kind, ChangeKind::Modified);
        // The other handle saw the same baseline advance.
        assert_eq!(watcher.poll(), None);

        watcher.set_path(&other);
        assert_eq!(split_view.path(), other);
        assert_eq!(watcher.poll(), None);
        fs::write(&other, b"b changed\n").unwrap();
        let event = watcher.poll().expect("new path reported");
        assert_eq!(event.path, other);
        assert_eq!(event.kind, ChangeKind::Modified);

        // Incomplete/undecodable self-save expectations fail without queuing.
        let bad_format = FileFormat {
            encoding: crate::Encoding::Utf8,
            line_ending: LineEnding::Lf,
        };
        assert!(watcher
            .expect_self_save_text("\u{FEFF}plain", bad_format)
            .is_err());
        fs::write(&other, b"external after bad text\n").unwrap();
        assert!(watcher.poll().is_some());
    }

    #[test]
    fn t055_poll_bounded_reports_oversized_length_and_keeps_baseline() {
        let scratch = Scratch::new("poll-bounded");
        let path = scratch.path("growth.log");
        fs::write(&path, b"base\n").unwrap();
        let watcher = FileWatcher::new(&path);
        assert_eq!(watcher.poll_bounded(16), Ok(None));

        let mut grown = b"base\n".to_vec();
        grown.extend_from_slice(&[b'x'; 20]);
        fs::write(&path, &grown).unwrap();
        let observed = grown.len() as u64;
        assert_eq!(watcher.poll_bounded(16), Err(observed));

        // The failed bounded poll did not advance the baseline.
        let event = watcher
            .poll_bounded(observed)
            .unwrap()
            .expect("growth reported once within limit");
        assert_eq!(event.kind, ChangeKind::Appended { added: 20 });
        assert_eq!(watcher.poll_bounded(observed), Ok(None));
        assert_eq!(watcher.poll(), None, "unbounded poll keeps working");
    }

    #[test]
    fn t055_poll_bounded_oversized_keeps_pending_self_save_expectations() {
        let scratch = Scratch::new("poll-bounded-save");
        let path = scratch.path("save.log");
        fs::write(&path, b"base\n").unwrap();
        let watcher = FileWatcher::new(&path);

        let saved = vec![b'e'; 32];
        watcher.expect_save_bytes(&saved);
        fs::write(&path, &saved).unwrap();
        assert_eq!(watcher.poll_bounded(16), Err(32));
        // The expectation survived the Err and still suppresses the own save.
        assert_eq!(watcher.poll_bounded(32), Ok(None));

        // A later oversized external change also leaves the baseline intact.
        fs::write(&path, b"external\n").unwrap();
        assert_eq!(watcher.poll_bounded(4), Err(9));
        let event = watcher
            .poll_bounded(100)
            .unwrap()
            .expect("external change reported");
        assert_eq!(event.kind, ChangeKind::Modified);
        assert_eq!(watcher.poll_bounded(100), Ok(None));
    }

    #[test]
    fn t055_poll_bounded_leaves_oversized_rename_to_caller() {
        let scratch = Scratch::new("poll-bounded-rename");
        let path = scratch.path("old.log");
        let moved = scratch.path("new.log");
        fs::write(&path, b"small\n").unwrap();
        let watcher = FileWatcher::new(&path);

        let mut grown = b"small\n".to_vec();
        grown.extend_from_slice(&[b'x'; 64]);
        fs::write(&path, &grown).unwrap();
        fs::rename(&path, &moved).unwrap();

        let event = watcher
            .poll_bounded(8)
            .unwrap()
            .expect("rename reported without reading destination");
        assert_eq!(event.kind, ChangeKind::Renamed { to: moved });
        assert_eq!(watcher.poll_bounded(8), Ok(None));
    }
}
