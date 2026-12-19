//! T052: versioned workspace state (tabs and views, not dirty text).
//!
//! The workspace snapshot records tab order, the active tab, per-view cursor
//! and scroll positions, the language override, bookmarks and the view
//! layout. Dirty text revisions belong to the journal and recovery modules;
//! this state only carries a stable [`TabKey`] that links a tab to them.
//!
//! * [`codec`] writes a line-oriented, checksummed text format (version 2)
//!   in which every record is independent, so a damaged snapshot loses only
//!   the damaged records. It also reads the binary `RustPadSessionV1` format
//!   from v0.1 on upgrade, handing its drafts on as [`LegacyDraft`]s.
//! * [`store`] keeps the current snapshot, the previous complete snapshot
//!   and bounded archives of damaged bytes, written atomically and privately.
//! * [`restore`] turns a loaded snapshot into an ordered restore plan,
//!   following moved files by identity and parking unavailable clean tabs
//!   (persisted, not discarded) until they return or the user dismisses them.
//! * [`writer`] persists snapshots on a background thread, coalescing
//!   bursts, so the GTK thread never waits for the disk.

use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use rustpad_contracts::Language;

pub mod codec;
pub mod restore;
pub mod store;
pub mod writer;

pub use codec::{decode, encode, DecodeError, Decoded, LegacyDraft};
pub use restore::{plan_restore, FsProbe, PathProbe, Probe, RestorePlan, RestoredTab, TabStatus};
pub use store::{LoadOutcome, LoadSource, StateStore};
pub use writer::StateWriter;

/// Current on-disk workspace format.
pub const FORMAT_VERSION: u32 = 2;
/// Upper bound on restored tabs; further records are reported, not loaded.
pub const MAX_TABS: usize = 4096;
/// Upper bound on bookmarks per tab.
pub const MAX_BOOKMARKS: usize = 10_000;
/// Upper bound on remembered unavailable tabs (oldest are reported and dropped).
pub const MAX_PARKED: usize = 64;
/// Default split ratio in permille of the first pane.
pub const DEFAULT_SPLIT_RATIO: u16 = 500;

/// Stable identity of a tab across restarts; shared with journal records.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TabKey(pub u64);

/// Independent cursor and scroll state of one view of a document.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ViewState {
    /// UTF-8 byte offset of the insert mark.
    pub cursor: usize,
    /// UTF-8 byte offset of the selection bound when a selection exists.
    pub anchor: Option<usize>,
    /// Zero-based first visible line.
    pub scroll_line: u64,
    /// Pixel offset of the first visible line.
    pub scroll_offset: i32,
}

impl ViewState {
    pub fn at(cursor: usize) -> Self {
        Self {
            cursor,
            ..Self::default()
        }
    }

    fn clamp_to(&mut self, text: &str, lines: u64) -> bool {
        let before = self.clone();
        self.cursor = clamp_offset(text, self.cursor);
        self.anchor = self.anchor.map(|anchor| clamp_offset(text, anchor));
        if self.anchor == Some(self.cursor) {
            self.anchor = None;
        }
        if self.scroll_line >= lines {
            self.scroll_line = lines.saturating_sub(1);
            self.scroll_offset = 0;
        }
        *self != before
    }
}

/// The user's language choice for a tab, independent of detection.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum LanguageChoice {
    /// Detect from the file name and content.
    #[default]
    Auto,
    /// Forced plain text.
    Plain,
    /// Forced GtkSourceView language id. Unknown ids are preserved so a
    /// newer build's choice survives a downgrade round trip.
    Named(String),
}

impl LanguageChoice {
    /// `None` means no override; `Some(None)` forces plain text.
    pub fn from_override(value: Option<Option<Language>>) -> Self {
        match value {
            None => Self::Auto,
            Some(None) => Self::Plain,
            Some(Some(language)) => Self::Named(language.source_id().to_owned()),
        }
    }

    /// The override to apply: `None` = detect, `Some(None)` = plain text.
    /// An unknown named language falls back to detection.
    pub fn resolve(&self) -> Option<Option<Language>> {
        match self {
            Self::Auto => None,
            Self::Plain => Some(None),
            Self::Named(id) => Language::from_source_id(id).map(Some),
        }
    }

