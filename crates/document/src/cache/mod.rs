//! Bounded memory caches and resource lifecycle accounting for documents (T086).
//!
//! The editor buffer owns the document text and its native undo history. This
//! module manages *derived* resources around that buffer so idle and peak
//! memory stay bounded without changing the promised undo, save or recovery
//! behaviour:
//!
//! * [`SharedText`] and [`SharedBytes`] wrap an owned allocation in an `Arc`
//!   without copying its payload. Callers that need several references to the
//!   same loaded text or raw baseline share one allocation instead of cloning
//!   a multi-megabyte `String` or `Vec<u8>` for each consumer.
//! * [`SnapshotCache`] / [`DocumentCache`] keep at most one current text
//!   snapshot per open document, keyed by the document revision. Repeated
//!   reads at the same revision clone the shared allocation; a new revision
//!   replaces and releases the old cached snapshot (so undo/redo depth never
//!   multiplies cached snapshot bytes). Snapshots are byte-bounded globally and
//!   per entry, and an oversized snapshot is returned without being retained.
//! * [`ClosedTabStack`] retains only bounded, text-free metadata for
//!   Reopen Closed File. Closing a document drops its buffered snapshot and
//!   marks the id closed so stale work is rejected. Recovery drafts live in the
//!   on-disk journal, not in this cache; trimming this cache never touches
//!   them and never alters a native undo history.
//! * [`DocumentCache::trim_idle`] releases all derived snapshot allocations
//!   while keeping open-document identity and closed-tab metadata. The default
//!   idle RSS target is [`DEFAULT_IDLE_RSS_TARGET_BYTES`] (80 MiB), and
//!   [`MemoryStats::compare_idle_rss`] reports pass/miss and headroom.
//!
//! The module is pure standard-library Rust and never touches GTK objects, so
//! it can be driven from the UI thread or from headless tests.

use std::collections::{hash_map::Entry, HashMap, VecDeque};
use std::fmt;
use std::fs;
use std::hash::Hash;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::{DocumentId, Revision};

/// Idle RSS acceptance target (80 MiB).
pub const DEFAULT_IDLE_RSS_TARGET_BYTES: u64 = 80 * 1024 * 1024;
/// Default total byte budget for cached derived text snapshots (24 MiB).
pub const DEFAULT_CACHE_BYTES: usize = 24 * 1024 * 1024;
/// Default largest single derived snapshot retained in the cache (8 MiB).
pub const DEFAULT_MAX_SNAPSHOT_BYTES: usize = 8 * 1024 * 1024;
/// Default number of closed-tab metadata records kept for Reopen Closed File.
pub const DEFAULT_CLOSED_TAB_CAPACITY: usize = 32;
/// Default byte budget for closed-tab metadata (64 KiB).
pub const DEFAULT_CLOSED_TAB_BYTES: usize = 64 * 1024;

// ---------------------------------------------------------------------------
// Shared allocations
// ---------------------------------------------------------------------------

/// An immutable UTF-8 string shared by reference-counted handles.
///
/// Constructing from an owned `String` moves the allocation into the `Arc`
/// wrapper without copying the string bytes. Cloning a `SharedText` is a
/// pointer clone, so baseline comparisons and snapshots can share one copy of
/// a large document instead of keeping duplicate `String`s.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SharedText(Arc<String>);

impl SharedText {
    pub fn new(text: String) -> Self {
        Self(Arc::new(text))
    }

