//! Crash-safe journal of unsaved buffers and bounded backup history (T053).
//!
//! # Layout
//!
//! ```text
//! <root>/                      0700, never a symlink
//!   drafts/<draft-id>/         one directory per untitled or dirty buffer
//!     <revision:016x>.draft    confirmed revisions, 0600
//!     <revision:016x>.draft.corrupt   damaged records kept for the user
//!     .tmp-<pid>-<n>           in-flight writes, removed on open
//!   backups/
//!     <stamp:016x>-<draft-id>-<revision:016x>.draft
//! ```
//!
//! The journal lives in the private profile, never next to the user's
//! files, so originals are only ever touched by an explicit save.
//!
//! # Guarantees
//!
//! * [`Journal::snapshot`] returns `Written` only after the record, its
//!   directory entry and the checksum are durable (temporary file, `fsync`,
//!   rename, directory `fsync`). If the
//!   process is killed at any point afterwards, that revision is recovered.
//! * Revision IDs are monotonic per draft, also across restarts and past
//!   quarantined records, so a newer write never replaces an older file.
//! * A torn or damaged record never hides an older valid one: recovery
//!   falls back to the newest valid revision and renames damaged records to
//!   `*.corrupt` instead of deleting them.
//! * Each draft keeps at most [`RetentionPolicy::max_revisions_per_draft`]
//!   revisions and `max_bytes_per_draft` bytes, but always its newest one.
//! * After a save, [`Journal::mark_saved`] removes revisions the save
//!   covers. The newest of them moves to the bounded `backups/` history.
//! * Recovered content stays on disk until the document is saved or the
//!   user calls [`Journal::discard`].
//! * A full disk is reported as [`JournalError::DiskFull`] and through
//!   [`Journal::status`]. Before giving up, backups and older history are
//!   released (never the newest valid revision of any draft) and the write
//!   is retried once.
//!
//! The caller must hold the profile's single-writer lease while a
//! `Journal` is open. Use [`JournalWriter`] to keep disk I/O off the GTK
//! thread.

mod format;
mod fsio;
mod writer;

#[cfg(test)]
mod tests;

pub use fsio::WriteFault;
pub use writer::{JournalWriter, PendingSnapshot, WriterEvent};

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

const DRAFTS: &str = "drafts";
const BACKUPS: &str = "backups";
const DRAFT_SUFFIX: &str = ".draft";
const CORRUPT_SUFFIX: &str = ".draft.corrupt";

// ---------------------------------------------------------------------------
// Identifiers and metadata
// ---------------------------------------------------------------------------

/// Stable identity of one buffer's journal, kept across restarts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DraftId(pub u128);

impl DraftId {
    /// A new random identity for an untitled or newly dirty buffer.
    pub fn generate() -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let mut seed = [0u8; 16];
        let _ = fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut seed));
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let count = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id() as u64;
        let high = splitmix64(nanos as u64 ^ pid.rotate_left(32));
        let low = splitmix64(count ^ (nanos >> 64) as u64 ^ pid);
        let id = u128::from_le_bytes(seed) ^ (((high as u128) << 64) | low as u128);
        Self(id.max(1))
    }
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

impl fmt::Display for DraftId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:032x}", self.0)
    }
}

/// Returned when a string is not 32 lower-case hexadecimal digits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidDraftId;

impl fmt::Display for InvalidDraftId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("draft IDs are 32 lower-case hexadecimal digits")
    }
}

impl std::error::Error for InvalidDraftId {}

impl FromStr for DraftId {
    type Err = InvalidDraftId;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.len() != 32 || !is_lower_hex(s) {
            return Err(InvalidDraftId);
        }
        u128::from_str_radix(s, 16)
            .map(DraftId)
            .map_err(|_| InvalidDraftId)
    }
}

fn is_lower_hex(s: &str) -> bool {
    s.bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn parse_hex_u64(s: &str) -> Option<u64> {
    if s.len() == 16 && is_lower_hex(s) {
        u64::from_str_radix(s, 16).ok()
    } else {
        None
    }
}

/// Monotonic per-draft journal revision. Independent of the editor's
/// revision counter, which restarts with each process.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct JournalRevision(pub u64);

impl JournalRevision {
    fn next(self) -> Self {
        Self(self.0.checked_add(1).expect("journal revisions exhausted"))
    }

    fn file_name(self) -> String {
        format!("{:016x}{DRAFT_SUFFIX}", self.0)
    }
}

/// Size and modification time of the file a dirty buffer was loaded from,
/// used to detect external changes when the draft is recovered.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BaseFingerprint {
    pub len: u64,
    pub modified_ns: u64,
}

