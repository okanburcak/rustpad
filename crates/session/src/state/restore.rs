//! Turning a loaded workspace into tabs to open.
//!
//! Tabs are restored in saved order. Previously parked tabs are put back at
//! their old position before checking, so a file that returned reopens where
//! it was. For each file tab:
//!
//! * the file exists: it is opened (and flagged if it changed since);
//! * it is missing but a file with the same device and inode is found in
//!   its old directory or the directory of another restored tab: the tab
//!   follows the move, and the user is told;
//! * it is unavailable but has recovery content: it is opened as a
//!   recovery-only tab so the content is never hidden;
//! * otherwise it is parked: persisted in the state, reported, and reopened
//!   automatically once the file is back, until the user dismisses it.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::{
    file_title, FileStamp, ParkedTab, SplitOrientation, TabKey, TabState, ViewLayout,
    WorkspaceState,
};

/// Entries examined per directory when looking for a moved file.
pub const MOVE_SEARCH_ENTRIES: usize = 2048;
/// Directories examined when looking for a moved file.
pub const MOVE_SEARCH_DIRS: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Probe {
    File(FileStamp),
    Missing,
    NotAFile,
    Error(String),
}

/// Filesystem queries used while planning, replaceable in tests.
pub trait PathProbe {
    fn probe(&self, path: &Path) -> Probe;
    /// Up to `limit` entries of `dir`; empty when unreadable.
    fn entries(&self, dir: &Path, limit: usize) -> Vec<PathBuf>;
}

pub struct FsProbe;

impl PathProbe for FsProbe {
    fn probe(&self, path: &Path) -> Probe {
        match fs::metadata(path) {
            Ok(meta) if meta.is_file() => Probe::File(FileStamp::from_metadata(&meta)),
            Ok(_) => Probe::NotAFile,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Probe::Missing,
            // ENOTDIR: a path component is no longer a directory.
            Err(e) if e.raw_os_error() == Some(20) => Probe::Missing,
            Err(e) => Probe::Error(e.to_string()),
        }
    }