    pub fn from_arc(text: Arc<String>) -> Self {
        Self(text)
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// True when both handles point at the exact same allocation.
    pub fn shares_allocation(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// Number of live strong handles to the shared allocation.
    pub fn strong_count(&self) -> usize {
        Arc::strong_count(&self.0)
    }

    /// Return the owned string when this is the only handle, otherwise copy.
    pub fn into_string(self) -> String {
        match Arc::try_unwrap(self.0) {
            Ok(text) => text,
            Err(shared) => (*shared).clone(),
        }
    }
}

impl AsRef<str> for SharedText {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl Deref for SharedText {
    type Target = str;

    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl From<String> for SharedText {
    fn from(text: String) -> Self {
        Self::new(text)
    }
}

impl PartialEq<str> for SharedText {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for SharedText {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<String> for SharedText {
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other.as_str()
    }
}

impl PartialEq<SharedText> for str {
    fn eq(&self, other: &SharedText) -> bool {
        self == other.as_str()
    }
}

impl PartialEq<SharedText> for &str {
    fn eq(&self, other: &SharedText) -> bool {
        *self == other.as_str()
    }
}

impl PartialEq<SharedText> for String {
    fn eq(&self, other: &SharedText) -> bool {
        self.as_str() == other.as_str()
    }
}

impl fmt::Display for SharedText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// An immutable byte buffer shared by reference-counted handles.
///
/// Moves an owned `Vec<u8>` into the `Arc` without copying its payload.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SharedBytes(Arc<Vec<u8>>);

impl SharedBytes {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(Arc::new(bytes))
    }

    pub fn from_arc(bytes: Arc<Vec<u8>>) -> Self {
        Self(bytes)
    }

    pub fn as_slice(&self) -> &[u8] {
        self.0.as_slice()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn shares_allocation(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub fn strong_count(&self) -> usize {
        Arc::strong_count(&self.0)
    }

    pub fn into_bytes(self) -> Vec<u8> {
        match Arc::try_unwrap(self.0) {
            Ok(bytes) => bytes,
            Err(shared) => (*shared).clone(),
        }
    }
}

impl AsRef<[u8]> for SharedBytes {
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl Deref for SharedBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl From<Vec<u8>> for SharedBytes {
    fn from(bytes: Vec<u8>) -> Self {
        Self::new(bytes)
    }
}

impl PartialEq<[u8]> for SharedBytes {
    fn eq(&self, other: &[u8]) -> bool {
        self.as_slice() == other
    }
}

impl PartialEq<&[u8]> for SharedBytes {
    fn eq(&self, other: &&[u8]) -> bool {
        self.as_slice() == *other
    }
}

impl PartialEq<Vec<u8>> for SharedBytes {
    fn eq(&self, other: &Vec<u8>) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl PartialEq<SharedBytes> for [u8] {
    fn eq(&self, other: &SharedBytes) -> bool {
        self == other.as_slice()
    }
}

impl PartialEq<SharedBytes> for &[u8] {
    fn eq(&self, other: &SharedBytes) -> bool {
        *self == other.as_slice()
    }
}

impl PartialEq<SharedBytes> for Vec<u8> {
    fn eq(&self, other: &SharedBytes) -> bool {
        self.as_slice() == other.as_slice()
    }
}

/// The text of one document at one revision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextSnapshot {
    document: DocumentId,
    revision: Revision,
    text: SharedText,
}

impl TextSnapshot {
    pub fn new(document: DocumentId, revision: Revision, text: String) -> Self {
        Self {
            document,
            revision,
            text: SharedText::new(text),
        }
    }

    pub fn from_shared(document: DocumentId, revision: Revision, text: SharedText) -> Self {
        Self {
            document,
            revision,
            text,
        }
    }

    pub fn document(&self) -> DocumentId {
        self.document
    }

    pub fn revision(&self) -> Revision {
        self.revision
    }

    pub fn as_str(&self) -> &str {
        self.text.as_str()
    }

    pub fn len(&self) -> usize {
        self.text.len()
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Byte weight used by the cache budget.
    pub fn weight(&self) -> usize {
        self.text.len()
    }

    pub fn shared(&self) -> SharedText {
        self.text.clone()
    }

    /// Number of live handles to the snapshot's shared text allocation.
    pub fn shared_strong_count(&self) -> usize {
        self.text.strong_count()
    }

    pub fn shares_text_with(&self, other: &Self) -> bool {
        self.text.shares_allocation(&other.text)
    }
}

// ---------------------------------------------------------------------------
// Budgets and limits
// ---------------------------------------------------------------------------

/// Resource budgets shared by the document memory cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryBudgets {
    /// Idle RSS acceptance target in bytes (default 80 MiB).
    pub idle_rss_target_bytes: u64,
    /// Maximum bytes of cached derived text snapshots across all documents.
    pub cache_bytes: usize,
    /// Largest single snapshot retained in the cache.
    pub max_snapshot_bytes: usize,
    /// Maximum number of closed-tab metadata records retained.
    pub closed_tab_capacity: usize,
    /// Maximum bytes of closed-tab metadata retained.
    pub closed_tab_bytes: usize,
}

impl Default for MemoryBudgets {
    fn default() -> Self {
        Self {
            idle_rss_target_bytes: DEFAULT_IDLE_RSS_TARGET_BYTES,
            cache_bytes: DEFAULT_CACHE_BYTES,
            max_snapshot_bytes: DEFAULT_MAX_SNAPSHOT_BYTES,
            closed_tab_capacity: DEFAULT_CLOSED_TAB_CAPACITY,
            closed_tab_bytes: DEFAULT_CLOSED_TAB_BYTES,
        }
    }
}

// ---------------------------------------------------------------------------
// Generic byte-bounded LRU cache
// ---------------------------------------------------------------------------

/// Cumulative counters for a [`ByteLruCache`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheCounters {
    pub hits: u64,
    pub misses: u64,
    pub inserts: u64,
    pub replacements: u64,
    pub evictions: u64,
    pub oversize_rejected: u64,
    pub removals: u64,
    pub bytes_evicted: u64,
}

/// Result of inserting into a [`ByteLruCache`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheInsert {
    Stored {
        evicted: usize,
        bytes_evicted: usize,
        replaced: bool,
    },
    Rejected {
        weight: usize,
        limit: usize,
        evicted: usize,
        bytes_evicted: usize,
    },
}

/// A small LRU cache bounded by total bytes, entry count and entry size.
///
/// Recency is tracked with lazy tick entries in a `VecDeque`; stale order
/// entries are compacted so repeated hits do not grow the queue without bound.
#[derive(Debug)]
pub struct ByteLruCache<K, V> {
    entries: HashMap<K, CacheEntry<V>>,
    order: VecDeque<(K, u64)>,
    next_tick: u64,
    max_bytes: usize,
    max_entries: usize,
    max_entry_bytes: usize,
    used_bytes: usize,
    peak_bytes: usize,
    counters: CacheCounters,
}

#[derive(Debug)]
struct CacheEntry<V> {
    value: V,
    weight: usize,
    tick: u64,
}

impl<K, V> ByteLruCache<K, V>
where
    K: Eq + Hash + Clone,
{
    /// Create a byte-bounded cache with no entry-count or per-entry cap.
    pub fn new(max_bytes: usize) -> Self {
        Self::with_limits(max_bytes, usize::MAX, max_bytes)
    }

    /// Create a cache with explicit total-byte, entry-count and per-entry caps.
    pub fn with_limits(max_bytes: usize, max_entries: usize, max_entry_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            next_tick: 0,
            max_bytes,
            max_entries,
            max_entry_bytes,
            used_bytes: 0,
            peak_bytes: 0,
            counters: CacheCounters::default(),
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn used_bytes(&self) -> usize {
        self.used_bytes
    }

    pub fn peak_bytes(&self) -> usize {
        self.peak_bytes
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    pub fn max_entries(&self) -> usize {
        self.max_entries
    }

    pub fn max_entry_bytes(&self) -> usize {
        self.max_entry_bytes
    }

    pub fn counters(&self) -> CacheCounters {
        self.counters
    }

    fn tick(&mut self) -> u64 {
        self.next_tick = self.next_tick.wrapping_add(1);
        self.next_tick
    }

    fn push_order(&mut self, key: K, tick: u64) {
        self.order.push_back((key, tick));
        let limit = self.entries.len().saturating_mul(2).saturating_add(16);
        if self.order.len() > limit {
            let entries = &self.entries;
            let order = &mut self.order;
            order.retain(|(key, tick)| entries.get(key).is_some_and(|entry| entry.tick == *tick));
        }
    }

    /// Look up `key` and mark it most recently used.
    pub fn get(&mut self, key: &K) -> Option<&V> {
        if !self.entries.contains_key(key) {
            self.counters.misses = self.counters.misses.saturating_add(1);
            return None;
        }
        let tick = self.tick();
        if let Some(entry) = self.entries.get_mut(key) {
            entry.tick = tick;
        }
        self.counters.hits = self.counters.hits.saturating_add(1);
        let key_clone = (*key).clone();
        self.push_order(key_clone, tick);
        self.entries.get(key).map(|entry| &entry.value)
    }

    /// Look up `key` without changing recency or counters.
    pub fn peek(&self, key: &K) -> Option<&V> {
        self.entries.get(key).map(|entry| &entry.value)
    }

    fn note_miss(&mut self) {
        self.counters.misses = self.counters.misses.saturating_add(1);
    }

    pub fn contains_key(&self, key: &K) -> bool {
        self.entries.contains_key(key)
    }

    /// Insert or replace `key` with an explicit byte `weight`.
    ///
    /// Oversized entries are rejected (and any previous value for the key is
    /// removed so a stale value cannot survive a replacement that is too big
    /// to cache).
    pub fn insert(&mut self, key: K, value: V, weight: usize) -> CacheInsert {
        let mut evicted = 0usize;
        let mut bytes_evicted = 0usize;
        let mut replaced = false;

        if let Some(old) = self.remove_entry(&key) {
            self.counters.removals = self.counters.removals.saturating_add(1);
            self.counters.replacements = self.counters.replacements.saturating_add(1);
            replaced = true;
            bytes_evicted = bytes_evicted.saturating_add(old.weight);
        }

        let limit = self.max_bytes.min(self.max_entry_bytes);
        if self.max_entries == 0 || weight > self.max_bytes || weight > self.max_entry_bytes {
            self.counters.oversize_rejected = self.counters.oversize_rejected.saturating_add(1);
            return CacheInsert::Rejected {
                weight,
                limit,
                evicted,
                bytes_evicted,
            };
        }

        while self.used_bytes.saturating_add(weight) > self.max_bytes
            || self.entries.len() >= self.max_entries
        {
            let Some((_, evicted_weight)) = self.evict_one() else {
                break;
            };
            evicted = evicted.saturating_add(1);
            bytes_evicted = bytes_evicted.saturating_add(evicted_weight);
        }

        let tick = self.tick();
        self.entries.insert(
            key.clone(),
            CacheEntry {
                value,
                weight,
                tick,
            },
        );
        self.push_order(key, tick);
        self.used_bytes = self.used_bytes.saturating_add(weight);
        self.peak_bytes = self.peak_bytes.max(self.used_bytes);
        self.counters.inserts = self.counters.inserts.saturating_add(1);
        CacheInsert::Stored {
            evicted,
            bytes_evicted,
            replaced,
        }
    }

    /// Remove `key` and return its value.
    pub fn remove(&mut self, key: &K) -> Option<V> {
        let entry = self.remove_entry(key)?;
        self.counters.removals = self.counters.removals.saturating_add(1);
        Some(entry.value)
    }

    fn remove_entry(&mut self, key: &K) -> Option<CacheEntry<V>> {
        let entry = self.entries.remove(key)?;
        self.used_bytes = self.used_bytes.saturating_sub(entry.weight);
        Some(entry)
    }

    fn evict_one(&mut self) -> Option<(K, usize)> {
        while let Some((key, tick)) = self.order.pop_front() {
            let matches = self
                .entries
                .get(&key)
                .is_some_and(|entry| entry.tick == tick);
            if !matches {
                continue;
            }
            let entry = self.remove_entry(&key)?;
            self.counters.evictions = self.counters.evictions.saturating_add(1);
            self.counters.bytes_evicted = self
                .counters
                .bytes_evicted
                .saturating_add(entry.weight as u64);
            return Some((key, entry.weight));
        }
        None
    }

    /// Remove all entries, returning the number of bytes released.
    pub fn clear(&mut self) -> usize {
        let freed = self.used_bytes;
        self.entries.clear();
        self.order.clear();
        self.used_bytes = 0;
        freed
    }

    /// Change the limits and immediately evict entries that exceed them.
    pub fn set_limits(&mut self, max_bytes: usize, max_entries: usize, max_entry_bytes: usize) {
        self.max_bytes = max_bytes;
        self.max_entries = max_entries;
        self.max_entry_bytes = max_entry_bytes;
        let mut oversized = Vec::new();
        for (key, entry) in &self.entries {
            if entry.weight > max_entry_bytes {
                oversized.push((*key).clone());
            }
        }
        for key in oversized {
            if let Some(entry) = self.remove_entry(&key) {
                self.counters.evictions = self.counters.evictions.saturating_add(1);
                self.counters.bytes_evicted = self
                    .counters
                    .bytes_evicted
                    .saturating_add(entry.weight as u64);
            }
        }
        while self.used_bytes > self.max_bytes || self.entries.len() > self.max_entries {
            if self.evict_one().is_none() {
                break;
            }
        }
    }

    /// Evict least-recently-used entries until at most `max_bytes` remain.
    /// Returns the number of bytes released.
    pub fn trim_to(&mut self, max_bytes: usize) -> usize {
        let before = self.used_bytes;
        while self.used_bytes > max_bytes {
            if self.evict_one().is_none() {
                break;
            }
        }
        before.saturating_sub(self.used_bytes)
    }
}

// ---------------------------------------------------------------------------
// Snapshot cache
// ---------------------------------------------------------------------------

/// Errors from revision-checked snapshot and document-cache operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheError {
    /// The document id was closed; stale completions must not touch it.
    ClosedDocument(DocumentId),
    /// A revision token belonged to a different document.
    RevisionDocumentMismatch {
        document: DocumentId,
        revision: Revision,
    },
    /// The requested revision is older than the snapshot already cached.
    StaleRevision {
        document: DocumentId,
        current: u64,
        requested: u64,
    },
}

impl fmt::Display for CacheError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CacheError::ClosedDocument(document) => {
                write!(f, "document {document:?} is closed")
            }
            CacheError::RevisionDocumentMismatch {
                document,
                revision,
            } => {
                let revision_document = revision.document;
                write!(
                    f,
                    "revision {revision_document:?} does not belong to document {document:?}"
                )
            }
            CacheError::StaleRevision {
                document,
                current,
                requested,
            } => write!(
                f,
                "revision {requested} for document {document:?} is older than cached revision {current}"
            ),
        }
    }
}

impl std::error::Error for CacheError {}

/// Counters and occupancy for a [`SnapshotCache`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotStats {
    pub entries: usize,
    pub bytes: usize,
    pub peak_bytes: usize,
    pub max_bytes: usize,
    pub max_snapshot_bytes: usize,
    pub counters: CacheCounters,
    pub revisions_replaced: u64,
    pub stale_revisions_rejected: u64,
    pub copies_loaded: u64,
    pub bytes_loaded: u64,
    pub copies_avoided: u64,
    pub bytes_avoided: u64,
    pub bytes_released: u64,
    pub oversized_bypassed: u64,
}

/// Byte-bounded cache holding at most one current text snapshot per document.
///
/// The cache never retains historical revisions: a new revision for the same
/// document replaces the old snapshot, keeping undo depth out of the cached
/// byte cost. Callers that still hold a cloned snapshot keep using its shared
/// allocation until they drop it.
#[derive(Debug)]
pub struct SnapshotCache {
    cache: ByteLruCache<DocumentId, TextSnapshot>,
    revisions_replaced: u64,
    stale_revisions_rejected: u64,
    copies_loaded: u64,
    bytes_loaded: u64,
    copies_avoided: u64,
    bytes_avoided: u64,
    bytes_released: u64,
    oversized_bypassed: u64,
}

impl SnapshotCache {
    pub fn new(max_bytes: usize, max_snapshot_bytes: usize) -> Self {
        Self {
            cache: ByteLruCache::with_limits(max_bytes, usize::MAX, max_snapshot_bytes),
            revisions_replaced: 0,
            stale_revisions_rejected: 0,
            copies_loaded: 0,
            bytes_loaded: 0,
            copies_avoided: 0,
            bytes_avoided: 0,
            bytes_released: 0,
            oversized_bypassed: 0,
        }
    }

    /// Return the cached snapshot for `(document, revision)`, loading it with
    /// `load` only on a cache miss or when the revision advanced.
    ///
    /// A revision older than the cached one is rejected without calling
    /// `load` or replacing the newer snapshot.
    pub fn snapshot(
        &mut self,
        document: DocumentId,
        revision: Revision,
        load: impl FnOnce() -> String,
    ) -> Result<TextSnapshot, CacheError> {
        if revision.document != document {
            return Err(CacheError::RevisionDocumentMismatch { document, revision });
        }
        let existing_revision = self.cache.peek(&document).map(|snapshot| snapshot.revision);
        if let Some(cached_revision) = existing_revision {
            if cached_revision == revision {
                let snapshot = self
                    .cache
                    .get(&document)
                    .expect("snapshot was present")
                    .clone();
                let bytes = snapshot.len();
                self.copies_avoided = self.copies_avoided.saturating_add(1);
                self.bytes_avoided = self.bytes_avoided.saturating_add(bytes as u64);
                return Ok(snapshot);
            }
            if cached_revision.number > revision.number {
                self.stale_revisions_rejected = self.stale_revisions_rejected.saturating_add(1);
                return Err(CacheError::StaleRevision {
                    document,
                    current: cached_revision.number,
                    requested: revision.number,
                });
            }
            if let Some(old) = self.cache.remove(&document) {
                let bytes = old.len();
                self.bytes_released = self.bytes_released.saturating_add(bytes as u64);
                self.revisions_replaced = self.revisions_replaced.saturating_add(1);
            }
        }

        self.cache.note_miss();
        let text = load();
        let bytes = text.len();
        self.copies_loaded = self.copies_loaded.saturating_add(1);
        self.bytes_loaded = self.bytes_loaded.saturating_add(bytes as u64);
        let snapshot = TextSnapshot::new(document, revision, text);
        if matches!(
            self.cache.insert(document, snapshot.clone(), bytes),
            CacheInsert::Rejected { .. }
        ) {
            self.oversized_bypassed = self.oversized_bypassed.saturating_add(1);
        }
        Ok(snapshot)
    }

    /// Cached snapshot handle without loading or changing hit counters.
    pub fn peek(&self, document: DocumentId) -> Option<TextSnapshot> {
        self.cache.peek(&document).cloned()
    }

    /// Remove one document's cached snapshot and return it.
    pub fn remove(&mut self, document: DocumentId) -> Option<TextSnapshot> {
        let snapshot = self.cache.remove(&document)?;
        self.bytes_released = self.bytes_released.saturating_add(snapshot.len() as u64);
        Some(snapshot)
    }

    /// Drop every cached snapshot, returning bytes released from cache
    /// ownership. Handles held elsewhere remain valid but are no longer cached.
    pub fn clear(&mut self) -> usize {
        let freed = self.cache.clear();
        self.bytes_released = self.bytes_released.saturating_add(freed as u64);
        freed
    }

    pub fn set_limits(&mut self, max_bytes: usize, max_snapshot_bytes: usize) {
        let before = self.cache.used_bytes();
        self.cache
            .set_limits(max_bytes, usize::MAX, max_snapshot_bytes);
        let released = before.saturating_sub(self.cache.used_bytes());
        self.bytes_released = self.bytes_released.saturating_add(released as u64);
    }

    /// Release least-recently-used snapshots until at most `max_bytes` remain.
    pub fn trim_to(&mut self, max_bytes: usize) -> usize {
        let freed = self.cache.trim_to(max_bytes);
        self.bytes_released = self.bytes_released.saturating_add(freed as u64);
        freed
    }

    pub fn stats(&self) -> SnapshotStats {
        SnapshotStats {
            entries: self.cache.len(),
            bytes: self.cache.used_bytes(),
            peak_bytes: self.cache.peak_bytes(),
            max_bytes: self.cache.max_bytes(),
            max_snapshot_bytes: self.cache.max_entry_bytes(),
            counters: self.cache.counters(),
            revisions_replaced: self.revisions_replaced,
            stale_revisions_rejected: self.stale_revisions_rejected,
            copies_loaded: self.copies_loaded,
            bytes_loaded: self.bytes_loaded,
            copies_avoided: self.copies_avoided,
            bytes_avoided: self.bytes_avoided,
            bytes_released: self.bytes_released,
            oversized_bypassed: self.oversized_bypassed,
        }
    }
}

// ---------------------------------------------------------------------------
// Closed-tab metadata stack
// ---------------------------------------------------------------------------

/// Text-free metadata retained for Reopen Closed File.
///
/// This deliberately has no text, undo or recovery payload. A dirty closed tab
/// was saved or deliberately discarded through the existing close prompt and
/// journal policy; clean tabs can be reopened from disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClosedTab {
    pub path: Option<PathBuf>,
    pub title: Option<String>,
    pub encoding: Option<String>,
    pub cursor: usize,
    pub anchor: Option<usize>,
    pub scroll_line: u64,
}

impl ClosedTab {
    pub fn file(path: impl Into<PathBuf>) -> Self {
        Self {
            path: Some(path.into()),
            title: None,
            encoding: None,
            cursor: 0,
            anchor: None,
            scroll_line: 0,
        }
    }