impl BaseFingerprint {
    pub fn of(path: &Path) -> io::Result<Self> {
        let meta = fs::metadata(path)?;
        let modified_ns = meta
            .modified()?
            .duration_since(UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
            .unwrap_or(0);
        Ok(Self {
            len: meta.len(),
            modified_ns,
        })
    }
}

/// What is needed to put recovered text back into a tab.
/// Tab and view state (caret, scroll, language) belong to the session state.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct DraftMeta {
    /// The file the buffer belongs to; `None` for untitled buffers.
    pub origin: Option<PathBuf>,
    pub title: String,
    /// Encoding label the buffer will be saved with, when known.
    pub encoding: Option<String>,
    /// The original file as it was when last loaded or saved.
    pub base: Option<BaseFingerprint>,
    /// Encoding label the origin file's bytes were decoded with. It differs
    /// from `encoding` while an unsaved "Save with Encoding" conversion is
    /// pending; the disk copy must keep being read with this codec. `None`
    /// for records written before v0.4 recorded it.
    pub disk_encoding: Option<String>,
}

impl DraftMeta {
    pub fn untitled(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            ..Self::default()
        }
    }

    pub fn for_file(path: impl Into<PathBuf>, title: impl Into<String>) -> Self {
        let path = path.into();
        Self {
            base: BaseFingerprint::of(&path).ok(),
            origin: Some(path),
            title: title.into(),
            encoding: None,
            disk_encoding: None,
        }
    }
}

/// One snapshot request, typically issued from [`JournalWriter`].
#[derive(Clone, Copy, Debug)]
pub struct SnapshotRequest<'a> {
    pub id: DraftId,
    /// Editor revision the text was taken from. Must increase per draft
    /// within one process; older requests are skipped as stale.
    pub source_revision: u64,
    pub meta: &'a DraftMeta,
    pub text: &'a str,
}

/// A decoded, checksum-verified revision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DraftSnapshot {
    pub id: DraftId,
    pub revision: JournalRevision,
    pub source_revision: u64,
    pub created_ms: u64,
    pub meta: DraftMeta,
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotReceipt {
    pub revision: JournalRevision,
    pub bytes: u64,
    /// Bytes released from backups and older history to get past a full disk.
    pub reclaimed_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkipReason {
    /// A newer editor revision was already journaled.
    Stale,
    /// The document was saved at or after this revision.
    AlreadySaved,
    /// The user discarded this draft.
    Discarded,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotOutcome {
    /// A new revision is durable.
    Written(SnapshotReceipt),
    /// Text and metadata equal the newest durable revision.
    Unchanged(JournalRevision),
    /// Nothing was written.
    Skipped(SkipReason),
}

impl SnapshotOutcome {
    /// The durable revision that now holds the requested text.
    pub fn confirmed_revision(&self) -> Option<JournalRevision> {
        match self {
            Self::Written(receipt) => Some(receipt.revision),
            Self::Unchanged(revision) => Some(*revision),
            Self::Skipped(_) => None,
        }
    }
}

/// Limits for the automatic history. Every draft always keeps its newest
/// revision, whatever the limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetentionPolicy {
    pub max_revisions_per_draft: usize,
    pub max_bytes_per_draft: u64,
    /// Saved revisions kept in `backups/`. Zero disables backups.
    pub max_backups: usize,
    pub max_backup_bytes: u64,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            max_revisions_per_draft: 10,
            max_bytes_per_draft: 64 << 20,
            max_backups: 50,
            max_backup_bytes: 256 << 20,
        }
    }
}

impl RetentionPolicy {
    fn validate(&self) -> Result<(), JournalError> {
        if self.max_revisions_per_draft == 0 {
            return Err(JournalError::InvalidPolicy(
                "each draft must keep at least one revision",
            ));
        }
        Ok(())
    }
}

/// Health of the journal, for a visible warning in the window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum JournalStatus {
    #[default]
    Healthy,
    DiskFull {
        message: String,
    },
    Failed {
        message: String,
    },
}

impl JournalStatus {
    fn from_error(error: &JournalError) -> Self {
        if error.is_disk_full() {
            Self::DiskFull {
                message: format!(
                    "The disk is full, so unsaved changes cannot be protected \
                     ({error}). They are only kept in memory until space is \
                     freed or the document is saved elsewhere."
                ),
            }
        } else {
            Self::Failed {
                message: format!(
                    "Unsaved changes could not be protected ({error}). They are \
                     only kept in memory."
                ),
            }
        }
    }

