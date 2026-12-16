//! Private, atomic storage of workspace snapshots.
//!
//! Files below the profile directory (mode 0700, files 0600):
//!
//! * `workspace.state`: the current snapshot.
//! * `workspace.state.prev`: the previous complete snapshot, replaced only
//!   by a verified current snapshot.
//! * `workspace.corrupt-<n>`: damaged current snapshots, archived before
//!   they are replaced. At most [`MAX_CORRUPT_ARCHIVES`] are kept.
//! * `session.v0` / `session.v1`: v0.1 sessions. Read on upgrade and never
//!   modified or deleted here.
//!
//! Loading never fails: problems become user-visible notices. A damaged
//! current snapshot is salvaged record by record and completed with tabs
//! from the previous snapshot, so a tab survives if either copy holds it.
//!
//! The single-writer profile lease is held by the caller (wiring); this
//! store additionally serialises its own writers.

use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use super::codec::{decode, encode, Decoded, LegacyDraft};
use super::{TabState, WorkspaceState};

pub const STATE_FILE: &str = "workspace.state";
pub const PREVIOUS_FILE: &str = "workspace.state.prev";
pub const LEGACY_FILES: [&str; 2] = ["session.v0", "session.v1"];
pub const CORRUPT_PREFIX: &str = "workspace.corrupt-";
pub const MAX_CORRUPT_ARCHIVES: usize = 8;
const MAX_STATE_BYTES: u64 = 16 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadSource {
    /// Nothing was saved before.
    Fresh,
    Current,
    /// The current snapshot was unusable; the previous one was used.
    Previous,
    /// The current snapshot was damaged; its readable records were kept and
    /// completed from the previous snapshot.
    Salvaged,
    /// Upgraded from a v0.1 session.
    Legacy,
}

#[derive(Clone, Debug)]
pub struct LoadOutcome {
    pub state: WorkspaceState,
    pub source: LoadSource,
    /// Messages to show the user. Empty for a clean load.
    pub notices: Vec<String>,
    /// Drafts from a v0.1 session, to be handed to recovery.
    pub legacy_drafts: Vec<LegacyDraft>,
}

pub struct StateStore {
    root: PathBuf,
    writers: Mutex<()>,
}

