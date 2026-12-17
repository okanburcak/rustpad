//! T058: recover dirty tabs after an interruption.
//!
//! On launch the workspace state (tab order, view state, language) and the
//! journal (confirmed dirty text revisions) are read independently and
//! joined here:
//!
//! 1. A draft belongs to the tab whose [`TabKey`] it was written for (see
//!    [`draft_id_for`]); drafts with other IDs are matched by origin path.
//!    Open and parked tabs are both considered.
//! 2. Drafts without any tab record (the state was lost, damaged or never
//!    written before the forced exit) are still offered, never hidden.
//! 3. Each draft is classified against the disk as untitled, unsaved (the
//!    original is unchanged), externally changed (the disk copy is newer or
//!    differs) or origin missing.
//!
//! The user then decides per draft:
//!
//! * [`RecoveryChoice::Restore`] opens the recovered text. For an
//!   externally changed file it opens *two* tabs: the recovered draft as a
//!   separate untitled tab and the current disk file, so neither copy is
//!   overwritten. Nothing is written to the user's file.
//! * [`RecoveryChoice::Later`] (cancel) leaves the journal untouched; the
//!   draft is offered again on the next launch.
//! * [`RecoveryChoice::Discard`] is the only path that deletes recovery
//!   content, and it must be a deliberate user action.
//!
//! Restoring does not delete the journal records either: they stay until
//! the document is saved ([`Journal::mark_saved`]) or discarded.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use rustpad_storage::StorageError;

use super::write_recovery_copy;
use crate::journal::{
    BaseFingerprint, DraftId, DraftMeta, DraftSnapshot, Journal, JournalError, JournalRevision,
    Recovery, SnapshotRequest, UnrecoverableDraft,
};
use crate::state::{file_title, LegacyDraft, TabKey, TabState, WorkspaceState};

/// Upper 64 bits of draft IDs derived from tab keys ("rustpadt").
const TAB_NAMESPACE: u128 = 0x7275_7374_7061_6474;

/// The journal draft ID used for the tab with `key`. Using this mapping
/// lets the launch join find a tab's draft without any extra index.
pub fn draft_id_for(key: TabKey) -> DraftId {
    DraftId((TAB_NAMESPACE << 64) | u128::from(key.0))
}

/// The tab key a draft ID was derived from, if it was derived from one.
pub fn tab_key_of(id: DraftId) -> Option<TabKey> {
    (id.0 >> 64 == TAB_NAMESPACE).then_some(TabKey(id.0 as u64))
}

// ---------------------------------------------------------------------------
// Classification
// ---------------------------------------------------------------------------

/// The original file compared with the fingerprint recorded in the draft.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiskState {
    /// Same size and modification time as when the draft's base was loaded.
    Unchanged,
    /// The file exists but differs, or no base was recorded to compare with.
    Changed,
    Missing,
    /// Not a regular file or could not be checked.
    Unavailable(String),
}