    /// v0.1 sessions stored a label ("JSON", "Plain Text") or a source id.
    pub fn from_legacy(value: &str) -> Self {
        let trimmed = value.trim();
        if trimmed.eq_ignore_ascii_case("plain text") || trimmed.eq_ignore_ascii_case("plain") {
            return Self::Plain;
        }
        Language::ALL
            .into_iter()
            .find(|l| {
                l.label().eq_ignore_ascii_case(trimmed)
                    || l.source_id().eq_ignore_ascii_case(trimmed)
            })
            .map(|l| Self::Named(l.source_id().to_owned()))
            .unwrap_or_else(|| Self::Named(trimmed.to_owned()))
    }
}

/// Identity and version of a file when its tab state was recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileStamp {
    pub dev: u64,
    pub ino: u64,
    pub len: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: i64,
}

impl FileStamp {
    pub fn from_metadata(meta: &fs::Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            mtime_sec: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
        }
    }

    pub fn of(path: &Path) -> std::io::Result<Self> {
        fs::metadata(path).map(|m| Self::from_metadata(&m))
    }

    pub fn same_file(&self, other: &Self) -> bool {
        self.dev == other.dev && self.ino == other.ino
    }

    pub fn same_version(&self, other: &Self) -> bool {
        self.same_file(other)
            && self.len == other.len
            && self.mtime_sec == other.mtime_sec
            && self.mtime_nsec == other.mtime_nsec
    }
}

/// Saved state of one tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabState {
    pub key: TabKey,
    /// `None` for untitled tabs.
    pub path: Option<PathBuf>,
    /// Canonical codec label used to decode the file on restore (`None` means
    /// automatic BOM/UTF-8 detection). Recorded so clean tabs saved in an
    /// explicit encoding such as Windows-1254 reopen with the same codec.
    pub encoding: Option<String>,
    pub title: String,
    pub language: LanguageChoice,
    pub primary: ViewState,
    /// Present when the document is shown in a second split view.
    pub secondary: Option<ViewState>,
    /// This tab's own split direction. `None` means not recorded (snapshots
    /// written before per-tab layout), in which case a split tab falls back
    /// to [`ViewLayout::split`].
    pub split: SplitOrientation,
    /// This tab's own divider position in permille (50..=950). `None` means
    /// not recorded; restore then falls back to [`ViewLayout::ratio_permille`].
    pub split_ratio: Option<u16>,
    /// Zero-based line numbers, sorted and unique.
    pub bookmarks: Vec<u64>,
    pub stamp: Option<FileStamp>,
}

impl TabState {
    pub fn untitled(key: TabKey, title: impl Into<String>) -> Self {
        Self {
            key,
            path: None,
            encoding: None,
            title: title.into(),
            language: LanguageChoice::Auto,
            primary: ViewState::default(),
            secondary: None,
            split: SplitOrientation::None,
            split_ratio: None,
            bookmarks: Vec::new(),
            stamp: None,
        }
    }

    pub fn file(key: TabKey, path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let title = file_title(&path);
        Self {
            path: Some(path),
            ..Self::untitled(key, title)
        }
    }

    pub fn is_untitled(&self) -> bool {
        self.path.is_none()
    }

    /// Clamp cursors, selections, scroll and bookmarks to `text`, e.g. when
    /// the file changed on disk since the state was recorded. Returns whether
    /// anything moved.
    pub fn clamp_to(&mut self, text: &str) -> bool {
        let lines = text.split('\n').count() as u64;
        let mut changed = self.primary.clamp_to(text, lines);
        if let Some(view) = &mut self.secondary {
            changed |= view.clamp_to(text, lines);
        }
        let before = self.bookmarks.len();
        self.bookmarks.retain(|line| *line < lines);
        changed || before != self.bookmarks.len()
    }
}