    /// Text for an info bar, or `None` when everything is fine.
    pub fn user_message(&self) -> Option<&str> {
        match self {
            Self::Healthy => None,
            Self::DiskFull { message } | Self::Failed { message } => Some(message),
        }
    }
}

#[derive(Debug)]
pub enum JournalError {
    DiskFull { path: PathBuf, source: io::Error },
    Io { path: PathBuf, source: io::Error },
    Corrupt { path: PathBuf, reason: String },
    InvalidPolicy(&'static str),
}

impl JournalError {
    fn from_io(path: &Path, source: io::Error) -> Self {
        let path = path.to_path_buf();
        if fsio::is_disk_full(&source) {
            Self::DiskFull { path, source }
        } else {
            Self::Io { path, source }
        }
    }

    pub fn is_disk_full(&self) -> bool {
        matches!(self, Self::DiskFull { .. })
    }
}

impl fmt::Display for JournalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DiskFull { path, .. } => {
                write!(
                    f,
                    "no space left on device while writing {}",
                    path.display()
                )
            }
            Self::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Self::Corrupt { path, reason } => {
                write!(f, "damaged journal record {}: {reason}", path.display())
            }
            Self::InvalidPolicy(reason) => write!(f, "invalid retention policy: {reason}"),
        }
    }
}

impl std::error::Error for JournalError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::DiskFull { source, .. } | Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

trait AtPath<T> {
    fn at(self, path: &Path) -> Result<T, JournalError>;
}

impl<T> AtPath<T> for io::Result<T> {
    fn at(self, path: &Path) -> Result<T, JournalError> {
        self.map_err(|source| JournalError::from_io(path, source))
    }
}

// ---------------------------------------------------------------------------
// Recovery and history results
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveredDraft {
    /// Newest valid revision.
    pub snapshot: DraftSnapshot,
    /// Older revisions still on disk, oldest first.
    pub history: Vec<JournalRevision>,
    /// Damaged records preserved as `*.corrupt`.
    pub quarantined: Vec<PathBuf>,
}

/// A draft whose records are all damaged. The files are kept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnrecoverableDraft {
    pub id: DraftId,
    pub files: Vec<PathBuf>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Recovery {
    /// Oldest first.
    pub drafts: Vec<RecoveredDraft>,
    pub unrecoverable: Vec<UnrecoverableDraft>,
}