    pub fn with_encoding(mut self, encoding: impl Into<String>) -> Self {
        self.encoding = Some(encoding.into());
        self
    }

    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// Metadata byte weight; bounded independently of document size.
    pub fn weight(&self) -> usize {
        let path = self.path.as_ref().map_or(0, |path| path.as_os_str().len());
        let title = self.title.as_ref().map_or(0, String::len);
        let encoding = self.encoding.as_ref().map_or(0, String::len);
        std::mem::size_of::<Self>()
            .saturating_add(path)
            .saturating_add(title)
            .saturating_add(encoding)
    }
}

/// Counters for the bounded closed-tab metadata stack.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClosedTabStats {
    pub entries: usize,
    pub bytes: usize,
    pub peak_bytes: usize,
    pub max_entries: usize,
    pub max_bytes: usize,
    pub pushes: u64,
    pub evictions: u64,
    pub duplicates_replaced: u64,
    pub rejected: u64,
    pub bytes_evicted: u64,
}

/// Result of pushing a closed-tab record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClosedTabPush {
    pub retained: bool,
    pub evicted: usize,
    pub bytes_evicted: usize,
    pub replaced_duplicate: bool,
}

/// Most-recently-closed stack bounded by entry count and metadata bytes.
#[derive(Debug, Default)]
pub struct ClosedTabStack {
    entries: VecDeque<ClosedTab>,
    max_entries: usize,
    max_bytes: usize,
    used_bytes: usize,
    peak_bytes: usize,
    pushes: u64,
    evictions: u64,
    duplicates_replaced: u64,
    rejected: u64,
    bytes_evicted: u64,
}

impl ClosedTabStack {
    pub fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            max_entries,
            max_bytes,
            used_bytes: 0,
            peak_bytes: 0,
            pushes: 0,
            evictions: 0,
            duplicates_replaced: 0,
            rejected: 0,
            bytes_evicted: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn used_bytes(&self) -> usize {
        self.used_bytes
    }

    pub fn peak_bytes(&self) -> usize {
        self.peak_bytes
    }