/// Display name of a file path.
pub fn file_title(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

fn clamp_offset(text: &str, offset: usize) -> usize {
    let mut offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SplitOrientation {
    #[default]
    None,
    Horizontal,
    Vertical,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowGeometry {
    pub width: u32,
    pub height: u32,
    pub maximized: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewLayout {
    pub split: SplitOrientation,
    /// Size of the first pane in permille, clamped to 50..=950.
    pub ratio_permille: u16,
    /// Tab shown in the second pane; `None` mirrors the active tab.
    pub secondary: Option<TabKey>,
    /// Whether the second pane had focus.
    pub focus_secondary: bool,
    /// Whether the folder panel was hidden.
    pub folder_panel_hidden: bool,
    pub window: Option<WindowGeometry>,
}

impl Default for ViewLayout {
    fn default() -> Self {
        Self {
            split: SplitOrientation::None,
            ratio_permille: DEFAULT_SPLIT_RATIO,
            secondary: None,
            focus_secondary: false,
            folder_panel_hidden: false,
            window: None,
        }
    }
}

/// A clean tab whose file was unavailable at restore time. It is persisted
/// so it can reopen at its old position once the file returns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParkedTab {
    pub tab: TabState,
    /// The tab it followed in the order; `None` when it was first.
    pub after: Option<TabKey>,
    pub reason: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkspaceState {
    /// Open tabs in order.
    pub tabs: Vec<TabState>,
    pub active: Option<TabKey>,
    pub layout: ViewLayout,
    pub parked: Vec<ParkedTab>,
    /// Root folder selected for the folder workspace panel.
    pub workspace_root: Option<PathBuf>,
}

impl WorkspaceState {
    pub fn tab(&self, key: TabKey) -> Option<&TabState> {
        self.tabs.iter().find(|tab| tab.key == key)
    }

    pub fn active_index(&self) -> Option<usize> {
        let key = self.active?;
        self.tabs.iter().position(|tab| tab.key == key)
    }

    /// A key not used by any open or parked tab.
    pub fn fresh_key(&self) -> TabKey {
        TabKey(self.max_key().map_or(1, |k| k.saturating_add(1)))
    }

    fn max_key(&self) -> Option<u64> {
        self.tabs
            .iter()
            .map(|t| t.key.0)
            .chain(self.parked.iter().map(|p| p.tab.key.0))
            .max()
    }

    /// Forget a parked tab after the user deliberately dismisses it.
    pub fn dismiss_parked(&mut self, key: TabKey) -> Option<ParkedTab> {
        let index = self.parked.iter().position(|p| p.tab.key == key)?;
        Some(self.parked.remove(index))
    }

    /// Repair internal inconsistencies, returning a note for each repair that
    /// changes what the user would see.
    pub fn normalize(&mut self) -> Vec<String> {
        let mut notes = Vec::new();
        let mut next = self.max_key().map_or(1, |k| k.saturating_add(1));
        let mut seen = HashSet::new();
        for tab in self
            .tabs
            .iter_mut()
            .chain(self.parked.iter_mut().map(|p| &mut p.tab))
        {
            if !seen.insert(tab.key) {
                notes.push(format!(
                    "Tab \"{}\" shared key {} with another tab and was given key {next}.",
                    tab.title, tab.key.0
                ));
                tab.key = TabKey(next);
                seen.insert(tab.key);
                next = next.saturating_add(1);
            }
            tab.split_ratio = tab.split_ratio.map(|ratio| ratio.clamp(50, 950));
            tab.bookmarks.sort_unstable();
            tab.bookmarks.dedup();
            if tab.bookmarks.len() > MAX_BOOKMARKS {
                notes.push(format!(
                    "Tab \"{}\" had {} bookmarks; kept the first {MAX_BOOKMARKS}.",
                    tab.title,
                    tab.bookmarks.len()
                ));
                tab.bookmarks.truncate(MAX_BOOKMARKS);
            }
        }
        self.layout.ratio_permille = self.layout.ratio_permille.clamp(50, 950);
        match self.active {
            Some(key) if self.tab(key).is_none() => {
                notes.push(format!(
                    "The active tab (key {}) was not found; selected the first tab.",
                    key.0
                ));
                self.active = self.tabs.first().map(|t| t.key);
            }
            None => self.active = self.tabs.first().map(|t| t.key),
            Some(_) => {}
        }
        if let Some(key) = self.layout.secondary {
            if self.tab(key).is_none() {
                self.layout.secondary = None;
            }
        }
        if self.parked.len() > MAX_PARKED {
            let excess = self.parked.len() - MAX_PARKED;
            let dropped: Vec<String> = self
                .parked
                .drain(..excess)
                .map(|p| {
                    p.tab
                        .path
                        .map_or(p.tab.title, |path| path.display().to_string())
                })
                .collect();
            notes.push(format!(
                "Stopped remembering {} unavailable tab(s): {}.",
                dropped.len(),
                dropped.join(", ")
            ));
        }
        notes
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    pub(crate) struct Scratch(PathBuf);

    impl Scratch {
        pub(crate) fn new(tag: &str) -> Self {
            static N: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "rustpad-t052-{tag}-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        pub(crate) fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t052_clamp_to_changed_text_keeps_char_boundaries() {
        let mut tab = TabState::file(TabKey(1), "/tmp/a.txt");
        tab.primary = ViewState {
            cursor: 2,
            anchor: Some(99),
            scroll_line: 40,
            scroll_offset: 7,
        };
        tab.secondary = Some(ViewState::at(1));
        tab.bookmarks = vec![0, 1, 5];
        // "é" is two bytes; offset 2 is a boundary, 1 is not.
        let text = "é\nb";
        assert!(tab.clamp_to(text));
        assert_eq!(tab.primary.cursor, 2);
        assert_eq!(tab.primary.anchor, Some(text.len()));
        assert_eq!((tab.primary.scroll_line, tab.primary.scroll_offset), (1, 0));
        assert_eq!(tab.secondary.as_ref().unwrap().cursor, 0);
        assert_eq!(tab.bookmarks, vec![0, 1]);
        assert!(!tab.clamp_to(text));
    }

    #[test]
    fn t052_language_choice_maps_overrides_and_legacy_labels() {
        assert_eq!(LanguageChoice::from_override(None).resolve(), None);
        assert_eq!(
            LanguageChoice::from_override(Some(None)).resolve(),
            Some(None)
        );
        let json = LanguageChoice::from_override(Some(Some(Language::Json)));
        assert_eq!(json, LanguageChoice::Named("json".into()));
        assert_eq!(json.resolve(), Some(Some(Language::Json)));
        assert_eq!(
            LanguageChoice::from_legacy("Plain Text"),
            LanguageChoice::Plain
        );
        assert_eq!(
            LanguageChoice::from_legacy("XML"),
            LanguageChoice::Named("xml".into())
        );
        let future = LanguageChoice::from_legacy("toml");
        assert_eq!(future, LanguageChoice::Named("toml".into()));
        assert_eq!(future.resolve(), None);
    }

    #[test]
    fn t052_normalize_repairs_keys_active_and_bounds_parked() {
        let mut state = WorkspaceState {
            tabs: vec![
                TabState::untitled(TabKey(3), "a"),
                TabState::untitled(TabKey(3), "b"),
            ],
            active: Some(TabKey(77)),
            layout: ViewLayout {
                ratio_permille: 2000,
                secondary: Some(TabKey(55)),
                ..ViewLayout::default()
            },
            parked: (0..MAX_PARKED as u64 + 2)
                .map(|i| ParkedTab {
                    tab: TabState::file(TabKey(100 + i), format!("/gone/{i}")),
                    after: None,
                    reason: "missing".into(),
                })
                .collect(),
            workspace_root: None,
        };
        let notes = state.normalize();
        assert_eq!(state.tabs[0].key, TabKey(3));
        assert_ne!(state.tabs[1].key, TabKey(3));
        assert_eq!(state.active, Some(TabKey(3)));
        assert_eq!(state.layout.ratio_permille, 950);
        assert_eq!(state.layout.secondary, None);
        assert_eq!(state.parked.len(), MAX_PARKED);
        assert_eq!(state.parked[0].tab.key, TabKey(102));
        assert!(notes.iter().any(|n| n.contains("/gone/0")));
        assert!(notes.iter().any(|n| n.contains("active tab")));
        assert!(state.dismiss_parked(TabKey(102)).is_some());
        assert_eq!(state.parked.len(), MAX_PARKED - 1);
    }
}