impl StateStore {
    /// Create or open the private profile directory.
    pub fn open(root: &Path) -> io::Result<Self> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(root)?;
        let meta = fs::symlink_metadata(root)?;
        if !meta.is_dir() {
            return Err(io::Error::other(
                "the session directory is not a real directory",
            ));
        }
        if meta.mode() & 0o777 != 0o700 {
            fs::set_permissions(root, Permissions::from_mode(0o700))?;
        }
        Ok(Self {
            root: root.to_path_buf(),
            writers: Mutex::new(()),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn load(&self) -> LoadOutcome {
        let mut notices = Vec::new();
        let current_exists = self.root.join(STATE_FILE).exists();
        let current = self.read_decoded(STATE_FILE, &mut notices);

        if let Some(current) = current {
            if current.complete {
                notices.extend(current.issues);
                return outcome(current.state, LoadSource::Current, notices, Vec::new());
            }
            notices.push(format!(
                "The saved workspace was damaged; its readable tabs were kept. {}",
                summarize(&current.issues)
            ));
            let mut state = current.state;
            if let Some(previous) = self.read_decoded(PREVIOUS_FILE, &mut notices) {
                let added = merge_missing(
                    &mut state,
                    &previous.state,
                    current.has_layout,
                    current.has_active,
                );
                if added > 0 {
                    notices.push(format!(
                        "Recovered {added} tab(s) from the previous workspace snapshot."
                    ));
                }
            }
            notices.push("The damaged snapshot will be archived before it is replaced.".to_owned());
            return outcome(state, LoadSource::Salvaged, notices, Vec::new());
        }

        if let Some(previous) = self.read_decoded(PREVIOUS_FILE, &mut notices) {
            if current_exists {
                notices.push(
                    "Restored the previous workspace snapshot; the damaged one will be archived."
                        .to_owned(),
                );
            } else {
                notices.push(
                    "No current workspace snapshot was found; restored the previous one."
                        .to_owned(),
                );
            }
            if !previous.complete {
                notices.push(format!(
                    "The previous snapshot was also damaged. {}",
                    summarize(&previous.issues)
                ));
            }
            return outcome(previous.state, LoadSource::Previous, notices, Vec::new());
        }

        let mut legacy: Option<Decoded> = None;
        for name in LEGACY_FILES {
            let Some(found) = self.read_decoded(name, &mut notices) else {
                continue;
            };
            match legacy.as_mut() {
                None => legacy = Some(found),
                Some(first) => {
                    // The newer session was damaged; complete it from the backup.
                    let added = merge_missing(
                        &mut first.state,
                        &found.state,
                        first.has_layout,
                        first.has_active,
                    );
                    for draft in found.legacy_drafts {
                        let known = first.legacy_drafts.iter().any(|d| {
                            d.path.is_some() && d.path == draft.path
                                || d.path.is_none()
                                    && draft.path.is_none()
                                    && d.draft == draft.draft
                        });
                        if !known {
                            first.legacy_drafts.push(draft);
                        }
                    }
                    if added > 0 {
                        notices.push(format!(
                            "Recovered {added} tab(s) from the older session backup."
                        ));
                    }
                }
            }
            if legacy.as_ref().is_some_and(|d| d.complete) {
                break;
            }
        }
        if let Some(legacy) = legacy {
            notices.push(
                "Upgraded the session from an earlier RustPad version; the old session file was kept."
                    .to_owned(),
            );
            if !legacy.complete {
                notices.push(summarize(&legacy.issues));
            }
            return outcome(
                legacy.state,
                LoadSource::Legacy,
                notices,
                legacy.legacy_drafts,
            );
        }

        outcome(
            WorkspaceState::default(),
            LoadSource::Fresh,
            notices,
            Vec::new(),
        )
    }

    fn read_decoded(&self, name: &str, notices: &mut Vec<String>) -> Option<Decoded> {
        match read_file(&self.root.join(name)) {
            Ok(None) => None,
            Ok(Some(bytes)) => match decode(&bytes) {
                Ok(decoded) => Some(decoded),
                Err(error) => {
                    notices.push(format!("The snapshot {name} could not be used: {error}."));
                    None
                }
            },
            Err(error) => {
                notices.push(format!("The snapshot {name} could not be read: {error}."));
                None
            }
        }
    }

    /// Atomically replace the current snapshot. A verified current snapshot
    /// becomes the previous one; a damaged one is archived first.
    pub fn save(&self, state: &WorkspaceState) -> io::Result<()> {
        let _guard = self.writers.lock().unwrap_or_else(|e| e.into_inner());
        let data = encode(state);
        let current = self.root.join(STATE_FILE);
        match read_file(&current) {
            Ok(Some(existing)) => {
                if existing == data {
                    return Ok(());
                }
                if decode(&existing).is_ok_and(|d| d.complete) {
                    write_atomic(&self.root.join(PREVIOUS_FILE), &existing)?;
                } else {
                    self.archive_bytes(&existing)?;
                }
            }
            Ok(None) => {}
            Err(error) if error.kind() == io::ErrorKind::FileTooLarge => {
                let index = self.next_archive_index()?;
                fs::rename(&current, self.root.join(format!("{CORRUPT_PREFIX}{index}")))?;
                self.prune_archives()?;
            }
            Err(error) => return Err(error),
        }
        write_atomic(&current, &data)
    }

    /// Paths of archived damaged snapshots, oldest first.
    pub fn corrupt_archives(&self) -> io::Result<Vec<PathBuf>> {
        Ok(self
            .archive_indices()?
            .into_iter()
            .map(|i| self.root.join(format!("{CORRUPT_PREFIX}{i}")))
            .collect())
    }

    fn archive_indices(&self) -> io::Result<Vec<u64>> {
        let mut indices: Vec<u64> = fs::read_dir(&self.root)?
            .filter_map(Result::ok)
            .filter_map(|entry| {
                entry
                    .file_name()
                    .to_str()?
                    .strip_prefix(CORRUPT_PREFIX)?
                    .parse()
                    .ok()
            })
            .collect();
        indices.sort_unstable();
        Ok(indices)
    }

    fn next_archive_index(&self) -> io::Result<u64> {
        Ok(self.archive_indices()?.last().map_or(0, |i| i + 1))
    }

    fn archive_bytes(&self, bytes: &[u8]) -> io::Result<()> {
        for path in self.corrupt_archives()? {
            if read_file(&path).ok().flatten().as_deref() == Some(bytes) {
                return Ok(());
            }
        }
        let index = self.next_archive_index()?;
        write_atomic(&self.root.join(format!("{CORRUPT_PREFIX}{index}")), bytes)?;
        self.prune_archives()
    }

    fn prune_archives(&self) -> io::Result<()> {
        let archives = self.corrupt_archives()?;
        if archives.len() > MAX_CORRUPT_ARCHIVES {
            for path in &archives[..archives.len() - MAX_CORRUPT_ARCHIVES] {
                fs::remove_file(path)?;
            }
        }
        Ok(())
    }
}

fn outcome(
    mut state: WorkspaceState,
    source: LoadSource,
    mut notices: Vec<String>,
    legacy_drafts: Vec<LegacyDraft>,
) -> LoadOutcome {
    notices.extend(state.normalize());
    LoadOutcome {
        state,
        source,
        notices,
        legacy_drafts,
    }
}

fn summarize(issues: &[String]) -> String {
    const SHOWN: usize = 4;
    let mut text = issues
        .iter()
        .take(SHOWN)
        .cloned()
        .collect::<Vec<_>>()
        .join(" ");
    if issues.len() > SHOWN {
        text.push_str(&format!(" ({} more problem(s).)", issues.len() - SHOWN));
    }
    text
}

fn same_tab(a: &TabState, b: &TabState) -> bool {
    a.key == b.key || (a.path.is_some() && a.path == b.path)
}

/// Insert tabs of `source` that `target` lacks, keeping `source`'s relative
/// order. Returns the number of tabs added (open and parked).
pub(crate) fn merge_missing(
    target: &mut WorkspaceState,
    source: &WorkspaceState,
    target_has_layout: bool,
    target_has_active: bool,
) -> usize {
    let mut added = 0;
    let known = |target: &WorkspaceState, tab: &TabState| {
        target.tabs.iter().any(|t| same_tab(t, tab))
            || target.parked.iter().any(|p| same_tab(&p.tab, tab))
    };
    // Position just after the last source tab already present in target.
    let mut insert_at = 0;
    for tab in &source.tabs {
        if let Some(pos) = target.tabs.iter().position(|t| same_tab(t, tab)) {
            insert_at = pos + 1;
        } else if !known(target, tab) {
            let mut tab = tab.clone();
            if target
                .tabs
                .iter()
                .chain(target.parked.iter().map(|p| &p.tab))
                .any(|t| t.key == tab.key)
            {
                tab.key = target.fresh_key();
            }
            target.tabs.insert(insert_at, tab);
            insert_at += 1;
            added += 1;
        }
    }
    for parked in &source.parked {
        if !known(target, &parked.tab) {
            let mut parked = parked.clone();
            if target
                .tabs
                .iter()
                .chain(target.parked.iter().map(|p| &p.tab))
                .any(|t| t.key == parked.tab.key)
            {
                parked.tab.key = target.fresh_key();
            }
            target.parked.push(parked);
            added += 1;
        }
    }
    if !target_has_layout {
        target.layout = source.layout.clone();
    }
    if !target_has_active {
        target.active = source.active.filter(|key| target.tab(*key).is_some());
    }
    added
}

fn regular_file(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(true),
        Ok(_) => Err(io::Error::other("the session entry is not a regular file")),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

fn read_file(path: &Path) -> io::Result<Option<Vec<u8>>> {
    if !regular_file(path)? {
        return Ok(None);
    }
    if fs::metadata(path)?.len() > MAX_STATE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            "the snapshot is larger than 16 MiB",
        ));
    }
    fs::read(path).map(Some)
}

fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    let root = path
        .parent()
        .ok_or_else(|| io::Error::other("the snapshot path has no directory"))?;
    let (temporary, mut file) = loop {
        let number = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let name = root.join(format!(".workspace-{}-{number}.tmp", std::process::id()));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&name)
        {
            Ok(file) => break (name, file),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    };
    let result = file.write_all(data).and_then(|()| file.sync_all());
    drop(file);
    if let Err(error) = result.and_then(|()| fs::rename(&temporary, path)) {
        let _ = fs::remove_file(temporary);
        return Err(error);
    }
    File::open(root)?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::codec::legacy_writer::{self, OldTab};
    use crate::state::test_support::Scratch;
    use crate::state::{LanguageChoice, TabKey, ViewState};

    fn state(paths: &[&str]) -> WorkspaceState {
        let mut state = WorkspaceState::default();
        for (i, path) in paths.iter().enumerate() {
            let mut tab = TabState::file(TabKey(i as u64 + 1), *path);
            tab.primary = ViewState::at(i * 10);
            state.tabs.push(tab);
        }
        state.normalize();
        state
    }

    fn paths(state: &WorkspaceState) -> Vec<String> {
        state
            .tabs
            .iter()
            .map(|t| t.path.as_ref().unwrap().display().to_string())
            .collect()
    }

    #[test]
    fn t052_store_is_private_atomic_and_keeps_previous_snapshot() {
        let scratch = Scratch::new("store");
        let root = scratch.path().join("profile");
        let store = StateStore::open(&root).unwrap();
        let fresh = store.load();
        assert_eq!(fresh.source, LoadSource::Fresh);
        assert!(fresh.notices.is_empty());

        let first = state(&["/a", "/b"]);
        let second = state(&["/a", "/b", "/c"]);
        store.save(&first).unwrap();
        assert!(!root.join(PREVIOUS_FILE).exists());
        store.save(&first).unwrap();
        assert!(
            !root.join(PREVIOUS_FILE).exists(),
            "unchanged save is skipped"
        );
        store.save(&second).unwrap();
        let loaded = store.load();
        assert_eq!(loaded.source, LoadSource::Current);
        assert_eq!(loaded.state, second);
        assert!(loaded.notices.is_empty(), "{:?}", loaded.notices);
        assert_eq!(fs::read(root.join(PREVIOUS_FILE)).unwrap(), encode(&first));

        assert_eq!(fs::metadata(&root).unwrap().mode() & 0o777, 0o700);
        for name in [STATE_FILE, PREVIOUS_FILE] {
            assert_eq!(fs::metadata(root.join(name)).unwrap().mode() & 0o777, 0o600);
        }
        let leftovers: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn t052_damaged_current_is_salvaged_merged_and_archived_on_save() {
        let scratch = Scratch::new("salvage");
        let store = StateStore::open(scratch.path()).unwrap();
        let older = state(&["/a", "/b", "/c", "/d"]);
        store.save(&older).unwrap();
        let mut newer = state(&["/a", "/b", "/c", "/d"]);
        newer.tabs.remove(1); // "/b" was closed after the older snapshot.
        newer.tabs.push(TabState::file(TabKey(9), "/e"));
        newer.tabs[0].language = LanguageChoice::Plain;
        newer.active = Some(TabKey(9));
        store.save(&newer).unwrap();

        // Simulate a torn write: cut the current snapshot inside "/c".
        let bytes = fs::read(scratch.path().join(STATE_FILE)).unwrap();
        let cut = bytes.windows(6).position(|w| w == b"path=/").unwrap();
        let cut = cut
            + bytes[cut + 1..]
                .windows(6)
                .position(|w| w == b"path=/")
                .unwrap()
            + 1;
        let torn = bytes[..cut + 3].to_vec();
        fs::write(scratch.path().join(STATE_FILE), &torn).unwrap();

        let loaded = store.load();
        assert_eq!(loaded.source, LoadSource::Salvaged);
        // "/a" (with its newer language) survives from the torn copy; the
        // previous snapshot supplies the rest in its order. "/e" was only in
        // the torn tail, which is reported rather than guessed.
        assert_eq!(paths(&loaded.state), vec!["/a", "/b", "/c", "/d"]);
        assert_eq!(loaded.state.tabs[0].language, LanguageChoice::Plain);
        assert!(loaded.notices.iter().any(|n| n.contains("damaged")));
        assert!(loaded
            .notices
            .iter()
            .any(|n| n.contains("Recovered 3 tab(s)")));

        store.save(&loaded.state).unwrap();
        let archives = store.corrupt_archives().unwrap();
        assert_eq!(archives.len(), 1);
        assert_eq!(fs::read(&archives[0]).unwrap(), torn);
        // The verified previous snapshot was not replaced by damaged bytes.
        assert_eq!(
            fs::read(scratch.path().join(PREVIOUS_FILE)).unwrap(),
            encode(&older)
        );
        assert_eq!(store.load().source, LoadSource::Current);
    }

    #[test]
    fn t052_unrecognisable_current_falls_back_to_previous() {
        let scratch = Scratch::new("fallback");
        let store = StateStore::open(scratch.path()).unwrap();
        let older = state(&["/a", "/b"]);
        store.save(&older).unwrap();
        store.save(&state(&["/x"])).unwrap();
        fs::write(scratch.path().join(STATE_FILE), b"\x00\x01garbage").unwrap();
        let loaded = store.load();
        assert_eq!(loaded.source, LoadSource::Previous);
        assert_eq!(loaded.state, older);
        assert!(loaded
            .notices
            .iter()
            .any(|n| n.contains("could not be used")));
        assert!(loaded
            .notices
            .iter()
            .any(|n| n.contains("will be archived")));
    }

    #[test]
    fn t052_upgrade_reads_v01_session_without_touching_it() {
        let scratch = Scratch::new("upgrade");
        let old = legacy_writer::write(
            &[
                OldTab {
                    path: Some(PathBuf::from("/home/u/a.rs")),
                    title: "a.rs",
                    cursor: 4,
                    language: Some("Rust"),
                    draft: None,
                    original: None,
                },
                OldTab {
                    path: None,
                    title: "Untitled",
                    cursor: 0,
                    language: None,
                    draft: Some("unsaved"),
                    original: None,
                },
            ],
            1,
        );
        fs::write(scratch.path().join("session.v0"), b"corrupt").unwrap();
        fs::write(scratch.path().join("session.v1"), &old).unwrap();
        let store = StateStore::open(scratch.path()).unwrap();
        let loaded = store.load();
        assert_eq!(loaded.source, LoadSource::Legacy);
        assert_eq!(loaded.state.tabs.len(), 2);
        assert_eq!(
            loaded.state.tabs[0].language,
            LanguageChoice::Named("rust".into())
        );
        assert_eq!(loaded.state.active, Some(loaded.state.tabs[1].key));
        assert_eq!(loaded.legacy_drafts.len(), 1);
        assert_eq!(loaded.legacy_drafts[0].draft.as_deref(), Some("unsaved"));
        assert!(loaded.notices.iter().any(|n| n.contains("Upgraded")));

        store.save(&loaded.state).unwrap();
        assert_eq!(fs::read(scratch.path().join("session.v1")).unwrap(), old);
        assert_eq!(
            fs::read(scratch.path().join("session.v0")).unwrap(),
            b"corrupt"
        );
        assert_eq!(store.load().source, LoadSource::Current);
    }

    #[test]
    fn t052_corrupt_archives_are_deduplicated_and_bounded() {
        let scratch = Scratch::new("archives");
        let store = StateStore::open(scratch.path()).unwrap();
        let current = scratch.path().join(STATE_FILE);
        fs::write(&current, b"bad-same").unwrap();
        store.save(&state(&["/a"])).unwrap();
        fs::write(&current, b"bad-same").unwrap();
        store.save(&state(&["/b"])).unwrap();
        assert_eq!(store.corrupt_archives().unwrap().len(), 1);
        for i in 0..MAX_CORRUPT_ARCHIVES + 3 {
            fs::write(&current, format!("bad-{i}")).unwrap();
            store.save(&state(&["/c"])).unwrap();
        }
        let archives = store.corrupt_archives().unwrap();
        assert_eq!(archives.len(), MAX_CORRUPT_ARCHIVES);
        let newest = fs::read(archives.last().unwrap()).unwrap();
        assert_eq!(
            newest,
            format!("bad-{}", MAX_CORRUPT_ARCHIVES + 2).into_bytes()
        );
    }

    #[test]
    fn t052_symlinked_snapshot_is_refused_not_followed() {
        let scratch = Scratch::new("symlink");
        let store = StateStore::open(scratch.path()).unwrap();
        let outside = scratch.path().join("outside");
        fs::write(&outside, encode(&state(&["/a"]))).unwrap();
        std::os::unix::fs::symlink(&outside, scratch.path().join(STATE_FILE)).unwrap();
        let loaded = store.load();
        assert_eq!(loaded.source, LoadSource::Fresh);
        assert!(loaded
            .notices
            .iter()
            .any(|n| n.contains("not a regular file")));
        assert!(store.save(&state(&["/b"])).is_err());
        assert_eq!(fs::read(&outside).unwrap(), encode(&state(&["/a"])));
    }
}