    pub fn max_entries(&self) -> usize {
        self.max_entries
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Record a newly closed tab. Duplicate paths replace their older entry so
    /// the stack stays most-recent first and cannot fill with the same file.
    pub fn push(&mut self, entry: ClosedTab) -> ClosedTabPush {
        self.pushes = self.pushes.saturating_add(1);
        let weight = entry.weight();
        let mut evicted = 0usize;
        let mut bytes_evicted = 0usize;
        let mut replaced_duplicate = false;

        if weight > self.max_bytes || self.max_entries == 0 {
            self.rejected = self.rejected.saturating_add(1);
            return ClosedTabPush {
                retained: false,
                evicted,
                bytes_evicted,
                replaced_duplicate,
            };
        }

        let duplicate_index = entry.path.as_deref().and_then(|path| {
            self.entries
                .iter()
                .position(|closed| closed.path.as_deref() == Some(path))
        });
        if let Some(index) = duplicate_index {
            if let Some(old) = self.entries.remove(index) {
                self.used_bytes = self.used_bytes.saturating_sub(old.weight());
                self.duplicates_replaced = self.duplicates_replaced.saturating_add(1);
                replaced_duplicate = true;
            }
        }

        while self.entries.len() >= self.max_entries
            || self.used_bytes.saturating_add(weight) > self.max_bytes
        {
            let Some(old) = self.entries.pop_front() else {
                break;
            };
            let old_weight = old.weight();
            self.used_bytes = self.used_bytes.saturating_sub(old_weight);
            self.evictions = self.evictions.saturating_add(1);
            self.bytes_evicted = self.bytes_evicted.saturating_add(old_weight as u64);
            evicted = evicted.saturating_add(1);
            bytes_evicted = bytes_evicted.saturating_add(old_weight);
        }

        self.entries.push_back(entry);
        self.used_bytes = self.used_bytes.saturating_add(weight);
        self.peak_bytes = self.peak_bytes.max(self.used_bytes);
        ClosedTabPush {
            retained: true,
            evicted,
            bytes_evicted,
            replaced_duplicate,
        }
    }

    pub fn pop(&mut self) -> Option<ClosedTab> {
        let entry = self.entries.pop_back()?;
        self.used_bytes = self.used_bytes.saturating_sub(entry.weight());
        Some(entry)
    }

    pub fn peek(&self) -> Option<&ClosedTab> {
        self.entries.back()
    }

    /// Iterate newest first.
    pub fn iter(&self) -> impl Iterator<Item = &ClosedTab> + '_ {
        self.entries.iter().rev()
    }

    pub fn clear(&mut self) -> usize {
        let freed = self.used_bytes;
        self.entries.clear();
        self.used_bytes = 0;
        freed
    }

    pub fn set_limits(&mut self, max_entries: usize, max_bytes: usize) {
        self.max_entries = max_entries;
        self.max_bytes = max_bytes;
        while self.entries.len() > self.max_entries || self.used_bytes > self.max_bytes {
            let Some(old) = self.entries.pop_front() else {
                break;
            };
            let old_weight = old.weight();
            self.used_bytes = self.used_bytes.saturating_sub(old_weight);
            self.evictions = self.evictions.saturating_add(1);
            self.bytes_evicted = self.bytes_evicted.saturating_add(old_weight as u64);
        }
    }

    pub fn stats(&self) -> ClosedTabStats {
        ClosedTabStats {
            entries: self.entries.len(),
            bytes: self.used_bytes,
            peak_bytes: self.peak_bytes,
            max_entries: self.max_entries,
            max_bytes: self.max_bytes,
            pushes: self.pushes,
            evictions: self.evictions,
            duplicates_replaced: self.duplicates_replaced,
            rejected: self.rejected,
            bytes_evicted: self.bytes_evicted,
        }
    }
}

// ---------------------------------------------------------------------------
// Document memory cache
// ---------------------------------------------------------------------------

/// Outcome of closing a document.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CloseOutcome {
    pub was_open: bool,
    pub released_bytes: usize,
    pub closed_tab_retained: bool,
    pub closed_tab_evicted: usize,
    pub closed_tab_evicted_bytes: usize,
}

/// Aggregate memory statistics for one [`DocumentCache`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryStats {
    pub budgets: MemoryBudgets,
    pub open_documents: usize,
    pub closed_documents: u64,
    pub snapshots: SnapshotStats,
    pub closed_tabs: ClosedTabStats,
    pub closed_releases: u64,
    pub bytes_released_on_close: u64,
    pub idle_trims: u64,
    pub bytes_released_on_idle_trim: u64,
}

impl MemoryStats {
    /// Bytes currently retained by bounded caches in this module (derived
    /// snapshots plus closed-tab metadata). The editor buffer and native undo
    /// history are not counted here.
    pub fn retained_cache_bytes(&self) -> usize {
        self.snapshots.bytes.saturating_add(self.closed_tabs.bytes)
    }

    /// Compare a measured idle RSS sample with the configured target.
    pub fn compare_idle_rss(&self, measured_rss_bytes: u64) -> IdleRssComparison {
        IdleRssComparison::new(self.budgets.idle_rss_target_bytes, measured_rss_bytes)
    }
}

impl fmt::Display for MemoryStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let open_documents = self.open_documents;
        let entries = self.snapshots.entries;
        let bytes = self.snapshots.bytes;
        let max_bytes = self.snapshots.max_bytes;
        let closed_entries = self.closed_tabs.entries;
        let closed_bytes = self.closed_tabs.bytes;
        let closed_max_bytes = self.closed_tabs.max_bytes;
        let idle_target_mib = self.budgets.idle_rss_target_bytes / (1024 * 1024);
        write!(
            f,
            "open docs: {open_documents}, cached snapshots: {entries} \
             ({bytes} / {max_bytes} bytes), closed tabs: {closed_entries} \
             ({closed_bytes} / {closed_max_bytes} bytes), \
             idle target: {idle_target_mib} MiB"
        )
    }
}

/// Lifetime counters for one [`DocumentCache`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DocumentCacheCounters {
    pub closed_documents: u64,
    pub closed_releases: u64,
    pub bytes_released_on_close: u64,
    pub idle_trims: u64,
    pub bytes_released_on_idle_trim: u64,
    pub snapshots_loaded: u64,
    pub snapshots_avoided: u64,
    pub stale_snapshot_rejections: u64,
}

/// Central bounded cache and lifecycle registry for open document resources.
#[derive(Debug)]
pub struct DocumentCache {
    budgets: MemoryBudgets,
    snapshots: SnapshotCache,
    closed_tabs: ClosedTabStack,
    open_documents: HashMap<DocumentId, Option<u64>>,
    counters: DocumentCacheCounters,
}

impl Default for DocumentCache {
    fn default() -> Self {
        Self::new()
    }
}

impl DocumentCache {
    pub fn new() -> Self {
        Self::with_budgets(MemoryBudgets::default())
    }

    pub fn with_budgets(budgets: MemoryBudgets) -> Self {
        Self {
            budgets,
            snapshots: SnapshotCache::new(budgets.cache_bytes, budgets.max_snapshot_bytes),
            closed_tabs: ClosedTabStack::new(budgets.closed_tab_capacity, budgets.closed_tab_bytes),
            open_documents: HashMap::new(),
            counters: DocumentCacheCounters::default(),
        }
    }

    pub fn budgets(&self) -> MemoryBudgets {
        self.budgets
    }

    /// Update budgets and immediately trim caches that exceed them.
    pub fn set_budgets(&mut self, budgets: MemoryBudgets) {
        self.budgets = budgets;
        self.snapshots
            .set_limits(budgets.cache_bytes, budgets.max_snapshot_bytes);
        self.closed_tabs
            .set_limits(budgets.closed_tab_capacity, budgets.closed_tab_bytes);
    }

    /// Register a newly opened document before a worker can request its text.
    pub fn open(&mut self, document: DocumentId) -> bool {
        let Entry::Vacant(entry) = self.open_documents.entry(document) else {
            return false;
        };
        entry.insert(None);
        true
    }

    pub fn is_open(&self, document: DocumentId) -> bool {
        self.open_documents.contains_key(&document)
    }

    /// Whether this id has no currently open document.
    pub fn is_closed(&self, document: DocumentId) -> bool {
        !self.is_open(document)
    }

    /// Return the current snapshot for `(document, revision)`, loading it on a
    /// miss. An open document's newest observed revision survives cache eviction.
    /// Only a registered open document can load a snapshot.
    pub fn snapshot(
        &mut self,
        document: DocumentId,
        revision: Revision,
        load: impl FnOnce() -> String,
    ) -> Result<TextSnapshot, CacheError> {
        let Some(latest) = self.open_documents.get_mut(&document) else {
            self.counters.stale_snapshot_rejections =
                self.counters.stale_snapshot_rejections.saturating_add(1);
            return Err(CacheError::ClosedDocument(document));
        };
        if revision.document == document {
            if let Some(current) = latest.filter(|current| *current > revision.number) {
                self.counters.stale_snapshot_rejections =
                    self.counters.stale_snapshot_rejections.saturating_add(1);
                return Err(CacheError::StaleRevision {
                    document,
                    current,
                    requested: revision.number,
                });
            }
        }
        let result = self.snapshots.snapshot(document, revision, load);
        if result.is_ok() {
            *latest = Some(revision.number);
        }
        self.counters.snapshots_loaded = self.snapshots.copies_loaded;
        self.counters.snapshots_avoided = self.snapshots.copies_avoided;
        if matches!(&result, Err(CacheError::StaleRevision { .. })) {
            self.counters.stale_snapshot_rejections =
                self.counters.stale_snapshot_rejections.saturating_add(1);
        }
        result
    }