/// Compare `path` with the recorded `base`. An unknown base counts as
/// changed so that the disk copy is never assumed to be the draft's base.
pub fn check_disk(path: &Path, base: Option<BaseFingerprint>) -> DiskState {
    match fs::metadata(path) {
        Ok(meta) if !meta.is_file() => {
            DiskState::Unavailable("the path is no longer a regular file".to_owned())
        }
        Ok(_) => match (base, BaseFingerprint::of(path)) {
            (_, Err(error)) => DiskState::Unavailable(error.to_string()),
            (Some(base), Ok(now)) if base == now => DiskState::Unchanged,
            _ => DiskState::Changed,
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => DiskState::Missing,
        // ENOTDIR: a path component is no longer a directory.
        Err(error) if error.raw_os_error() == Some(20) => DiskState::Missing,
        Err(error) => DiskState::Unavailable(error.to_string()),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecoveryKind {
    /// A buffer that never had a file.
    Untitled,
    /// Unsaved edits of a file that is unchanged on disk.
    Unsaved,
    /// The file on disk changed after the draft's base was loaded. Both the
    /// disk copy and the recovery copy are kept.
    ExternallyChanged,
    /// The original is gone or unreadable; the draft is the only copy.
    OriginMissing { reason: String },
}

/// One draft offered for recovery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveryCandidate {
    pub draft: DraftId,
    /// Tab and view state to restore with, clamped to the recovered text.
    pub tab: TabState,
    /// Whether `tab` came from the saved workspace (otherwise synthesized).
    pub from_session: bool,
    /// Newest confirmed revision.
    pub snapshot: DraftSnapshot,
    /// Older revisions still on disk, oldest first.
    pub history: Vec<JournalRevision>,
    /// Damaged records preserved as `*.corrupt`.
    pub quarantined: Vec<PathBuf>,
    pub kind: RecoveryKind,
}

impl RecoveryCandidate {
    pub fn origin(&self) -> Option<&Path> {
        // After a restored tab followed a moved file this is the current
        // path; otherwise it is the draft's recorded origin.
        self.tab
            .path
            .as_deref()
            .or(self.snapshot.meta.origin.as_deref())
    }

    pub fn text(&self) -> &str {
        &self.snapshot.text
    }

    /// One line for the recovery prompt.
    pub fn describe(&self) -> String {
        let name = self
            .origin()
            .map_or_else(|| self.tab.title.clone(), |p| p.display().to_string());
        match &self.kind {
            RecoveryKind::Untitled => format!("{name}: unsaved new document"),
            RecoveryKind::Unsaved => format!("{name}: unsaved changes"),
            RecoveryKind::ExternallyChanged => format!(
                "{name}: unsaved changes, and the file was changed by another program; \
                 both versions will be kept"
            ),
            RecoveryKind::OriginMissing { reason } => {
                format!("{name}: unsaved changes ({reason}); the recovered copy is the only one")
            }
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecoveryOffer {
    /// Saved tab order first, then drafts without a tab record (oldest first).
    pub candidates: Vec<RecoveryCandidate>,
    /// Drafts whose records are all damaged; the files are kept.
    pub unrecoverable: Vec<UnrecoverableDraft>,
    pub notices: Vec<String>,
}

impl RecoveryOffer {
    pub fn is_empty(&self) -> bool {
        self.candidates.is_empty() && self.unrecoverable.is_empty()
    }

    pub fn candidate(&self, draft: DraftId) -> Option<&RecoveryCandidate> {
        self.candidates.iter().find(|c| c.draft == draft)
    }

    /// Whether `tab` has recovery content; suitable for
    /// [`crate::state::plan_restore`]'s `has_recovery`.
    pub fn has_recovery_for(&self, tab: &TabState) -> bool {
        self.candidates
            .iter()
            .any(|c| c.from_session && c.tab.key == tab.key)
    }

    /// Lines for the recovery prompt.
    pub fn summary(&self) -> Vec<String> {
        let mut lines: Vec<String> = self.candidates.iter().map(|c| c.describe()).collect();
        for draft in &self.unrecoverable {
            lines.push(format!(
                "A damaged recovery record could not be read and was kept: {}",
                draft
                    .files
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        lines
    }
}

/// Join the saved workspace with the journal's recovered drafts.
pub fn join(state: &WorkspaceState, recovery: &Recovery) -> RecoveryOffer {
    let tabs: Vec<&TabState> = state
        .tabs
        .iter()
        .chain(state.parked.iter().map(|p| &p.tab))
        .collect();

    // Pass 1: by derived key. Pass 2: by origin path for the rest.
    let mut owner: Vec<Option<usize>> = vec![None; recovery.drafts.len()];
    let mut claimed: HashSet<usize> = HashSet::new();
    for (i, draft) in recovery.drafts.iter().enumerate() {
        if let Some(key) = tab_key_of(draft.snapshot.id) {
            if let Some(pos) = tabs.iter().position(|t| t.key == key) {
                if claimed.insert(pos) {
                    owner[i] = Some(pos);
                }
            }
        }
    }
    for (i, draft) in recovery.drafts.iter().enumerate() {
        if owner[i].is_some() {
            continue;
        }
        let Some(origin) = draft.snapshot.meta.origin.as_ref() else {
            continue;
        };
        let pos = tabs.iter().enumerate().position(|(pos, t)| {
            !claimed.contains(&pos)
                && t.path.as_ref() == Some(origin)
                // A tab that has its own derived draft keeps it.
                && !recovery
                    .drafts
                    .iter()
                    .any(|d| tab_key_of(d.snapshot.id) == Some(t.key))
        });
        if let Some(pos) = pos {
            claimed.insert(pos);
            owner[i] = Some(pos);
        }
    }

    // Keys for synthesized tabs must not collide with saved ones.
    let mut used: HashSet<TabKey> = tabs.iter().map(|t| t.key).collect();
    let mut next_key = state.fresh_key().0;
    let mut notices = Vec::new();
    let mut ordered: Vec<(usize, RecoveryCandidate)> = Vec::new();
    for (i, draft) in recovery.drafts.iter().enumerate() {
        let snapshot = &draft.snapshot;
        let meta = &snapshot.meta;
        let (mut tab, from_session) = match owner[i] {
            Some(pos) => (tabs[pos].clone(), true),
            None => {
                let key = match tab_key_of(snapshot.id) {
                    Some(key) if !used.contains(&key) => key,
                    _ => loop {
                        let key = TabKey(next_key);
                        next_key = next_key.checked_add(1).unwrap_or(1);
                        if !used.contains(&key) {
                            break key;
                        }
                    },
                };
                used.insert(key);
                (synthesize_tab(key, meta), false)
            }
        };
        // The draft's own origin is authoritative for where its text belongs,
        // except when the saved tab followed a moved file: the original path
        // is gone while the tab's current path holds the same file. In that
        // case classify the draft against the current path so the moved disk
        // copy stays linked to the recovered text.
        let mut effective_path = meta.origin.clone();
        if let (Some(origin), Some(tab_path)) = (meta.origin.as_deref(), tab.path.as_deref()) {
            if tab_path != origin
                && matches!(check_disk(origin, meta.base), DiskState::Missing)
                && !matches!(
                    check_disk(tab_path, meta.base),
                    DiskState::Missing | DiskState::Unavailable(_)
                )
            {
                effective_path = Some(tab_path.to_path_buf());
            }
        }
        if tab.path != effective_path {
            tab.path = effective_path.clone();
            tab.title = effective_path
                .as_deref()
                .map_or_else(|| meta.title.clone(), file_title);
            tab.stamp = None;
        } else if let (Some(origin), Some(path)) =
            (meta.origin.as_deref(), effective_path.as_deref())
        {
            if path != origin && tab.title == file_title(origin) {
                tab.title = file_title(path);
            }
        }
        if tab.title.is_empty() {
            tab.title = "Untitled".to_owned();
        }
        tab.clamp_to(&snapshot.text);

        let kind = match effective_path.as_deref() {
            None => RecoveryKind::Untitled,
            Some(path) => match check_disk(path, meta.base) {
                DiskState::Unchanged => RecoveryKind::Unsaved,
                DiskState::Changed => RecoveryKind::ExternallyChanged,
                DiskState::Missing => RecoveryKind::OriginMissing {
                    reason: "the file was not found".to_owned(),
                },
                DiskState::Unavailable(reason) => RecoveryKind::OriginMissing { reason },
            },
        };
        if !draft.quarantined.is_empty() {
            notices.push(format!(
                "Some recovery records of \"{}\" were damaged; the newest readable version \
                 is offered and the damaged records were kept.",
                tab.title
            ));
        }
        let candidate = RecoveryCandidate {
            draft: snapshot.id,
            tab,
            from_session,
            snapshot: snapshot.clone(),
            history: draft.history.clone(),
            quarantined: draft.quarantined.clone(),
            kind,
        };
        if candidate.kind == RecoveryKind::ExternallyChanged {
            notices.push(format!(
                "{} changed on disk after its unsaved edits were recorded. The disk \
                 version is kept unchanged and the recovered edits open in a separate tab.",
                candidate.origin().map(Path::display).unwrap()
            ));
        }
        let order = owner[i].unwrap_or(tabs.len() + i);
        ordered.push((order, candidate));
    }
    ordered.sort_by_key(|(order, _)| *order);
    if !recovery.unrecoverable.is_empty() {
        notices.push(format!(
            "{} recovery record(s) could not be read; the files were kept in the profile.",
            recovery.unrecoverable.len()
        ));
    }
    RecoveryOffer {
        candidates: ordered.into_iter().map(|(_, c)| c).collect(),
        unrecoverable: recovery.unrecoverable.clone(),
        notices,
    }
}

fn synthesize_tab(key: TabKey, meta: &DraftMeta) -> TabState {
    match &meta.origin {
        Some(path) => TabState::file(key, path),
        None => TabState::untitled(key, meta.title.clone()),
    }
}

/// Read the journal and join it with `state` in one step.
pub fn offer(journal: &Journal, state: &WorkspaceState) -> Result<RecoveryOffer, JournalError> {
    Ok(join(state, &journal.recover()?))
}

// ---------------------------------------------------------------------------
// v0.1 upgrade
// ---------------------------------------------------------------------------

/// Move drafts carried by a v0.1 session into the journal so they get the
/// same protection as new drafts. A draft is only imported when its tab has
/// no journal records yet, so importing again on a later launch is a no-op.
/// A file draft whose saved original bytes no longer match the disk gets no
/// base fingerprint, so it is offered as externally changed.
pub fn import_legacy(
    journal: &Journal,
    drafts: &[LegacyDraft],
) -> Result<Vec<DraftId>, JournalError> {
    let mut imported = Vec::new();
    for legacy in drafts {
        let Some(text) = legacy.draft.as_deref() else {
            continue;
        };
        let id = draft_id_for(legacy.key);
        if !journal.history(id)?.is_empty() {
            continue;
        }
        let meta = match &legacy.path {
            None => DraftMeta::untitled(legacy.title.clone()),
            Some(path) => {
                let same = match (&legacy.original_bytes, fs::read(path)) {
                    (Some(original), Ok(current)) => *original == current,
                    _ => false,
                };
                DraftMeta {
                    origin: Some(path.clone()),
                    title: legacy.title.clone(),
                    encoding: None,
                    base: if same {
                        BaseFingerprint::of(path).ok()
                    } else {
                        None
                    },
                    disk_encoding: None,
                }
            }
        };
        let outcome = journal.snapshot(SnapshotRequest {
            id,
            source_revision: 0,
            meta: &meta,
            text,
        })?;
        if outcome.confirmed_revision().is_some() {
            imported.push(id);
        }
    }
    Ok(imported)
}

// ---------------------------------------------------------------------------
// Decisions
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryChoice {
    Restore,
    /// Cancel: decide on a later launch. Nothing is changed.
    Later,
    /// Deliberately throw the recovery content away.
    Discard,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TabContent {
    /// Recovered text; the tab opens dirty.
    Recovered(String),
    /// Load the current file from disk; the tab opens clean.
    LoadFromDisk,
}

/// A tab the window should open after a restore.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveredTab {
    /// `tab.path` is where Save writes; `None` means Save asks for a name.
    pub tab: TabState,
    pub content: TabContent,
    /// Journal draft to keep snapshotting into; `None` for clean tabs.
    pub draft: Option<DraftId>,
    /// File the recovered text came from, suggested for Save As.
    pub origin_hint: Option<PathBuf>,
    /// Encoding label recorded with the recovered snapshot, when it was
    /// known. Reopening an encoded document must not silently convert it to
    /// UTF-8.
    pub encoding: Option<String>,
    /// Encoding label the origin file's bytes were decoded with when the
    /// snapshot was taken. Differs from `encoding` while an unsaved "Save
    /// with Encoding" conversion is pending; disk reads use this codec.
    pub disk_encoding: Option<String>,
    /// Base fingerprint for the pre-save check of `tab.path`.
    pub base: Option<BaseFingerprint>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChoiceOutcome {
    Restored(Vec<RecoveredTab>),
    Kept,
    Discarded,
}

/// Tabs to open for `candidate`. `fresh_key` supplies unused tab keys for
/// extra tabs (the disk copy of an externally changed file).
pub fn restore_tabs(
    candidate: &RecoveryCandidate,
    fresh_key: &mut dyn FnMut() -> TabKey,
) -> Vec<RecoveredTab> {
    let text = candidate.snapshot.text.clone();
    // Use the effective path the candidate was classified against (which
    // follows a moved file), falling back to the recorded draft origin.
    let origin = candidate
        .tab
        .path
        .clone()
        .or_else(|| candidate.snapshot.meta.origin.clone());
    let encoding = candidate.snapshot.meta.encoding.clone();
    // Records written before the disk codec was journaled only know the save
    // encoding, which then also was the disk encoding unless a conversion
    // was pending.
    let disk_encoding = candidate
        .snapshot
        .meta
        .disk_encoding
        .clone()
        .or_else(|| encoding.clone());
    let title = candidate.tab.title.clone();
    match &candidate.kind {
        RecoveryKind::Untitled => vec![RecoveredTab {
            tab: candidate.tab.clone(),
            content: TabContent::Recovered(text),
            draft: Some(candidate.draft),
            origin_hint: None,
            encoding,
            disk_encoding: None,
            base: None,
        }],
        RecoveryKind::Unsaved => vec![RecoveredTab {
            tab: candidate.tab.clone(),
            content: TabContent::Recovered(text),
            draft: Some(candidate.draft),
            origin_hint: origin,
            encoding,
            disk_encoding,
            base: candidate.snapshot.meta.base,
        }],
        RecoveryKind::ExternallyChanged => {
            let path = origin.clone().expect("changed drafts have an origin");
            let mut recovered = candidate.tab.clone();
            recovered.path = None;
            recovered.stamp = None;
            recovered.title = format!("{title} (recovered draft)");
            let mut disk = TabState::file(fresh_key(), &path);
            // The disk copy is read with the codec its bytes were decoded
            // with, never with the draft's pending save conversion.
            disk.encoding = disk_encoding.clone();
            disk.language = candidate.tab.language.clone();
            disk.primary = candidate.tab.primary.clone();
            vec![
                RecoveredTab {
                    tab: recovered,
                    content: TabContent::Recovered(text),
                    draft: Some(candidate.draft),
                    origin_hint: Some(path),
                    encoding,
                    disk_encoding: disk_encoding.clone(),
                    base: None,
                },
                RecoveredTab {
                    tab: disk,
                    content: TabContent::LoadFromDisk,
                    draft: None,
                    origin_hint: None,
                    encoding: None,
                    disk_encoding,
                    base: None,
                },
            ]
        }
        RecoveryKind::OriginMissing { .. } => {
            let mut recovered = candidate.tab.clone();
            recovered.path = None;
            recovered.stamp = None;
            recovered.title = format!("{title} (recovered)");
            vec![RecoveredTab {
                tab: recovered,
                content: TabContent::Recovered(text),
                draft: Some(candidate.draft),
                origin_hint: origin,
                encoding,
                disk_encoding,
                base: None,
            }]
        }
    }
}

/// Carry out the user's decision. Only [`RecoveryChoice::Discard`] touches
/// the journal; restoring keeps the records until the document is saved.
pub fn apply_choice(
    journal: &Journal,
    candidate: &RecoveryCandidate,
    choice: RecoveryChoice,
    fresh_key: &mut dyn FnMut() -> TabKey,
) -> Result<ChoiceOutcome, JournalError> {
    match choice {
        RecoveryChoice::Restore => Ok(ChoiceOutcome::Restored(restore_tabs(candidate, fresh_key))),
        RecoveryChoice::Later => Ok(ChoiceOutcome::Kept),
        RecoveryChoice::Discard => {
            journal.discard(candidate.draft)?;
            Ok(ChoiceOutcome::Discarded)
        }
    }
}

/// A key source that never repeats keys of `state` or of recovered tabs.
pub fn key_source(state: &WorkspaceState, offer: &RecoveryOffer) -> impl FnMut() -> TabKey {
    let used: HashSet<TabKey> = state
        .tabs
        .iter()
        .chain(state.parked.iter().map(|p| &p.tab))
        .chain(offer.candidates.iter().map(|c| &c.tab))
        .map(|t| t.key)
        .collect();
    let mut next = used
        .iter()
        .map(|k| k.0)
        .max()
        .map_or(1, |k| k.checked_add(1).unwrap_or(1));
    move || loop {
        let key = TabKey(next);
        next = next.checked_add(1).unwrap_or(1);
        if !used.contains(&key) {
            return key;
        }
    }
}

// ---------------------------------------------------------------------------
// Conflict copies
// ---------------------------------------------------------------------------

/// A path in `dir` that does not exist yet for a copy of the recovered
/// text, such as `notes.recovered-3.txt`. Never the original file.
pub fn conflict_copy_path(snapshot: &DraftSnapshot, dir: &Path) -> PathBuf {
    let (stem, ext) = match snapshot.meta.origin.as_deref() {
        Some(origin) => (
            origin
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "recovered".to_owned()),
            origin
                .extension()
                .map(|e| format!(".{}", e.to_string_lossy())),
        ),
        None => (snapshot.meta.title.clone(), Some(".txt".to_owned())),
    };
    let stem: String = stem
        .chars()
        .map(|c| if c == '/' || c == '\0' { '_' } else { c })
        .collect();
    let stem = if stem.is_empty() || stem == "." || stem == ".." {
        "recovered".to_owned()
    } else {
        stem
    };
    let ext = ext.unwrap_or_default();
    let base = format!("{stem}.recovered-{}", snapshot.revision.0);
    let origin = snapshot.meta.origin.as_deref();
    let mut n = 1u32;
    loop {
        let name = if n == 1 {
            format!("{base}{ext}")
        } else {
            format!("{base}-{n}{ext}")
        };
        let candidate = dir.join(name);
        let taken = fs::symlink_metadata(&candidate).is_ok() || Some(candidate.as_path()) == origin;
        if !taken {
            return candidate;
        }
        n = n.saturating_add(1);
    }
}

/// Write the recovered text (UTF-8) next to the conflicting file, or into
/// `dir`, without touching the original or any existing file. The journal
/// copy is kept as well.
pub fn export_conflict_copy(snapshot: &DraftSnapshot, dir: &Path) -> Result<PathBuf, StorageError> {
    let target = conflict_copy_path(snapshot, dir);
    write_recovery_copy(&target, snapshot.text.as_bytes())?;
    Ok(target)
}

#[cfg(test)]
mod tests;