    fn entries(&self, dir: &Path, limit: usize) -> Vec<PathBuf> {
        fs::read_dir(dir)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .take(limit)
                    .map(|entry| entry.path())
                    .collect()
            })
            .unwrap_or_default()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TabStatus {
    Untitled,
    /// `changed` when the file differs from the recorded identity or version;
    /// positions should then be clamped with [`TabState::clamp_to`].
    Available {
        changed: bool,
    },
    /// Followed to `tab.path` from `from`.
    Moved {
        from: PathBuf,
    },
    /// The file is unavailable but recovery content exists for the tab.
    RecoveryOnly {
        reason: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestoredTab {
    pub tab: TabState,
    pub status: TabStatus,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RestorePlan {
    /// Tabs to open, in order.
    pub tabs: Vec<RestoredTab>,
    /// Index into `tabs`.
    pub active: Option<usize>,
    pub layout: ViewLayout,
    /// Unavailable clean tabs; keep them in the next saved state.
    pub parked: Vec<ParkedTab>,
    pub notices: Vec<String>,
    /// Saved folder workspace root, if any.
    pub workspace_root: Option<PathBuf>,
}

impl RestorePlan {
    /// The workspace as restored, ready to be saved again so that parked
    /// tabs and followed moves are not lost.
    pub fn state(&self) -> WorkspaceState {
        let mut state = WorkspaceState {
            tabs: self.tabs.iter().map(|r| r.tab.clone()).collect(),
            active: self.active.map(|i| self.tabs[i].tab.key),
            layout: self.layout.clone(),
            parked: self.parked.clone(),
            workspace_root: self.workspace_root.clone(),
        };
        state.normalize();
        state
    }
}

fn describe(tab: &TabState) -> String {
    tab.path
        .as_ref()
        .map_or_else(|| tab.title.clone(), |p| p.display().to_string())
}

/// Plan the restore of `state`. `has_recovery` reports whether the journal
/// or recovery store holds content for a tab.
pub fn plan_restore(
    state: &WorkspaceState,
    probe: &dyn PathProbe,
    has_recovery: &dyn Fn(&TabState) -> bool,
) -> RestorePlan {
    let mut notices = Vec::new();

    // 1. Saved order with parked tabs put back after their anchors.
    let mut order: Vec<(TabState, Option<String>)> =
        state.tabs.iter().map(|t| (t.clone(), None)).collect();
    for parked in &state.parked {
        let at = match parked.after {
            None => 0,
            Some(after) => order
                .iter()
                .position(|(t, _)| t.key == after)
                .map_or(order.len(), |i| i + 1),
        };
        order.insert(at, (parked.tab.clone(), Some(parked.reason.clone())));
    }

    // 2. Directories to search for moved files: each tab's own directory first.
    let mut dirs: Vec<PathBuf> = Vec::new();
    for (tab, _) in &order {
        if let Some(parent) = tab.path.as_deref().and_then(Path::parent) {
            if !dirs.iter().any(|d| d == parent) && dirs.len() < MOVE_SEARCH_DIRS {
                dirs.push(parent.to_path_buf());
            }
        }
    }
    let mut claimed: HashSet<PathBuf> = order.iter().filter_map(|(t, _)| t.path.clone()).collect();

    // 3. Classify every tab.
    let mut tabs: Vec<RestoredTab> = Vec::new();
    let mut parked: Vec<ParkedTab> = Vec::new();
    let mut still_parked = 0usize;
    let mut previous_key: Option<TabKey> = None;

    for (mut tab, parked_reason) in order {
        let key = tab.key;
        let status = match tab.path.clone() {
            None => Some(TabStatus::Untitled),
            Some(path) => match probe.probe(&path) {
                Probe::File(found) => {
                    let changed = tab.stamp.is_some_and(|s| !s.same_version(&found));
                    if parked_reason.is_some() {
                        notices.push(format!(
                            "{} is available again and was reopened.",
                            path.display()
                        ));
                    }
                    Some(TabStatus::Available { changed })
                }
                unavailable => {
                    let reason = match &unavailable {
                        Probe::NotAFile => "the path is no longer a regular file".to_owned(),
                        Probe::Error(e) => format!("the file could not be checked ({e})"),
                        _ => "the file was not found".to_owned(),
                    };
                    let moved = match (&unavailable, tab.stamp) {
                        (Probe::Missing, Some(stamp)) => {
                            find_moved(probe, &path, &stamp, &dirs, &claimed)
                        }
                        _ => None,
                    };
                    if let Some(new_path) = moved {
                        claimed.insert(new_path.clone());
                        if tab.title == file_title(&path) {
                            tab.title = file_title(&new_path);
                        }
                        notices.push(format!(
                            "{} was moved to {}; the tab follows it.",
                            path.display(),
                            new_path.display()
                        ));
                        tab.path = Some(new_path);
                        Some(TabStatus::Moved { from: path })
                    } else if has_recovery(&tab) {
                        notices.push(format!(
                            "{}: {reason}. Its unsaved content was restored; save it elsewhere or discard it.",
                            path.display()
                        ));
                        Some(TabStatus::RecoveryOnly { reason })
                    } else {
                        if parked_reason.is_none() {
                            notices.push(format!(
                                "{}: {reason}. The tab will reopen here when the file is back.",
                                path.display()
                            ));
                        } else {
                            still_parked += 1;
                        }
                        parked.push(ParkedTab {
                            tab: tab.clone(),
                            after: previous_key,
                            reason,
                        });
                        None
                    }
                }
            },
        };
        if let Some(status) = status {
            tabs.push(RestoredTab { tab, status });
        }
        previous_key = Some(key);
    }
    if still_parked > 0 {
        notices.push(format!(
            "{still_parked} earlier tab(s) are still unavailable and remain remembered."
        ));
    }

    // 4. Active tab: the saved one, else its nearest restored neighbour.
    let active = state.active.and_then(|key| {
        if let Some(i) = tabs.iter().position(|r| r.tab.key == key) {
            return Some(i);
        }
        let saved = state.tabs.iter().position(|t| t.key == key)?;
        let saved_tab = &state.tabs[saved];
        // Position of the active tab within the combined order is not kept,
        // so use the next restored tab that followed it in the saved list.
        let next = state.tabs[saved + 1..]
            .iter()
            .find_map(|t| tabs.iter().position(|r| r.tab.key == t.key));
        let fallback = next.or_else(|| {
            state.tabs[..saved]
                .iter()
                .rev()
                .find_map(|t| tabs.iter().position(|r| r.tab.key == t.key))
        });
        if let Some(i) = fallback {
            notices.push(format!(
                "The previously active tab ({}) is unavailable; selected {}.",
                describe(saved_tab),
                tabs[i].tab.title
            ));
        }
        fallback
    });
    let active = active.or(if tabs.is_empty() { None } else { Some(0) });

    // 5. Layout: drop references to tabs that were not opened.
    let mut layout = state.layout.clone();
    if let Some(key) = layout.secondary {
        if !tabs.iter().any(|r| r.tab.key == key) {
            layout.secondary = None;
            if layout.split != SplitOrientation::None {
                notices.push(
                    "The tab shown in the split view is unavailable; the split shows the active tab."
                        .to_owned(),
                );
            }
        }
    }
    if tabs.is_empty() {
        layout.split = SplitOrientation::None;
        layout.focus_secondary = false;
    }

    let mut plan = RestorePlan {
        tabs,
        active,
        layout,
        parked,
        notices,
        workspace_root: state.workspace_root.clone(),
    };
    // Apply the parked bound now so the notice is shown at restore time.
    let mut bounded = WorkspaceState {
        parked: std::mem::take(&mut plan.parked),
        ..WorkspaceState::default()
    };
    plan.notices.extend(bounded.normalize());
    plan.parked = bounded.parked;
    plan
}

fn find_moved(
    probe: &dyn PathProbe,
    original: &Path,
    stamp: &FileStamp,
    dirs: &[PathBuf],
    claimed: &HashSet<PathBuf>,
) -> Option<PathBuf> {
    let own = original.parent().map(Path::to_path_buf);
    let ordered = own
        .iter()
        .chain(dirs.iter().filter(|d| Some(*d) != own.as_ref()));
    for dir in ordered.take(MOVE_SEARCH_DIRS) {
        for candidate in probe.entries(dir, MOVE_SEARCH_ENTRIES) {
            if claimed.contains(&candidate) {
                continue;
            }
            if let Probe::File(found) = probe.probe(&candidate) {
                if found.same_file(stamp) {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::store::{LoadSource, StateStore, STATE_FILE};
    use crate::state::test_support::Scratch;
    use crate::state::{LanguageChoice, ViewState, MAX_PARKED};

    fn file_tab(key: u64, path: &Path, cursor: usize) -> TabState {
        let mut tab = TabState::file(TabKey(key), path);
        tab.primary = ViewState::at(cursor);
        tab.stamp = FileStamp::of(path).ok();
        tab
    }

    fn none(_: &TabState) -> bool {
        false
    }

    fn opened(plan: &RestorePlan) -> Vec<String> {
        plan.tabs.iter().map(|r| r.tab.title.clone()).collect()
    }

    /// Acceptance: restart with several files, one missing path and a
    /// malformed prior session.
    #[test]
    fn t052_restart_with_missing_path_and_malformed_session_restores_in_order() {
        let scratch = Scratch::new("acceptance");
        let docs = scratch.path().join("docs");
        fs::create_dir(&docs).unwrap();
        let names = ["one.txt", "two.json", "three.xml", "four.rs"];
        for name in names {
            fs::write(docs.join(name), format!("{name}\nline two\n")).unwrap();
        }
        let profile = scratch.path().join("profile");

        // First run: four files, an untitled tab, a split and bookmarks.
        let mut state = WorkspaceState::default();
        for (i, name) in names.iter().enumerate() {
            state
                .tabs
                .push(file_tab(i as u64 + 1, &docs.join(name), i + 1));
        }
        state.tabs[1].language = LanguageChoice::Plain;
        state.tabs[2].bookmarks = vec![1];
        state.tabs[3].secondary = Some(ViewState::at(2));
        state
            .tabs
            .insert(2, TabState::untitled(TabKey(9), "Untitled 1"));
        state.active = Some(TabKey(2));
        state.layout.split = SplitOrientation::Horizontal;
        state.layout.secondary = Some(TabKey(4));
        {
            let store = StateStore::open(&profile).unwrap();
            store.save(&state).unwrap();
            let mut later = state.clone();
            later.tabs[0].primary = ViewState::at(5);
            store.save(&later).unwrap();
        }

        // Between runs: one file disappears and the snapshot is torn.
        fs::remove_file(docs.join("two.json")).unwrap();
        let current = profile.join(STATE_FILE);
        let bytes = fs::read(&current).unwrap();
        fs::write(&current, &bytes[..bytes.len() - 30]).unwrap();

        // Second run.
        let store = StateStore::open(&profile).unwrap();
        let loaded = store.load();
        assert_eq!(loaded.source, LoadSource::Salvaged);
        assert!(loaded.notices.iter().any(|n| n.contains("damaged")));
        let plan = plan_restore(&loaded.state, &FsProbe, &none);
        assert_eq!(
            opened(&plan),
            vec!["one.txt", "Untitled 1", "three.xml", "four.rs"]
        );
        // The newest cursor from the torn copy wins over the older snapshot.
        assert_eq!(plan.tabs[0].tab.primary.cursor, 5);
        assert_eq!(plan.tabs[2].tab.bookmarks, vec![1]);
        assert_eq!(plan.tabs[3].tab.secondary, Some(ViewState::at(2)));
        assert!(plan.tabs.iter().all(|r| matches!(
            r.status,
            TabStatus::Available { changed: false } | TabStatus::Untitled
        )));
        assert_eq!(plan.layout.split, SplitOrientation::Horizontal);
        assert_eq!(plan.layout.secondary, Some(TabKey(4)));
        // The missing tab is reported and remembered, not silently dropped.
        assert_eq!(plan.parked.len(), 1);
        assert_eq!(plan.parked[0].tab.language, LanguageChoice::Plain);
        assert!(plan.notices.iter().any(|n| n.contains("two.json")));
        assert_eq!(plan.active, Some(1), "falls to the next tab after two.json");

        // Third run after the file returns: it reopens at its old position.
        store.save(&plan.state()).unwrap();
        fs::write(docs.join("two.json"), "{}").unwrap();
        let again = plan_restore(&store.load().state, &FsProbe, &none);
        assert_eq!(
            opened(&again),
            vec!["one.txt", "two.json", "Untitled 1", "three.xml", "four.rs"]
        );
        assert!(again.parked.is_empty());
        assert_eq!(again.tabs[1].status, TabStatus::Available { changed: true });
        assert!(again.notices.iter().any(|n| n.contains("available again")));
    }

    #[test]
    fn t052_moved_file_is_followed_by_identity() {
        let scratch = Scratch::new("moved");
        let a = scratch.path().join("a.txt");
        let b = scratch.path().join("b.txt");
        fs::write(&a, "a").unwrap();
        fs::write(&b, "b").unwrap();
        let state = WorkspaceState {
            tabs: vec![file_tab(1, &a, 0), file_tab(2, &b, 0)],
            ..WorkspaceState::default()
        };
        let renamed = scratch.path().join("renamed.txt");
        fs::rename(&a, &renamed).unwrap();
        let plan = plan_restore(&state, &FsProbe, &none);
        assert_eq!(opened(&plan), vec!["renamed.txt", "b.txt"]);
        assert_eq!(plan.tabs[0].tab.path.as_deref(), Some(renamed.as_path()));
        assert_eq!(plan.tabs[0].status, TabStatus::Moved { from: a.clone() });
        assert!(plan.notices.iter().any(|n| n.contains("was moved")));
        assert_eq!(plan.state().tabs[0].path, Some(renamed));
    }

    #[test]
    fn t052_missing_file_with_recovery_content_stays_open() {
        let state = WorkspaceState {
            tabs: vec![
                TabState::file(TabKey(1), "/nonexistent/rustpad-t052/a.txt"),
                TabState::file(TabKey(2), "/nonexistent/rustpad-t052/b.txt"),
            ],
            active: Some(TabKey(2)),
            ..WorkspaceState::default()
        };
        let plan = plan_restore(&state, &FsProbe, &|tab: &TabState| tab.key == TabKey(2));
        assert_eq!(opened(&plan), vec!["b.txt"]);
        assert!(matches!(
            plan.tabs[0].status,
            TabStatus::RecoveryOnly { .. }
        ));
        assert_eq!(plan.active, Some(0));
        assert_eq!(plan.parked.len(), 1);
        assert_eq!(plan.parked[0].after, None);
    }

    struct FakeProbe;

    impl PathProbe for FakeProbe {
        fn probe(&self, path: &Path) -> Probe {
            match path.to_str().unwrap() {
                "/dir" => Probe::NotAFile,
                "/locked" => Probe::Error("permission denied".into()),
                p if p.starts_with("/ok") => Probe::File(FileStamp {
                    dev: 1,
                    ino: p.len() as u64,
                    len: 0,
                    mtime_sec: 0,
                    mtime_nsec: 0,
                }),
                _ => Probe::Missing,
            }
        }

        fn entries(&self, _: &Path, _: usize) -> Vec<PathBuf> {
            Vec::new()
        }
    }

    #[test]
    fn t052_unavailable_paths_are_parked_with_reasons_and_layout_repaired() {
        let state = WorkspaceState {
            tabs: vec![
                TabState::file(TabKey(1), "/ok1"),
                TabState::file(TabKey(2), "/dir"),
                TabState::file(TabKey(3), "/locked"),
                TabState::file(TabKey(4), "/ok22"),
            ],
            active: Some(TabKey(3)),
            layout: ViewLayout {
                split: SplitOrientation::Vertical,
                secondary: Some(TabKey(2)),
                ..ViewLayout::default()
            },
            parked: Vec::new(),
            ..WorkspaceState::default()
        };
        let plan = plan_restore(&state, &FakeProbe, &none);
        assert_eq!(opened(&plan), vec!["ok1", "ok22"]);
        assert_eq!(plan.active, Some(1));
        assert_eq!(plan.layout.secondary, None);
        assert_eq!(plan.layout.split, SplitOrientation::Vertical);
        assert_eq!(plan.parked.len(), 2);
        assert!(plan.parked[0].reason.contains("regular file"));
        assert!(plan.parked[1].reason.contains("permission denied"));
        assert_eq!(plan.parked[1].after, Some(TabKey(2)));
        // Parked chains reinsert in their original order.
        let restored = plan.state();
        let mut back = restored.clone();
        for p in &mut back.parked {
            p.tab.path = Some(PathBuf::from(format!("/ok-{}", p.tab.key.0)));
        }
        let again = plan_restore(&back, &FakeProbe, &none);
        let keys: Vec<u64> = again.tabs.iter().map(|r| r.tab.key.0).collect();
        assert_eq!(keys, vec![1, 2, 3, 4]);
    }

    #[test]
    fn t052_parked_tabs_are_bounded_with_notice() {
        let mut state = WorkspaceState::default();
        state.tabs.push(TabState::file(TabKey(1), "/ok1"));
        for i in 0..MAX_PARKED as u64 + 1 {
            state
                .tabs
                .push(TabState::file(TabKey(10 + i), format!("/gone/{i}")));
        }
        let plan = plan_restore(&state, &FakeProbe, &none);
        assert_eq!(plan.parked.len(), MAX_PARKED);
        assert!(plan
            .notices
            .iter()
            .any(|n| n.contains("Stopped remembering 1")));
    }
}