    pub fn cached_snapshot(&self, document: DocumentId) -> Option<TextSnapshot> {
        self.snapshots.peek(document)
    }

    /// Drop the cached snapshot for an open document, for example after an
    /// external reload or conflict decision replaced the buffer text.
    pub fn invalidate(&mut self, document: DocumentId) -> Option<TextSnapshot> {
        self.snapshots.remove(document)
    }

    /// Unregister a document and release its cached snapshot. Optionally keep
    /// bounded text-free metadata for the closed tab.
    ///
    /// Closing a document that is not open is idempotent and does not add a
    /// duplicate closed-tab record.
    pub fn close(&mut self, document: DocumentId, record: Option<ClosedTab>) -> CloseOutcome {
        if self.open_documents.remove(&document).is_none() {
            return CloseOutcome::default();
        }
        let released_bytes = self
            .snapshots
            .remove(document)
            .map_or(0, |snapshot| snapshot.len());
        self.counters.closed_documents = self.counters.closed_documents.saturating_add(1);
        self.counters.closed_releases = self.counters.closed_releases.saturating_add(1);
        self.counters.bytes_released_on_close = self
            .counters
            .bytes_released_on_close
            .saturating_add(released_bytes as u64);

        let mut outcome = CloseOutcome {
            was_open: true,
            released_bytes,
            ..CloseOutcome::default()
        };
        if let Some(record) = record {
            let push = self.closed_tabs.push(record);
            outcome.closed_tab_retained = push.retained;
            outcome.closed_tab_evicted = push.evicted;
            outcome.closed_tab_evicted_bytes = push.bytes_evicted;
        }
        outcome
    }

    /// Pop the most recently closed file metadata for Reopen Closed File.
    pub fn take_closed_tab(&mut self) -> Option<ClosedTab> {
        self.closed_tabs.pop()
    }

    pub fn closed_tabs(&self) -> &ClosedTabStack {
        &self.closed_tabs
    }

    /// Release all derived snapshot allocations while keeping open-document
    /// identity, closed-tab metadata, native undo and on-disk recovery drafts
    /// untouched. Called from an idle handler when no snapshot is in active use.
    pub fn trim_idle(&mut self) -> usize {
        let freed = self.snapshots.clear();
        self.counters.idle_trims = self.counters.idle_trims.saturating_add(1);
        self.counters.bytes_released_on_idle_trim = self
            .counters
            .bytes_released_on_idle_trim
            .saturating_add(freed as u64);
        freed
    }

    /// Trim cached snapshots to a caller-supplied byte ceiling (for example a
    /// lower background or critical memory budget) without changing configured
    /// limits. Returns bytes released.
    pub fn trim_snapshots_to(&mut self, max_bytes: usize) -> usize {
        let freed = self.snapshots.trim_to(max_bytes);
        self.counters.bytes_released_on_idle_trim = self
            .counters
            .bytes_released_on_idle_trim
            .saturating_add(freed as u64);
        freed
    }

    pub fn stats(&self) -> MemoryStats {
        MemoryStats {
            budgets: self.budgets,
            open_documents: self.open_documents.len(),
            closed_documents: self.counters.closed_documents,
            snapshots: self.snapshots.stats(),
            closed_tabs: self.closed_tabs.stats(),
            closed_releases: self.counters.closed_releases,
            bytes_released_on_close: self.counters.bytes_released_on_close,
            idle_trims: self.counters.idle_trims,
            bytes_released_on_idle_trim: self.counters.bytes_released_on_idle_trim,
        }
    }

    pub fn counters(&self) -> DocumentCacheCounters {
        self.counters
    }

    /// Human-readable one-line resource report suitable for a status bar or
    /// diagnostics panel.
    pub fn report(&self) -> String {
        self.stats().to_string()
    }
}

// ---------------------------------------------------------------------------
// Idle RSS comparison and /proc probe
// ---------------------------------------------------------------------------

/// Parsed process memory values from `/proc/<pid>/status`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProcessMemory {
    pub rss_bytes: u64,
    pub hwm_bytes: u64,
}

/// Parse `VmRSS` and `VmHWM` (reported in KiB) from `/proc/<pid>/status`.
pub fn parse_proc_status(contents: &str) -> Option<ProcessMemory> {
    let mut rss = None;
    let mut hwm = None;
    for line in contents.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            rss = parse_kib(rest);
        } else if let Some(rest) = line.strip_prefix("VmHWM:") {
            hwm = parse_kib(rest);
        }
    }
    match (rss, hwm) {
        (None, None) => None,
        (rss, hwm) => Some(ProcessMemory {
            rss_bytes: rss.unwrap_or(0),
            hwm_bytes: hwm.unwrap_or(0),
        }),
    }
}

fn parse_kib(rest: &str) -> Option<u64> {
    let value = rest.split_whitespace().next()?.parse::<u64>().ok()?;
    value.checked_mul(1024)
}

/// Read this process's current RSS and peak HWM on Linux. Returns `None` when
/// `/proc/self/status` is unavailable.
pub fn current_process_memory() -> Option<ProcessMemory> {
    fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|contents| parse_proc_status(&contents))
}

/// Result of comparing measured idle RSS with the proposed target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdleRssComparison {
    pub target_bytes: u64,
    pub measured_rss_bytes: u64,
    /// Positive when measured RSS is below the target, negative when over.
    pub headroom_bytes: i128,
    pub meets_target: bool,
}

impl IdleRssComparison {
    pub fn new(target_bytes: u64, measured_rss_bytes: u64) -> Self {
        let headroom_bytes = i128::from(target_bytes) - i128::from(measured_rss_bytes);
        Self {
            target_bytes,
            measured_rss_bytes,
            headroom_bytes,
            meets_target: measured_rss_bytes <= target_bytes,
        }
    }

    /// One-line status for UI or logs, calling out target misses explicitly.
    pub fn summary(&self) -> String {
        let measured_mib = self.measured_rss_bytes as f64 / (1024.0 * 1024.0);
        let target_mib = self.target_bytes as f64 / (1024.0 * 1024.0);
        let headroom_mib = self.headroom_bytes as f64 / (1024.0 * 1024.0);
        let status = if self.meets_target {
            "within target"
        } else {
            "MISSES target"
        };
        format!(
            "idle RSS {measured_mib:.1} MiB vs {target_mib:.1} MiB target \
             ({status}, {headroom_mib:+.1} MiB)"
        )
    }
}

impl MemoryStats {
    /// Compare a measurement using this cache's configured target.
    pub fn compare_idle(&self, measured: ProcessMemory) -> IdleRssComparison {
        self.compare_idle_rss(measured.rss_bytes)
    }
}