impl Recovery {
    pub fn draft(&self, id: DraftId) -> Option<&RecoveredDraft> {
        self.drafts.iter().find(|d| d.snapshot.id == id)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackupEntry {
    pub id: DraftId,
    pub revision: JournalRevision,
    pub stamp_ms: u64,
    pub path: PathBuf,
    pub bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SaveCleanup {
    /// Revisions deleted because the save covers them.
    pub removed: usize,
    /// The covered revision moved into the backup history.
    pub backup: Option<BackupEntry>,
    /// Revisions newer than the save that remain as recovery content.
    pub remaining: usize,
}

// ---------------------------------------------------------------------------
// Journal
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
struct Digest {
    crc: u32,
    fnv: u64,
    len: usize,
    meta: DraftMeta,
}

impl Digest {
    fn of(meta: &DraftMeta, text: &str) -> Self {
        Self {
            crc: format::crc32(text.as_bytes()),
            fnv: format::fnv1a64(text.as_bytes()),
            len: text.len(),
            meta: meta.clone(),
        }
    }

    fn same_text(&self, other: &Digest) -> bool {
        self.crc == other.crc && self.fnv == other.fnv && self.len == other.len
    }
}

#[derive(Default)]
struct DraftIndex {
    /// Highest revision ever seen on disk, including quarantined ones.
    last_revision: JournalRevision,
    last_source: Option<u64>,
    last_digest: Option<Digest>,
    /// Digest of the newest revision covered by a save, kept after the
    /// covered records are removed. It lets a metadata-only update at the
    /// saved editor revision (encoding, BOM, base fingerprint, rename) be
    /// distinguished from an unchanged resubmission of the saved text.
    saved_digest: Option<Digest>,
    /// `(journal revision, editor revision)` written by this process.
    session: Vec<(JournalRevision, u64)>,
    saved_through: Option<u64>,
    /// Editor revisions at or below this value were deliberately discarded;
    /// late writes for them are ignored. Newer editor revisions (edits made
    /// after the discard) are journaled again.
    discarded_through: Option<u64>,
}

#[derive(Default)]
struct Inner {
    drafts: HashMap<DraftId, DraftIndex>,
    status: JournalStatus,
    fault: Option<WriteFault>,
    last_backup_stamp: Option<u64>,
}

struct RevisionFile {
    revision: JournalRevision,
    path: PathBuf,
    bytes: u64,
}

#[derive(Default)]
struct DraftListing {
    /// Oldest first.
    revisions: Vec<RevisionFile>,
    corrupt: Vec<PathBuf>,
    highest: JournalRevision,
}

pub struct Journal {
    root: PathBuf,
    policy: RetentionPolicy,
    inner: Mutex<Inner>,
}

impl fmt::Debug for Journal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Journal")
            .field("root", &self.root)
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

impl Journal {
    /// Open or create the journal under `root` (inside the private profile).
    /// Leftover temporary files from an interrupted writer are removed.
    pub fn open(root: impl AsRef<Path>, policy: RetentionPolicy) -> Result<Self, JournalError> {
        policy.validate()?;
        let root = root.as_ref().to_path_buf();
        for dir in [root.clone(), root.join(DRAFTS), root.join(BACKUPS)] {
            fsio::ensure_private_dir(&dir).at(&dir)?;
        }
        let journal = Self {
            root,
            policy,
            inner: Mutex::new(Inner::default()),
        };
        journal.sweep_temporaries()?;
        Ok(journal)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn policy(&self) -> RetentionPolicy {
        self.policy
    }

    /// Current health; show [`JournalStatus::user_message`] when present.
    pub fn status(&self) -> JournalStatus {
        self.lock().status.clone()
    }

    /// Make the next record writes fail (tests and fault drills only).
    #[doc(hidden)]
    pub fn set_write_fault(&self, fault: Option<WriteFault>) {
        self.lock().fault = fault;
    }

    /// Durably record the buffer text. See [`SnapshotOutcome`].
    pub fn snapshot(&self, request: SnapshotRequest<'_>) -> Result<SnapshotOutcome, JournalError> {
        let SnapshotRequest {
            id,
            source_revision,
            meta,
            text,
        } = request;
        let mut guard = self.lock();
        let inner = &mut *guard;
        let index = self.index(inner, id)?;
        if index
            .discarded_through
            .is_some_and(|discarded| source_revision <= discarded)
        {
            return Ok(SnapshotOutcome::Skipped(SkipReason::Discarded));
        }
        let digest = Digest::of(meta, text);
        let not_older = index.last_source.is_none_or(|last| source_revision >= last);
        // Encoding/BOM conversions, conflict base updates and rename rebinds
        // change only the draft metadata; the editor revision stays the same.
        // Such a metadata-only update must still be journaled even when the
        // edit revision was just saved or already recorded. A text change at
        // the same revision remains stale.
        let metadata_only = not_older
            && (index
                .last_digest
                .as_ref()
                .is_some_and(|last| last.same_text(&digest) && &last.meta != meta)
                || index
                    .saved_digest
                    .as_ref()
                    .is_some_and(|saved| saved.same_text(&digest) && &saved.meta != meta));
        // A save that had no journal record at all (for example a clean file
        // saved unchanged, then converted for save) has no previous digest to
        // compare with. The revision can still need protection.
        let fresh_saved_revision = index.last_digest.is_none()
            && index.saved_digest.is_none()
            && index.saved_through == Some(source_revision)
            && not_older;
        let allow_update = metadata_only || fresh_saved_revision;
        if !allow_update {
            if index
                .saved_through
                .is_some_and(|saved| source_revision <= saved)
            {
                return Ok(SnapshotOutcome::Skipped(SkipReason::AlreadySaved));
            }
            if index
                .last_source
                .is_some_and(|last| source_revision <= last)
            {
                return Ok(SnapshotOutcome::Skipped(SkipReason::Stale));
            }
        }
        if !allow_update && index.last_digest.as_ref() == Some(&digest) {
            index.last_source = Some(source_revision);
            if let Some(entry) = index.session.last_mut() {
                entry.1 = source_revision;
            }
            return Ok(SnapshotOutcome::Unchanged(index.last_revision));
        }
        let revision = index.last_revision.next();
        let bytes = format::encode(&format::RecordRef {
            id,
            revision,
            source_revision,
            created_ms: now_ms(),
            meta,
            text,
        });
        let dir = self.draft_dir(id);
        let target = dir.join(revision.file_name());
        let mut reclaimed_bytes = 0;
        let mut result = write_draft(&dir, &target, &bytes, &mut inner.fault);
        if matches!(&result, Err(error) if fsio::is_disk_full(error)) {
            reclaimed_bytes = self.reclaim_space();
            if reclaimed_bytes > 0 {
                result = write_draft(&dir, &target, &bytes, &mut inner.fault);
            }
        }
        match result {
            Ok(()) => {
                inner.status = JournalStatus::Healthy;
                let index = inner.drafts.get_mut(&id).expect("index loaded");
                index.last_revision = revision;
                index.last_source = Some(source_revision);
                index.last_digest = Some(digest);
                index.session.push((revision, source_revision));
                // Retention is best effort; the new revision is already durable.
                let _ = self.prune_draft(&dir, index);
                Ok(SnapshotOutcome::Written(SnapshotReceipt {
                    revision,
                    bytes: bytes.len() as u64,
                    reclaimed_bytes,
                }))
            }
            Err(source) => {
                let error = JournalError::from_io(&target, source);
                inner.status = JournalStatus::from_error(&error);
                Err(error)
            }
        }
    }

    /// Find the newest valid revision of every draft. Damaged records are
    /// renamed to `*.corrupt`; nothing is deleted.
    pub fn recover(&self) -> Result<Recovery, JournalError> {
        let mut guard = self.lock();
        let inner = &mut *guard;
        let drafts_root = self.root.join(DRAFTS);
        let mut recovery = Recovery::default();
        for entry in fs::read_dir(&drafts_root).at(&drafts_root)? {
            let entry = entry.at(&drafts_root)?;
            let Some(id) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<DraftId>().ok())
            else {
                continue;
            };
            let dir = entry.path();
            if !entry.file_type().at(&dir)?.is_dir() {
                continue;
            }
            let listing = scan_draft_dir(&dir).at(&dir)?;
            let mut quarantined = listing.corrupt.clone();
            let mut chosen = None;
            let mut renamed = false;
            for file in listing.revisions.iter().rev() {
                match read_snapshot(id, file.revision, &file.path) {
                    Ok(snapshot) => {
                        chosen = Some(snapshot);
                        break;
                    }
                    Err(_) => {
                        let target = dir.join(format!("{:016x}{CORRUPT_SUFFIX}", file.revision.0));
                        if fs::rename(&file.path, &target).is_ok() {
                            renamed = true;
                            quarantined.push(target);
                        } else {
                            quarantined.push(file.path.clone());
                        }
                    }
                }
            }
            if renamed {
                let _ = fsio::sync_dir(&dir);
            }
            quarantined.sort();
            let index = self.index(inner, id)?;
            index.last_revision = index.last_revision.max(listing.highest);
            match chosen {
                Some(snapshot) => {
                    let history = listing
                        .revisions
                        .iter()
                        .map(|f| f.revision)
                        .filter(|r| *r < snapshot.revision)
                        .collect();
                    recovery.drafts.push(RecoveredDraft {
                        snapshot,
                        history,
                        quarantined,
                    });
                }
                None if !quarantined.is_empty() => {
                    recovery.unrecoverable.push(UnrecoverableDraft {
                        id,
                        files: quarantined,
                    });
                }
                None => {}
            }
        }
        recovery
            .drafts
            .sort_by_key(|d| (d.snapshot.created_ms, d.snapshot.id));
        recovery.unrecoverable.sort_by_key(|d| d.id);
        Ok(recovery)
    }

    /// Revisions of one draft on disk, oldest first.
    pub fn history(&self, id: DraftId) -> Result<Vec<JournalRevision>, JournalError> {
        let _guard = self.lock();
        let dir = self.draft_dir(id);
        let listing = scan_draft_dir(&dir).at(&dir)?;
        Ok(listing.revisions.iter().map(|f| f.revision).collect())
    }

    pub fn load_revision(
        &self,
        id: DraftId,
        revision: JournalRevision,
    ) -> Result<DraftSnapshot, JournalError> {
        let _guard = self.lock();
        let path = self.draft_dir(id).join(revision.file_name());
        let data = fs::read(&path).at(&path)?;
        decode_checked(id, revision, &data).map_err(|reason| JournalError::Corrupt { path, reason })
    }

    /// The document was saved with the text of editor revision
    /// `saved_source_revision`. Revisions that save covers are removed; the
    /// newest of them becomes a backup. Revisions from an earlier process
    /// are always covered, because their text was restored before saving.
    pub fn mark_saved(
        &self,
        id: DraftId,
        saved_source_revision: u64,
    ) -> Result<SaveCleanup, JournalError> {
        self.mark_saved_impl(id, saved_source_revision, None)
    }

    /// Like [`Journal::mark_saved`], also recording the metadata and text
    /// that was actually written to disk. This lets a later metadata-only
    /// update at the same editor revision (for example Save with Encoding
    /// right after a save) be journaled without re-journaling unchanged text.
    pub fn mark_saved_snapshot(
        &self,
        id: DraftId,
        saved_source_revision: u64,
        meta: &DraftMeta,
        text: &str,
    ) -> Result<SaveCleanup, JournalError> {
        self.mark_saved_impl(id, saved_source_revision, Some(Digest::of(meta, text)))
    }

    fn mark_saved_impl(
        &self,
        id: DraftId,
        saved_source_revision: u64,
        saved_digest: Option<Digest>,
    ) -> Result<SaveCleanup, JournalError> {
        let mut guard = self.lock();
        let inner = &mut *guard;
        let (saved, session) = {
            let index = self.index(inner, id)?;
            let saved = index
                .saved_through
                .map_or(saved_source_revision, |s| s.max(saved_source_revision));
            index.saved_through = Some(saved);
            let session: HashMap<JournalRevision, u64> = index.session.iter().copied().collect();
            (saved, session)
        };
        let dir = self.draft_dir(id);
        let listing = scan_draft_dir(&dir).at(&dir)?;
        let (obsolete, live): (Vec<RevisionFile>, Vec<RevisionFile>) =
            listing.revisions.into_iter().partition(|f| {
                session
                    .get(&f.revision)
                    .is_none_or(|source| *source <= saved)
            });
        let saved_digest = saved_digest.or_else(|| {
            obsolete.iter().rev().find_map(|file| {
                read_snapshot(id, file.revision, &file.path)
                    .ok()
                    .map(|snapshot| Digest::of(&snapshot.meta, &snapshot.text))
            })
        });
        let mut cleanup = SaveCleanup {
            remaining: live.len(),
            ..SaveCleanup::default()
        };
        let backups_dir = self.root.join(BACKUPS);
        for file in obsolete.iter().rev() {
            if cleanup.backup.is_none()
                && self.policy.max_backups > 0
                && read_snapshot(id, file.revision, &file.path).is_ok()
            {
                let stamp_ms = self.next_backup_stamp(inner)?;
                fsio::ensure_private_dir(&backups_dir).at(&backups_dir)?;
                let target = backups_dir.join(backup_file_name(stamp_ms, id, file.revision));
                fs::rename(&file.path, &target).at(&file.path)?;
                cleanup.backup = Some(BackupEntry {
                    id,
                    revision: file.revision,
                    stamp_ms,
                    path: target,
                    bytes: file.bytes,
                });
                continue;
            }
            if fsio::remove_if_exists(&file.path).at(&file.path)? {
                cleanup.removed += 1;
            }
        }
        let live_revisions: Vec<JournalRevision> = live.iter().map(|f| f.revision).collect();
        if let Some(index) = inner.drafts.get_mut(&id) {
            index.session.retain(|(r, _)| live_revisions.contains(r));
            if !live_revisions.contains(&index.last_revision) {
                index.last_digest = None;
            }
            if let Some(digest) = saved_digest {
                index.saved_digest = Some(digest);
            }
        }
        if live.is_empty() {
            // The saved file supersedes damaged leftovers as well.
            match fs::remove_dir_all(&dir) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(JournalError::from_io(&dir, error)),
            }
            let drafts_root = self.root.join(DRAFTS);
            fsio::sync_dir(&drafts_root).at(&drafts_root)?;
        } else if !obsolete.is_empty() {
            fsio::sync_dir(&dir).at(&dir)?;
        }
        if cleanup.backup.is_some() {
            fsio::sync_dir(&backups_dir).at(&backups_dir)?;
            self.prune_backups().at(&backups_dir)?;
            if cleanup.backup.as_ref().is_some_and(|b| !b.path.exists()) {
                cleanup.backup = None;
            }
        }
        Ok(cleanup)
    }

    /// The user deliberately threw away this draft. All its revisions,
    /// including quarantined ones, are deleted and late writes are ignored.
    pub fn discard(&self, id: DraftId) -> Result<(), JournalError> {
        self.discard_through(id, u64::MAX)
    }

    /// The user deliberately threw away this draft as of editor revision
    /// `source_revision`. All its revisions on disk are deleted and late
    /// writes for that revision or older are ignored, but edits made after
    /// the discard (a higher editor revision) are protected again.
    pub fn discard_through(&self, id: DraftId, source_revision: u64) -> Result<(), JournalError> {
        let mut guard = self.lock();
        let inner = &mut *guard;
        let index = self.index(inner, id)?;
        index.discarded_through = Some(
            index
                .discarded_through
                .map_or(source_revision, |d| d.max(source_revision)),
        );
        index.last_digest = None;
        index.saved_digest = None;
        index.last_source = None;
        index.session.clear();
        let dir = self.draft_dir(id);
        match fs::remove_dir_all(&dir) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(JournalError::from_io(&dir, error)),
        }
        let drafts_root = self.root.join(DRAFTS);
        fsio::sync_dir(&drafts_root).at(&drafts_root)
    }

    /// Backup history, newest first.
    pub fn backups(&self) -> Result<Vec<BackupEntry>, JournalError> {
        let _guard = self.lock();
        let dir = self.root.join(BACKUPS);
        let mut entries = self.list_backups().at(&dir)?;
        entries.reverse();
        Ok(entries)
    }

    pub fn load_backup(&self, entry: &BackupEntry) -> Result<DraftSnapshot, JournalError> {
        let _guard = self.lock();
        let path = self.root.join(BACKUPS).join(backup_file_name(
            entry.stamp_ms,
            entry.id,
            entry.revision,
        ));
        let data = fs::read(&path).at(&path)?;
        decode_checked(entry.id, entry.revision, &data)
            .map_err(|reason| JournalError::Corrupt { path, reason })
    }

    // -- internals ----------------------------------------------------------

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn draft_dir(&self, id: DraftId) -> PathBuf {
        self.root.join(DRAFTS).join(id.to_string())
    }

    fn index<'a>(
        &self,
        inner: &'a mut Inner,
        id: DraftId,
    ) -> Result<&'a mut DraftIndex, JournalError> {
        if let std::collections::hash_map::Entry::Vacant(entry) = inner.drafts.entry(id) {
            let dir = self.draft_dir(id);
            let listing = scan_draft_dir(&dir).at(&dir)?;
            entry.insert(DraftIndex {
                last_revision: listing.highest,
                ..DraftIndex::default()
            });
        }
        Ok(inner.drafts.get_mut(&id).expect("index was just loaded"))
    }

    fn sweep_temporaries(&self) -> Result<usize, JournalError> {
        let drafts_root = self.root.join(DRAFTS);
        let mut dirs = vec![self.root.join(BACKUPS)];
        for entry in fs::read_dir(&drafts_root).at(&drafts_root)? {
            let entry = entry.at(&drafts_root)?;
            if entry.file_type().at(&drafts_root)?.is_dir() {
                dirs.push(entry.path());
            }
        }
        let mut removed = 0;
        for dir in dirs {
            removed += fsio::remove_temporaries(&dir).at(&dir)?;
        }
        Ok(removed)
    }

    fn prune_draft(&self, dir: &Path, index: &mut DraftIndex) -> io::Result<()> {
        let mut files = scan_draft_dir(dir)?.revisions;
        let mut total: u64 = files.iter().map(|f| f.bytes).sum();
        let mut removed = Vec::new();
        while files.len() > 1
            && (files.len() > self.policy.max_revisions_per_draft
                || total > self.policy.max_bytes_per_draft)
        {
            let oldest = files.remove(0);
            fsio::remove_if_exists(&oldest.path)?;
            total -= oldest.bytes;
            removed.push(oldest.revision);
        }
        if !removed.is_empty() {
            index.session.retain(|(r, _)| !removed.contains(r));
            fsio::sync_dir(dir)?;
        }
        Ok(())
    }

    /// Free space after `ENOSPC`: drop every backup and every revision older
    /// than the newest valid one of each draft. Returns the bytes released.
    fn reclaim_space(&self) -> u64 {
        let mut freed = 0;
        if let Ok(backups) = self.list_backups() {
            for backup in backups {
                if fs::remove_file(&backup.path).is_ok() {
                    freed += backup.bytes;
                }
            }
        }
        let drafts_root = self.root.join(DRAFTS);
        if let Ok(entries) = fs::read_dir(&drafts_root) {
            for entry in entries.flatten() {
                let Some(id) = entry
                    .file_name()
                    .to_str()
                    .and_then(|n| n.parse::<DraftId>().ok())
                else {
                    continue;
                };
                let dir = entry.path();
                let Ok(listing) = scan_draft_dir(&dir) else {
                    continue;
                };
                let Some(keep) = listing
                    .revisions
                    .iter()
                    .rev()
                    .find(|f| read_snapshot(id, f.revision, &f.path).is_ok())
                    .map(|f| f.revision)
                else {
                    continue;
                };
                for file in listing.revisions.iter().filter(|f| f.revision < keep) {
                    if fs::remove_file(&file.path).is_ok() {
                        freed += file.bytes;
                    }
                }
            }
        }
        freed
    }

    fn next_backup_stamp(&self, inner: &mut Inner) -> Result<u64, JournalError> {
        let last = match inner.last_backup_stamp {
            Some(stamp) => stamp,
            None => {
                let dir = self.root.join(BACKUPS);
                self.list_backups()
                    .at(&dir)?
                    .last()
                    .map_or(0, |b| b.stamp_ms)
            }
        };
        let stamp = now_ms().max(last.saturating_add(1));
        inner.last_backup_stamp = Some(stamp);
        Ok(stamp)
    }

    /// Oldest first.
    fn list_backups(&self) -> io::Result<Vec<BackupEntry>> {
        let dir = self.root.join(BACKUPS);
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut backups = Vec::new();
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let name = entry.file_name();
            let Some((stamp_ms, id, revision)) = name.to_str().and_then(parse_backup_name) else {
                continue;
            };
            backups.push(BackupEntry {
                id,
                revision,
                stamp_ms,
                path: entry.path(),
                bytes: entry.metadata()?.len(),
            });
        }
        backups.sort_by(|a, b| (a.stamp_ms, &a.path).cmp(&(b.stamp_ms, &b.path)));
        Ok(backups)
    }

    fn prune_backups(&self) -> io::Result<()> {
        let mut entries = self.list_backups()?;
        let mut total: u64 = entries.iter().map(|b| b.bytes).sum();
        let mut removed = false;
        while !entries.is_empty()
            && (entries.len() > self.policy.max_backups || total > self.policy.max_backup_bytes)
        {
            let oldest = entries.remove(0);
            fsio::remove_if_exists(&oldest.path)?;
            total -= oldest.bytes;
            removed = true;
        }
        if removed {
            fsio::sync_dir(&self.root.join(BACKUPS))?;
        }
        Ok(())
    }
}

fn write_draft(
    dir: &Path,
    target: &Path,
    bytes: &[u8],
    fault: &mut Option<WriteFault>,
) -> io::Result<()> {
    fsio::ensure_private_dir(dir)?;
    fsio::write_atomic(target, bytes, fault)
}

fn scan_draft_dir(dir: &Path) -> io::Result<DraftListing> {
    let mut listing = DraftListing::default();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(listing),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if let Some(revision) = name.strip_suffix(CORRUPT_SUFFIX).and_then(parse_hex_u64) {
            listing.highest = listing.highest.max(JournalRevision(revision));
            listing.corrupt.push(entry.path());
        } else if let Some(revision) = name.strip_suffix(DRAFT_SUFFIX).and_then(parse_hex_u64) {
            let revision = JournalRevision(revision);
            listing.highest = listing.highest.max(revision);
            listing.revisions.push(RevisionFile {
                revision,
                path: entry.path(),
                bytes: entry.metadata()?.len(),
            });
        }
    }
    listing.revisions.sort_by_key(|f| f.revision);
    listing.corrupt.sort();
    Ok(listing)
}

fn decode_checked(
    id: DraftId,
    revision: JournalRevision,
    data: &[u8],
) -> Result<DraftSnapshot, String> {
    let snapshot = format::decode(data)?;
    if snapshot.id != id || snapshot.revision != revision {
        return Err("record belongs to another draft or revision".into());
    }
    Ok(snapshot)
}

fn read_snapshot(
    id: DraftId,
    revision: JournalRevision,
    path: &Path,
) -> Result<DraftSnapshot, String> {
    let data = fs::read(path).map_err(|e| e.to_string())?;
    decode_checked(id, revision, &data)
}

fn backup_file_name(stamp_ms: u64, id: DraftId, revision: JournalRevision) -> String {
    format!("{stamp_ms:016x}-{id}-{:016x}{DRAFT_SUFFIX}", revision.0)
}

fn parse_backup_name(name: &str) -> Option<(u64, DraftId, JournalRevision)> {
    let mut parts = name.strip_suffix(DRAFT_SUFFIX)?.split('-');
    let stamp = parse_hex_u64(parts.next()?)?;
    let id = parts.next()?.parse().ok()?;
    let revision = JournalRevision(parse_hex_u64(parts.next()?)?);
    if parts.next().is_some() {
        return None;
    }
    Some((stamp, id, revision))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}