/// Convenience constructor for a closed-tab record from a path, keeping the
/// metadata API terse at call sites.
pub fn closed_file_record(path: &Path) -> ClosedTab {
    ClosedTab::file(path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Change, Document};

    fn revision(n: u64) -> (DocumentId, Revision) {
        let mut document = Document::untitled();
        let id = document.id();
        for _ in 0..n {
            let current = document.revision();
            document.record(current, Change::Edit).unwrap();
        }
        (id, document.revision())
    }

    #[test]
    fn t086_shared_text_and_bytes_do_not_duplicate_payloads() {
        let text = SharedText::new("a".repeat(1024 * 1024));
        let clone = text.clone();
        assert!(text.shares_allocation(&clone));
        assert_eq!(text.len(), 1024 * 1024);
        assert_eq!(text.strong_count(), 2);
        assert_eq!(clone.as_str(), text.as_str());

        let bytes = SharedBytes::new(vec![7u8; 512 * 1024]);
        let bytes_clone = bytes.clone();
        assert!(bytes.shares_allocation(&bytes_clone));
        assert_eq!(bytes.as_slice().as_ptr(), bytes_clone.as_slice().as_ptr());
        assert_eq!(bytes.len(), 512 * 1024);

        // The only owner can take the allocation back without copying.
        let pointer = text.as_str().as_ptr();
        drop(clone);
        let owned = text.into_string();
        assert_eq!(owned.as_ptr(), pointer);
        assert_eq!(bytes.strong_count(), 2);
        drop(bytes_clone);
        assert_eq!(bytes.into_bytes().len(), 512 * 1024);
    }

    #[test]
    fn t086_byte_lru_cache_bounds_bytes_entries_and_evicts_lru() {
        let mut cache = ByteLruCache::with_limits(10, 3, 6);
        assert!(matches!(
            cache.insert("a", 1, 4),
            CacheInsert::Stored { evicted: 0, .. }
        ));
        assert!(matches!(
            cache.insert("b", 2, 4),
            CacheInsert::Stored { evicted: 0, .. }
        ));
        assert_eq!(cache.used_bytes(), 8);
        assert_eq!(cache.peak_bytes(), 8);

        // Touch "a" so "b" becomes least recently used.
        assert_eq!(cache.get(&"a"), Some(&1));
        assert_eq!(cache.counters().hits, 1);
        assert_eq!(cache.get(&"missing"), None);
        assert_eq!(cache.counters().misses, 1);

        // Adding 4 bytes must evict "b" to stay within the 10-byte budget.
        match cache.insert("c", 3, 4) {
            CacheInsert::Stored {
                evicted,
                bytes_evicted,
                replaced,
            } => {
                assert_eq!(evicted, 1);
                assert_eq!(bytes_evicted, 4);
                assert!(!replaced);
            }
            other => panic!("expected stored, got {other:?}"),
        }
        assert!(cache.contains_key(&"a"));
        assert!(!cache.contains_key(&"b"));
        assert!(cache.contains_key(&"c"));
        assert_eq!(cache.used_bytes(), 8);

        // Oversized entries are rejected and never retained.
        match cache.insert("big", 4, 11) {
            CacheInsert::Rejected { weight, limit, .. } => {
                assert_eq!(weight, 11);
                assert_eq!(limit, 6);
            }
            other => panic!("expected rejection, got {other:?}"),
        }
        assert!(!cache.contains_key(&"big"));
        assert_eq!(cache.counters().oversize_rejected, 1);

        // Replacing an entry with an oversized value drops the old value so a
        // stale version cannot remain cached under the same key.
        assert!(matches!(
            cache.insert("a", 9, 7),
            CacheInsert::Rejected { .. }
        ));
        assert!(!cache.contains_key(&"a"));
        assert!(cache.used_bytes() <= cache.max_bytes());

        // Entry-count bound evicts the oldest entry even when bytes fit.
        let mut entries = ByteLruCache::with_limits(100, 2, 100);
        entries.insert("x", 1, 1);
        entries.insert("y", 2, 1);
        entries.insert("z", 3, 1);
        assert_eq!(entries.len(), 2);
        assert!(!entries.contains_key(&"x"));
        assert_eq!(entries.counters().evictions, 1);

        // Repeated hits must not grow the lazy recency queue without bound.
        let mut hot = ByteLruCache::with_limits(100, 10, 100);
        hot.insert("k", 0, 1);
        for _ in 0..10_000 {
            assert!(hot.get(&"k").is_some());
        }
        assert!(hot.order.len() <= hot.len() * 2 + 16);

        // Lowering limits evicts immediately and clear releases everything.
        let mut bounded = ByteLruCache::with_limits(100, 10, 100);
        bounded.insert("a", 1, 20);
        bounded.insert("b", 2, 30);
        bounded.set_limits(25, 10, 25);
        assert!(bounded.used_bytes() <= 25);
        let before_trim = bounded.used_bytes();
        assert_eq!(bounded.trim_to(0), before_trim);
        assert_eq!(bounded.used_bytes(), 0);
        assert!(bounded.is_empty());
        assert_eq!(bounded.clear(), 0);
    }

    #[test]
    fn t086_snapshot_cache_shares_copies_and_rejects_stale_or_mismatched_revisions() {
        let mut cache = SnapshotCache::new(1024 * 1024, 1024 * 1024);
        let (doc, rev0) = revision(0);
        let payload = "x".repeat(4096);
        let mut loads = 0usize;
        let first = cache
            .snapshot(doc, rev0, || {
                loads += 1;
                payload.clone()
            })
            .unwrap();
        assert_eq!(loads, 1);
        assert_eq!(first.len(), 4096);
        assert_eq!(cache.stats().entries, 1);
        assert_eq!(cache.stats().bytes, 4096);

        // Same revision: no load callback, shared allocation, avoided copy
        // accounted for.
        let second = cache
            .snapshot(doc, rev0, || {
                loads += 1;
                panic!("same revision must hit the cache")
            })
            .unwrap();
        assert_eq!(loads, 1);
        assert!(first.shares_text_with(&second));
        let stats = cache.stats();
        assert_eq!(stats.counters.hits, 1);
        assert_eq!(stats.counters.misses, 1);
        assert_eq!(stats.copies_loaded, 1);
        assert_eq!(stats.copies_avoided, 1);
        assert_eq!(stats.bytes_avoided, 4096);

        // A newer revision replaces the old cached snapshot instead of keeping
        // an undo-depth-sized history of copies.
        let mut document = Document::opened("large.txt");
        let id = document.id();
        let rev_a = document.revision();
        let snap_a = cache.snapshot(id, rev_a, || "a".repeat(1000)).unwrap();
        let rev_b = document.record(rev_a, Change::Edit).unwrap();
        let snap_b = cache.snapshot(id, rev_b, || "b".repeat(2000)).unwrap();
        assert!(!snap_a.shares_text_with(&snap_b));
        assert_eq!(cache.stats().revisions_replaced, 1);
        assert_eq!(cache.stats().bytes, 2000 + 4096);
        // The old external handle remains valid even though the cache released
        // its own ownership.
        assert_eq!(snap_a.as_str().len(), 1000);

        // An older revision is rejected without replacing the newer snapshot
        // or invoking the loader.
        match cache.snapshot(id, rev_a, || panic!("stale revision must not load")) {
            Err(CacheError::StaleRevision {
                document,
                current,
                requested,
            }) => {
                assert_eq!(document, id);
                assert_eq!(current, rev_b.number);
                assert_eq!(requested, rev_a.number);
            }
            other => panic!("expected stale rejection, got {other:?}"),
        }
        assert_eq!(cache.stats().stale_revisions_rejected, 1);
        assert_eq!(cache.peek(id).unwrap().revision(), rev_b);

        // A revision token from another document is rejected.
        let (other_doc, _) = revision(0);
        assert_eq!(
            cache.snapshot(other_doc, rev_b, String::new),
            Err(CacheError::RevisionDocumentMismatch {
                document: other_doc,
                revision: rev_b,
            })
        );
        assert!(cache.peek(other_doc).is_none());
    }

    #[test]
    fn t086_oversized_snapshot_is_used_but_not_retained() {
        let mut cache = SnapshotCache::new(64, 32);
        let (doc, rev) = revision(0);
        let snapshot = cache.snapshot(doc, rev, || "z".repeat(100)).unwrap();
        assert_eq!(snapshot.len(), 100);
        assert_eq!(cache.stats().entries, 0);
        assert_eq!(cache.stats().bytes, 0);
        assert_eq!(cache.stats().oversized_bypassed, 1);
        // The caller's snapshot still shares no cache state; a second call
        // loads again because the oversized value was not retained.
        let again = cache.snapshot(doc, rev, || "z".repeat(100)).unwrap();
        assert_eq!(cache.stats().copies_loaded, 2);
        assert!(!snapshot.shares_text_with(&again));
    }

    #[test]
    fn t086_snapshot_cache_evicts_lru_and_reports_trimmed_bytes() {
        let mut cache = SnapshotCache::new(10, 10);
        let ids: Vec<_> = (0..3).map(|_| revision(0)).collect();
        let (a, ra) = ids[0];
        let (b, rb) = ids[1];
        let (c, rc) = ids[2];
        let _sa = cache.snapshot(a, ra, || "aaaa".to_owned()).unwrap();
        let _sb = cache.snapshot(b, rb, || "bbbb".to_owned()).unwrap();
        // Touch a so b is evicted when c is inserted.
        assert!(cache.peek(a).is_some());
        let _ = cache.snapshot(a, ra, || unreachable!()).unwrap();
        let _sc = cache.snapshot(c, rc, || "cccc".to_owned()).unwrap();
        assert_eq!(cache.stats().bytes, 8);
        assert!(cache.peek(a).is_some());
        assert!(cache.peek(c).is_some());
        assert!(cache.peek(b).is_none());
        assert_eq!(cache.stats().counters.evictions, 1);

        cache.set_limits(4, 10);
        assert_eq!(cache.stats().bytes, 4);
        assert_eq!(cache.stats().entries, 1);
        let freed = cache.clear();
        assert_eq!(freed, 4);
        assert_eq!(cache.stats().bytes, 0);
        assert!(cache.peek(a).is_none());
    }

    #[test]
    fn t086_closed_tab_stack_keeps_only_bounded_text_free_metadata() {
        let mut stack = ClosedTabStack::new(3, 1024);
        assert!(stack.peek().is_none());
        let first = ClosedTab::file("/tmp/first.txt")
            .with_encoding("utf-8")
            .with_title("first.txt");
        assert!(stack.push(first.clone()).retained);
        assert!(stack.push(ClosedTab::file("/tmp/second.txt")).retained);
        // Same path again replaces the old metadata instead of duplicating it.
        let push = stack.push(first.clone());
        assert!(push.replaced_duplicate);
        assert_eq!(stack.len(), 2);
        assert_eq!(stack.peek(), Some(&first));

        for i in 0..10 {
            let push = stack.push(ClosedTab::file(format!("/tmp/file-{i}.txt")));
            assert!(push.retained);
        }
        assert_eq!(stack.len(), 3);
        assert!(stack.used_bytes() <= 1024);
        let stats = stack.stats();
        assert!(stats.evictions >= 1);
        assert_eq!(stats.pushes, 13);
        assert_eq!(
            stack.peek().unwrap().path,
            Some(PathBuf::from("/tmp/file-9.txt"))
        );
        // Newest-first order and pop release the metadata weight.
        let newest = stack.pop().unwrap();
        assert_eq!(newest.path, Some(PathBuf::from("/tmp/file-9.txt")));
        assert_eq!(
            stack.peek().unwrap().path,
            Some(PathBuf::from("/tmp/file-8.txt"))
        );

        // An oversized metadata record is rejected, a zero capacity stack drops
        // every record, and tiny byte limits trim oldest entries.
        let mut tiny = ClosedTabStack::new(5, 16);
        assert!(!tiny.push(ClosedTab::file("/tmp/too-large.txt")).retained);
        assert_eq!(tiny.len(), 0);
        let mut byte_limited = ClosedTabStack::new(10, 200);
        for i in 0..10 {
            byte_limited.push(ClosedTab::file(format!("/tmp/b{i}.txt")));
        }
        assert!(byte_limited.len() < 10);
        assert!(byte_limited.used_bytes() <= 200);
        let retained_bytes = byte_limited.used_bytes();
        assert!(retained_bytes > 0);
        assert_eq!(byte_limited.clear(), retained_bytes);
        assert_eq!(byte_limited.used_bytes(), 0);
        assert!(byte_limited.is_empty());

        let oversized = first.clone().with_title("x".repeat(1024));
        assert!(stack.push(first.clone()).retained);
        assert!(!stack.push(oversized).retained);
        assert_eq!(stack.peek(), Some(&first));
    }

    #[test]
    fn t086_close_releases_snapshot_rejects_stale_work_and_bounds_repeated_cycles() {
        let mut cache = DocumentCache::with_budgets(MemoryBudgets {
            cache_bytes: 64 * 1024,
            max_snapshot_bytes: 32 * 1024,
            closed_tab_capacity: 4,
            closed_tab_bytes: 512,
            ..MemoryBudgets::default()
        });

        // Repeated open -> edit (advancing revision and replacing snapshot) ->
        // close cycles must leave no cached allocations or open documents.
        for cycle in 0..200 {
            let mut document = Document::opened(format!("/tmp/cycle-{cycle}.txt"));
            let id = document.id();
            assert!(cache.open(id));
            let rev0 = document.revision();
            let _before = cache.snapshot(id, rev0, || "a".repeat(4096)).unwrap();
            let rev1 = document.record(rev0, Change::Edit).unwrap();
            let _after = cache.snapshot(id, rev1, || "b".repeat(4096)).unwrap();
            assert_eq!(cache.stats().snapshots.bytes, 4096);

            let outcome = cache.close(id, Some(ClosedTab::file(format!("/tmp/cycle-{cycle}.txt"))));
            assert!(outcome.was_open);
            assert_eq!(outcome.released_bytes, 4096);
            assert!(outcome.closed_tab_retained);
            assert!(!cache.is_open(id));
            assert!(cache.is_closed(id));
            assert_eq!(cache.stats().open_documents, 0);
            assert_eq!(cache.stats().snapshots.bytes, 0);
            assert_eq!(cache.stats().snapshots.entries, 0);
            let closed_entries = cache.stats().closed_tabs.entries;

            // Stale work for the closed document is rejected before loading.
            assert_eq!(
                cache.snapshot(id, rev1, || panic!("closed document loaded")),
                Err(CacheError::ClosedDocument(id))
            );
            // Closing again is idempotent and does not duplicate metadata.
            assert_eq!(
                cache.close(id, Some(ClosedTab::file("duplicate.txt"))),
                CloseOutcome::default()
            );
            assert_eq!(cache.stats().closed_tabs.entries, closed_entries);
        }

        let stats = cache.stats();
        assert_eq!(stats.open_documents, 0);
        assert_eq!(stats.closed_documents, 200);
        assert_eq!(stats.closed_releases, 200);
        assert_eq!(stats.bytes_released_on_close, 200 * 4096);
        assert!(stats.closed_tabs.entries <= 4);
        assert!(stats.closed_tabs.bytes <= 512);
        assert!(stats.snapshots.peak_bytes <= 64 * 1024);
        assert_eq!(stats.snapshots.bytes, 0);
        assert!(stats.retained_cache_bytes() <= 512);
        assert_eq!(stats.snapshots.counters.removals, 400);
        assert!(stats.snapshots.revisions_replaced >= 200);

        // Closed metadata is text-free and bounded; taking it pops newest first.
        let newest = cache.take_closed_tab().unwrap();
        assert_eq!(
            newest.path,
            Some(PathBuf::from(format!("/tmp/cycle-{}.txt", 199)))
        );
    }

    #[test]
    fn t086_eviction_keeps_latest_revision_and_snapshot_requires_open_document() {
        let mut cache = DocumentCache::new();
        let document = DocumentId::fresh();
        let original = Revision {
            document,
            number: 1,
        };
        let latest = Revision {
            document,
            number: 2,
        };
        assert_eq!(
            cache.snapshot(document, original, || unreachable!()),
            Err(CacheError::ClosedDocument(document))
        );
        assert!(cache.open(document));
        cache
            .snapshot(document, latest, || "current".into())
            .unwrap();
        cache.trim_idle();
        assert!(!cache.open(document));
        assert_eq!(
            cache.snapshot(document, original, || unreachable!()),
            Err(CacheError::StaleRevision {
                document,
                current: 2,
                requested: 1,
            })
        );
        assert_eq!(
            cache
                .snapshot(document, latest, || "current".into())
                .unwrap()
                .as_str(),
            "current"
        );
    }

    #[test]
    fn t086_idle_trim_releases_derived_snapshots_but_keeps_identity_and_closed_tabs() {
        let mut cache = DocumentCache::new();
        let (a, ra) = revision(0);
        let (b, rb) = revision(0);
        cache.open(a);
        cache.open(b);
        let _sa = cache.snapshot(a, ra, || "a".repeat(1000)).unwrap();
        let _sb = cache.snapshot(b, rb, || "b".repeat(2000)).unwrap();
        cache.close(b, Some(ClosedTab::file("/tmp/b.txt")));
        assert_eq!(cache.stats().snapshots.bytes, 1000);
        assert_eq!(cache.stats().open_documents, 1);
        assert_eq!(cache.stats().closed_tabs.entries, 1);

        let freed = cache.trim_idle();
        assert_eq!(freed, 1000);
        assert_eq!(cache.stats().snapshots.bytes, 0);
        assert_eq!(cache.stats().open_documents, 1);
        assert!(cache.is_open(a));
        assert!(cache.is_closed(b));
        assert_eq!(cache.stats().closed_tabs.entries, 1);
        assert_eq!(cache.stats().idle_trims, 1);
        assert_eq!(cache.stats().bytes_released_on_idle_trim, 1000);

        // The open document can still produce a fresh snapshot after idle trim;
        // its revision check is unchanged.
        let again = cache.snapshot(a, ra, || "a".repeat(1000)).unwrap();
        assert_eq!(again.len(), 1000);
        assert_eq!(cache.stats().snapshots.bytes, 1000);

        // Trimming to a lower ceiling keeps the most recently used snapshot.
        let (c, rc) = revision(0);
        cache.open(c);
        let _sc = cache.snapshot(c, rc, || "c".repeat(500)).unwrap();
        assert_eq!(cache.stats().snapshots.bytes, 1500);
        let freed = cache.trim_snapshots_to(600);
        assert_eq!(freed, 1000);
        assert_eq!(cache.stats().snapshots.bytes, 500);
        assert!(cache.cached_snapshot(c).is_some());
        assert!(cache.cached_snapshot(a).is_none());

        // Explicit open after close clears the closed marker, while ordinary
        // closed rejections remain in place until then.
        let (d, rd) = revision(0);
        cache.open(d);
        cache.snapshot(d, rd, || "d".to_owned()).unwrap();
        cache.close(d, None);
        assert_eq!(
            cache.snapshot(d, rd, || unreachable!()),
            Err(CacheError::ClosedDocument(d))
        );
        assert!(cache.open(d));
        assert!(cache.snapshot(d, rd, || "d".to_owned()).is_ok());
    }

    #[test]
    fn t086_budgets_tighten_immediately_and_report_resource_usage() {
        let mut cache = DocumentCache::default();
        let (a, ra) = revision(0);
        let (b, rb) = revision(0);
        cache.open(a);
        cache.open(b);
        let _ = cache.snapshot(a, ra, || "a".repeat(1000)).unwrap();
        let _ = cache.snapshot(b, rb, || "b".repeat(1000)).unwrap();
        cache.close(b, Some(ClosedTab::file("/tmp/b.txt")));

        cache.set_budgets(MemoryBudgets {
            cache_bytes: 1000,
            max_snapshot_bytes: 1000,
            closed_tab_capacity: 1,
            closed_tab_bytes: 1,
            idle_rss_target_bytes: 80 * 1024 * 1024,
        });
        let stats = cache.stats();
        assert_eq!(stats.snapshots.bytes, 1000);
        assert_eq!(stats.snapshots.entries, 1);
        assert_eq!(stats.closed_tabs.entries, 0);
        assert_eq!(stats.retained_cache_bytes(), 1000);
        let report = cache.report();
        assert!(report.contains("open docs: 1"), "{report}");
        assert!(report.contains("idle target: 80 MiB"), "{report}");

        // Tightening the snapshot entry limit drops entries larger than it.
        cache.set_budgets(MemoryBudgets {
            cache_bytes: 1000,
            max_snapshot_bytes: 10,
            closed_tab_capacity: 1,
            closed_tab_bytes: 1,
            idle_rss_target_bytes: 80 * 1024 * 1024,
        });
        let stats = cache.stats();
        assert_eq!(stats.snapshots.entries, 0);
        assert_eq!(stats.snapshots.bytes, 0);
        assert_eq!(stats.retained_cache_bytes(), 0);
    }

    #[test]
    fn t086_idle_rss_comparison_and_proc_status_parser_call_out_target_misses() {
        let stats = MemoryStats {
            budgets: MemoryBudgets::default(),
            open_documents: 0,
            closed_documents: 0,
            snapshots: SnapshotCache::new(0, 0).stats(),
            closed_tabs: ClosedTabStack::new(0, 0).stats(),
            closed_releases: 0,
            bytes_released_on_close: 0,
            idle_trims: 0,
            bytes_released_on_idle_trim: 0,
        };
        assert_eq!(stats.budgets.idle_rss_target_bytes, 80 * 1024 * 1024);

        let under = stats.compare_idle_rss(60 * 1024 * 1024);
        assert!(under.meets_target);
        assert_eq!(under.headroom_bytes, i128::from(20 * 1024 * 1024));
        let under_summary = under.summary();
        assert!(under_summary.contains("within target"), "{under_summary}");

        let at_limit = stats.compare_idle_rss(80 * 1024 * 1024);
        assert!(at_limit.meets_target);
        assert_eq!(at_limit.headroom_bytes, 0);

        let over = stats.compare_idle_rss(96 * 1024 * 1024);
        assert!(!over.meets_target);
        assert_eq!(over.headroom_bytes, -i128::from(16 * 1024 * 1024));
        let over_summary = over.summary();
        assert!(over_summary.contains("MISSES target"), "{over_summary}");

        let parsed = parse_proc_status(
            "Name:\trustpad\nVmPeak:\t 200000 kB\nVmHWM:\t  96 kB\n\
             VmRSS:\t  81920 kB\nThreads:\t4\n",
        )
        .unwrap();
        assert_eq!(parsed.rss_bytes, 80 * 1024 * 1024);
        assert_eq!(parsed.hwm_bytes, 96 * 1024);
        assert!(parse_proc_status("Name:\trustpad\n").is_none());
        assert!(parse_proc_status("VmRSS:\tnot-a-number kB\n").is_none());

        let measured = stats.compare_idle(parsed);
        assert!(measured.meets_target);
        assert_eq!(measured.measured_rss_bytes, 80 * 1024 * 1024);
    }

    #[test]
    fn t086_undo_and_redo_release_old_snapshots_without_touching_undo_history() {
        let mut cache = DocumentCache::new();
        let mut document = Document::opened("undo-target.txt");
        let id = document.id();
        cache.open(id);

        // The "native" history stays outside the cache, like GtkSourceView's
        // undo stack. Only derived snapshots are replaced on revision changes.
        let mut undo_stack: Vec<String> = Vec::new();
        let mut redo_stack: Vec<String> = Vec::new();
        let mut current = "a".repeat(1000);

        let rev0 = document.revision();
        let snap0 = cache.snapshot(id, rev0, || current.clone()).unwrap();
        assert_eq!(cache.stats().snapshots.bytes, 1000);

        // Edit: one native undo unit and one advanced document revision.
        undo_stack.push(current.clone());
        current = "b".repeat(2000);
        let rev1 = document.record(rev0, Change::Edit).unwrap();
        let snap1 = cache.snapshot(id, rev1, || current.clone()).unwrap();
        assert_eq!(snap1.len(), 2000);
        assert_eq!(cache.stats().snapshots.bytes, 2000);
        assert_eq!(undo_stack.len(), 1);
        // The old externally held snapshot is still a valid immutable value.
        assert_eq!(snap0.as_str().len(), 1000);

        // Undo: native history pops back to the previous text and the cache
        // replaces the newer snapshot. Only the current revision is cached.
        redo_stack.push(current.clone());
        current = undo_stack.pop().unwrap();
        let rev2 = document.record(rev1, Change::Undo).unwrap();
        let snap2 = cache.snapshot(id, rev2, || current.clone()).unwrap();
        assert_eq!(snap2.as_str(), "a".repeat(1000));
        assert_eq!(cache.stats().snapshots.bytes, 1000);
        assert_eq!(undo_stack.len(), 0);
        assert_eq!(redo_stack.len(), 1);

        // Redo: the native redo entry is still present and applies normally.
        undo_stack.push(current.clone());
        current = redo_stack.pop().unwrap();
        let rev3 = document.record(rev2, Change::Redo).unwrap();
        let snap3 = cache.snapshot(id, rev3, || current.clone()).unwrap();
        assert_eq!(snap3.as_str(), "b".repeat(2000));
        assert_eq!(cache.stats().snapshots.bytes, 2000);
        assert_eq!(undo_stack.len(), 1);
        assert_eq!(redo_stack.len(), 0);

        // Idle cache trimming releases the derived snapshot but leaves every
        // native undo/redo entry and the current buffer text untouched.
        let freed = cache.trim_idle();
        assert_eq!(freed, 2000);
        assert_eq!(cache.stats().snapshots.bytes, 0);
        assert_eq!(current, "b".repeat(2000));
        assert_eq!(undo_stack, vec!["a".repeat(1000)]);
        assert!(redo_stack.is_empty());
        // The stale revision is still rejected by revision number rather than
        // silently reverting to an older cached copy after the trim.
        assert_eq!(
            cache.snapshot(id, rev3, || current.clone()).unwrap().len(),
            2000
        );
        assert_eq!(
            cache.snapshot(id, rev0, || unreachable!()).unwrap_err(),
            CacheError::StaleRevision {
                document: id,
                current: rev3.number,
                requested: rev0.number,
            }
        );
    }

    #[test]
    fn t086_dropping_cache_releases_owned_values_after_eviction_and_close() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct Dropped(Arc<AtomicUsize>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let drops = Arc::new(AtomicUsize::new(0));
        let mut cache = ByteLruCache::with_limits(8, 2, 8);
        cache.insert("a", Dropped(drops.clone()), 4);
        cache.insert("b", Dropped(drops.clone()), 4);
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        cache.insert("c", Dropped(drops.clone()), 4);
        assert!(drops.load(Ordering::SeqCst) >= 1);
        assert!(cache.remove(&"c").is_some());
        assert!(drops.load(Ordering::SeqCst) >= 2);
        cache.clear();
        assert!(drops.load(Ordering::SeqCst) >= 3);
        assert_eq!(cache.len(), 0);

        // A closed document's external snapshot handle stays valid until the
        // caller drops it; the cache releases its own ownership immediately.
        let mut documents = DocumentCache::new();
        let (id, rev) = revision(0);
        documents.open(id);
        let snapshot = documents
            .snapshot(id, rev, || "payload".to_owned())
            .unwrap();
        assert_eq!(snapshot.shared_strong_count(), 2);
        documents.close(id, None);
        assert_eq!(snapshot.shared_strong_count(), 1);
        assert_eq!(snapshot.as_str(), "payload");
    }

    #[test]
    fn t086_invalidate_on_edit_releases_snapshot_and_keeps_stale_revision_guard() {
        let mut cache = DocumentCache::new();
        let mut document = Document::opened("invalidate.txt");
        let id = document.id();
        cache.open(id);
        let rev0 = document.revision();
        let first = cache.snapshot(id, rev0, || "a".repeat(128)).unwrap();
        assert_eq!(cache.stats().snapshots.bytes, 128);

        let rev1 = document.record(rev0, Change::Edit).unwrap();
        let removed = cache.invalidate(id).expect("cached snapshot removed");
        assert_eq!(removed.shared_strong_count(), 2);
        drop(removed);
        assert_eq!(first.shared_strong_count(), 1);
        assert_eq!(cache.stats().snapshots.bytes, 0);
        assert!(cache.cached_snapshot(id).is_none());

        let second = cache.snapshot(id, rev1, || "b".repeat(256)).unwrap();
        assert_eq!(second.as_str(), "b".repeat(256));
        assert_eq!(cache.stats().snapshots.bytes, 256);
        assert_eq!(
            cache.snapshot(id, rev0, || unreachable!()).unwrap_err(),
            CacheError::StaleRevision {
                document: id,
                current: rev1.number,
                requested: rev0.number,
            }
        );
        assert_eq!(cache.trim_snapshots_to(0), 256);
        assert_eq!(cache.stats().snapshots.bytes, 0);
        assert_eq!(first.as_str(), "a".repeat(128));

        let bytes = SharedBytes::new(b"abc".to_vec());
        assert!(bytes == b"abc".as_slice());
        assert!(b"abc".to_vec() == bytes);
        assert_eq!(SharedText::from("value".to_owned()), "value");
    }
}
