//! GTK-independent state of the search results panel (T041).
//!
//! Rules:
//! - Results arrive in bounded batches (`MAX_BATCH`) tagged with the `RunId`
//!   returned by `begin`. Batches from an older run, or arriving after the run
//!   was cancelled or finished, are rejected, so a cancelled search can never
//!   contaminate the next panel contents.
//! - The panel keeps at most `MAX_RESULTS` rows; extra hits are counted as
//!   dropped and reported in the summary.
//! - Rows and groups are identified by `RowId` and `GroupKey` (document ID or
//!   full path). Display labels are derived, may change when another file
//!   with the same basename arrives, and are never used as identifiers.
//! - `SearchHit::line`/`column` are one-based, the column counts Unicode
//!   scalars and CRLF is one break (the `Diagnostic::at` convention).
//!   `range` is a half-open UTF-8 byte range in the searched snapshot.
//! - Activation re-resolves the target through a `ResultActivator`. A closed
//!   document or unreadable file is *missing*; a changed revision, a range
//!   that no longer fits the text, a moved line/column or a preview that no
//!   longer contains the matched text is *stale*. Stale and missing results
//!   are never revealed; the row is marked so the view can show it.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

use rustpad_contracts::{Diagnostic, DocumentId, Version};
use rustpad_search::{Cancellation, SearchError, SearchHit, SearchTarget};

/// Largest batch accepted by `push_batch`. Producers must split their output.
pub const MAX_BATCH: usize = 512;
/// Most rows kept in one run.
pub const MAX_RESULTS: usize = 5_000;
/// Longest preview shown for one row, in Unicode scalars.
pub const PREVIEW_CHARS: usize = 160;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RunId(u64);

/// A row identifier; bound to the run that produced it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RowId {
    run: RunId,
    index: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum GroupKey {
    Document(DocumentId),
    File(PathBuf),
}

impl GroupKey {
    pub fn of(target: &SearchTarget) -> Self {
        match target {
            SearchTarget::Document(version) => Self::Document(version.document),
            SearchTarget::File(path) => Self::File(path.clone()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Group {
    pub key: GroupKey,
    /// Basename, disambiguated with parent folders when basenames repeat.
    pub label: String,
    /// Full path or document identity, for tooltips.
    pub detail: String,
    pub rows: Vec<RowId>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StaleReason {
    /// The document tab was closed.
    Closed,
    /// The file could not be opened.
    Unavailable(String),
    /// The document was edited after the search snapshot.
    RevisionChanged { expected: Version, current: Version },
    /// The range is outside the current text or splits a scalar.
    OutOfRange,
    /// The range no longer starts at the reported line and column.
    Moved,
    /// The matched text is no longer the text shown in the preview.
    ContentChanged,
}

impl StaleReason {
    /// Missing targets cannot be opened at all; the others opened but changed.
    pub fn is_missing(&self) -> bool {
        matches!(self, Self::Closed | Self::Unavailable(_))
    }
}

impl fmt::Display for StaleReason {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closed => out.write_str("the document was closed"),
            Self::Unavailable(message) => write!(out, "the file cannot be opened: {message}"),
            Self::RevisionChanged { .. } => out.write_str("the document changed after the search"),
            Self::OutOfRange => out.write_str("the match is outside the current text"),
            Self::Moved => out.write_str("the match moved after the search"),
            Self::ContentChanged => out.write_str("the matched text changed after the search"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowState {
    Fresh,
    Stale(StaleReason),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResultRow {
    pub id: RowId,
    pub group: usize,
    pub hit: SearchHit,
    /// Single-line, bounded preview for display.
    pub preview: String,
    pub state: RowState,
}

impl ResultRow {
    pub fn location(&self) -> String {
        format!("{}:{}", self.hit.line, self.hit.column)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunState {
    Idle,
    Running,
    Completed,
    Cancelled,
    Failed(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    pub searched: usize,
    pub total: Option<usize>,
}

impl Progress {
    /// None when the total is unknown (the view pulses instead).
    pub fn fraction(&self) -> Option<f64> {
        match self.total {
            Some(0) => Some(1.0),
            Some(total) => Some((self.searched as f64 / total as f64).clamp(0.0, 1.0)),
            None => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BatchError {
    /// The batch belongs to an older run.
    StaleRun,
    /// The run was cancelled or already finished.
    NotRunning,
    TooLarge {
        len: usize,
        limit: usize,
    },
}

/// What a batch changed, for incremental view updates.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BatchOutcome {
    pub added: Vec<RowId>,
    pub new_groups: Vec<usize>,
    /// Existing groups whose label changed because of a repeated basename.
    pub relabeled: Vec<usize>,
    pub duplicates: usize,
    pub dropped: usize,
}

/// Live target state returned by the activator.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveTarget {
    pub version: Version,
    pub text: String,
}

/// Injectable bridge to the tab host and file store (faked in tests, wired in T049).
pub trait ResultActivator {
    /// Current version and text of an open document, None if it was closed.
    fn document(&self, id: DocumentId) -> Option<LiveTarget>;
    /// Open the file, or focus its existing tab, and return the live text.
    fn open_file(&self, path: &Path) -> Result<LiveTarget, String>;
    /// Focus the document and select the byte range.
    fn reveal(&self, version: Version, range: Range<usize>);

    /// Invalidate a previous activation when the user chooses another hit.
    fn begin_activation(&self) {}

    /// Open a file in its normal tab, or return `None` when the result will
    /// be verified and revealed after the asynchronous open completes.
    fn open_file_for_hit(
        &self,
        path: &Path,
        _row: RowId,
        _hit: &SearchHit,
    ) -> Result<Option<LiveTarget>, String> {
        self.open_file(path).map(Some)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Activated {
    pub row: RowId,
    pub version: Version,
    pub range: Range<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActivationError {
    UnknownRow,
    Pending,
    Stale { row: RowId, reason: StaleReason },
}

impl fmt::Display for ActivationError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownRow => out.write_str("the result is no longer listed"),
            Self::Pending => out.write_str("the result file is still opening"),
            Self::Stale { reason, .. } => write!(out, "Cannot jump to result: {reason}"),
        }
    }
}

type DocumentNamer = Rc<dyn Fn(DocumentId) -> Option<String>>;

pub struct ResultsModel {
    next_run: u64,
    run: Option<RunId>,
    state: RunState,
    cancellation: Option<Cancellation>,
    progress: Progress,
    groups: Vec<Group>,
    group_index: HashMap<GroupKey, usize>,
    rows: Vec<ResultRow>,
    seen: HashSet<(GroupKey, Option<u64>, usize, usize)>,
    dropped: usize,
    document_name: DocumentNamer,
}

impl Default for ResultsModel {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for ResultsModel {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("ResultsModel")
            .field("run", &self.run)
            .field("state", &self.state)
            .field("groups", &self.groups.len())
            .field("rows", &self.rows.len())
            .finish()
    }
}

impl ResultsModel {
    pub fn new() -> Self {
        Self {
            next_run: 1,
            run: None,
            state: RunState::Idle,
            cancellation: None,
            progress: Progress::default(),
            groups: Vec::new(),
            group_index: HashMap::new(),
            rows: Vec::new(),
            seen: HashSet::new(),
            dropped: 0,
            document_name: Rc::new(|_| None),
        }
    }

    /// Supply tab titles for open-document groups. Only affects labels.
    pub fn set_document_namer(&mut self, namer: impl Fn(DocumentId) -> Option<String> + 'static) {
        self.document_name = Rc::new(namer);
        self.relabel();
    }

    /// Start a new run, cancelling and discarding any previous one.
    pub fn begin(&mut self, cancellation: Cancellation) -> RunId {
        if self.state == RunState::Running {
            if let Some(previous) = &self.cancellation {
                previous.cancel();
            }
        }
        let run = RunId(self.next_run);
        self.next_run += 1;
        self.run = Some(run);
        self.state = RunState::Running;
        self.cancellation = Some(cancellation);
        self.progress = Progress::default();
        self.groups.clear();
        self.group_index.clear();
        self.rows.clear();
        self.seen.clear();
        self.dropped = 0;
        run
    }

    fn check_run(&self, run: RunId) -> Result<(), BatchError> {
        if self.run != Some(run) {
            return Err(BatchError::StaleRun);
        }
        if self.state != RunState::Running {
            return Err(BatchError::NotRunning);
        }
        Ok(())
    }

    pub fn push_batch(
        &mut self,
        run: RunId,
        hits: Vec<SearchHit>,
    ) -> Result<BatchOutcome, BatchError> {
        self.check_run(run)?;
        if hits.len() > MAX_BATCH {
            return Err(BatchError::TooLarge {
                len: hits.len(),
                limit: MAX_BATCH,
            });
        }
        let mut outcome = BatchOutcome::default();
        for hit in hits {
            let key = GroupKey::of(&hit.target);
            let revision = match &hit.target {
                SearchTarget::Document(version) => Some(version.revision.0),
                SearchTarget::File(_) => None,
            };
            if !self
                .seen
                .insert((key.clone(), revision, hit.range.start, hit.range.end))
            {
                outcome.duplicates += 1;
                continue;
            }
            if self.rows.len() >= MAX_RESULTS {
                outcome.dropped += 1;
                continue;
            }
            let group = match self.group_index.get(&key) {
                Some(&group) => group,
                None => {
                    let group = self.groups.len();
                    let detail = self.detail(&key);
                    self.groups.push(Group {
                        detail,
                        label: String::new(),
                        key: key.clone(),
                        rows: Vec::new(),
                    });
                    self.group_index.insert(key, group);
                    outcome.new_groups.push(group);
                    group
                }
            };
            let id = RowId {
                run,
                index: self.rows.len(),
            };
            self.rows.push(ResultRow {
                id,
                group,
                preview: sanitize_preview(&hit.preview),
                hit,
                state: RowState::Fresh,
            });
            self.groups[group].rows.push(id);
            outcome.added.push(id);
        }
        self.dropped += outcome.dropped;
        if !outcome.new_groups.is_empty() {
            outcome.relabeled = self
                .relabel()
                .into_iter()
                .filter(|group| !outcome.new_groups.contains(group))
                .collect();
        }
        Ok(outcome)
    }

    pub fn set_progress(&mut self, run: RunId, progress: Progress) -> Result<(), BatchError> {
        self.check_run(run)?;
        self.progress = progress;
        Ok(())
    }

    /// Record how the producer ended. A cancelled run stays cancelled.
    pub fn finish(
        &mut self,
        run: RunId,
        result: Result<(), SearchError>,
    ) -> Result<(), BatchError> {
        self.check_run(run)?;
        self.state = match result {
            Ok(()) => RunState::Completed,
            Err(SearchError::Cancelled) => RunState::Cancelled,
            Err(error) => RunState::Failed(error.to_string()),
        };
        Ok(())
    }

    /// The cancel action. Returns false when nothing was running.
    pub fn cancel(&mut self) -> bool {
        if self.state != RunState::Running {
            return false;
        }
        if let Some(cancellation) = &self.cancellation {
            cancellation.cancel();
        }
        self.state = RunState::Cancelled;
        true
    }

    pub fn run(&self) -> Option<RunId> {
        self.run
    }

    pub fn state(&self) -> &RunState {
        &self.state
    }

    pub fn is_running(&self) -> bool {
        self.state == RunState::Running
    }

    pub fn progress(&self) -> Progress {
        self.progress
    }

    pub fn groups(&self) -> &[Group] {
        &self.groups
    }

    pub fn rows(&self) -> &[ResultRow] {
        &self.rows
    }

    pub fn row(&self, id: RowId) -> Option<&ResultRow> {
        if Some(id.run) != self.run {
            return None;
        }
        self.rows.get(id.index)
    }

    pub fn dropped(&self) -> usize {
        self.dropped
    }

    /// Status line for the panel header.
    pub fn summary(&self) -> String {
        let matches = self.rows.len();
        let files = self.groups.len();
        let counts = format!(
            "{matches} {} in {files} {}",
            plural(matches, "match", "matches"),
            plural(files, "file", "files"),
        );
        let mut text = match &self.state {
            RunState::Idle => return "No search".to_owned(),
            RunState::Running => match self.progress.total {
                Some(total) => format!("Searching… {counts} ({}/{total})", self.progress.searched),
                None if self.progress.searched > 0 => {
                    format!("Searching… {counts} ({} searched)", self.progress.searched)
                }
                None => format!("Searching… {counts}"),
            },
            RunState::Completed if matches == 0 => "No matches".to_owned(),
            RunState::Completed => counts,
            RunState::Cancelled => format!("Search cancelled: {counts} so far"),
            RunState::Failed(message) => format!("Search failed: {message} ({counts})"),
        };
        if self.dropped > 0 {
            text.push_str(&format!("; showing the first {MAX_RESULTS} results"));
        }
        text
    }

    /// Re-resolve the row's target, verify it and reveal it.
    pub fn activate(
        &mut self,
        id: RowId,
        activator: &dyn ResultActivator,
    ) -> Result<Activated, ActivationError> {
        let hit = self.row(id).ok_or(ActivationError::UnknownRow)?.hit.clone();
        let result = jump(id, &hit, activator);
        self.record_activation(&result);
        result
    }

    /// Store the row state produced by `jump`. Ignores rows of other runs.
    pub fn record_activation(&mut self, result: &Result<Activated, ActivationError>) {
        let (id, state) = match result {
            Ok(done) => (done.row, RowState::Fresh),
            Err(ActivationError::Stale { row, reason }) => (*row, RowState::Stale(reason.clone())),
            Err(ActivationError::UnknownRow | ActivationError::Pending) => return,
        };
        if Some(id.run) == self.run {
            if let Some(row) = self.rows.get_mut(id.index) {
                row.state = state;
            }
        }
    }

    fn detail(&self, key: &GroupKey) -> String {
        match key {
            GroupKey::File(path) => path.display().to_string(),
            GroupKey::Document(id) => match (self.document_name)(*id) {
                Some(name) => format!("{name} (open document {})", id.0),
                None => format!("Open document {}", id.0),
            },
        }
    }

    /// Recompute all labels; returns the groups whose label changed.
    fn relabel(&mut self) -> Vec<usize> {
        let mut labels: Vec<String> = vec![String::new(); self.groups.len()];
        let files: Vec<(usize, &Path)> = self
            .groups
            .iter()
            .enumerate()
            .filter_map(|(i, g)| match &g.key {
                GroupKey::File(path) => Some((i, path.as_path())),
                GroupKey::Document(_) => None,
            })
            .collect();
        let paths: Vec<&Path> = files.iter().map(|(_, p)| *p).collect();
        for ((group, _), label) in files.iter().zip(file_labels(&paths)) {
            labels[*group] = label;
        }
        // Open documents: tab title, numbered when titles repeat (e.g. "Untitled").
        let mut titles: HashMap<String, usize> = HashMap::new();
        let docs: Vec<(usize, DocumentId, String)> = self
            .groups
            .iter()
            .enumerate()
            .filter_map(|(i, g)| match g.key {
                GroupKey::Document(id) => {
                    let title = (self.document_name)(id).unwrap_or_else(|| "Untitled".to_owned());
                    *titles.entry(title.clone()).or_default() += 1;
                    Some((i, id, title))
                }
                GroupKey::File(_) => None,
            })
            .collect();
        for (group, id, title) in docs {
            labels[group] = if titles[&title] > 1 {
                format!("{title} (#{})", id.0)
            } else {
                title
            };
        }
        let mut changed = Vec::new();
        for (index, label) in labels.into_iter().enumerate() {
            let detail = self.detail(&self.groups[index].key.clone());
            let group = &mut self.groups[index];
            group.detail = detail;
            if group.label != label {
                group.label = label;
                changed.push(index);
            }
        }
        changed
    }
}

fn plural<'a>(count: usize, one: &'a str, many: &'a str) -> &'a str {
    if count == 1 {
        one
    } else {
        many
    }
}

/// Resolve, verify and reveal one hit. Holds no model state, so the GTK view
/// can call it without keeping the model borrowed while the activator
/// switches tabs or opens files.
pub fn jump(
    id: RowId,
    hit: &SearchHit,
    activator: &dyn ResultActivator,
) -> Result<Activated, ActivationError> {
    activator.begin_activation();
    let live = match &hit.target {
        SearchTarget::Document(version) => activator
            .document(version.document)
            .ok_or(StaleReason::Closed),
        SearchTarget::File(path) => match activator.open_file_for_hit(path, id, hit) {
            Ok(Some(live)) => Ok(live),
            Ok(None) => return Err(ActivationError::Pending),
            Err(reason) => Err(StaleReason::Unavailable(reason)),
        },
    };
    match live.and_then(|live| verify(hit, &live).map(|()| live.version)) {
        Ok(version) => {
            activator.reveal(version, hit.range.clone());
            Ok(Activated {
                row: id,
                version,
                range: hit.range.clone(),
            })
        }
        Err(reason) => Err(ActivationError::Stale { row: id, reason }),
    }
}

/// Check a hit against the live target without trusting its labels.
pub fn verify(hit: &SearchHit, live: &LiveTarget) -> Result<(), StaleReason> {
    if let SearchTarget::Document(expected) = &hit.target {
        if *expected != live.version {
            return Err(StaleReason::RevisionChanged {
                expected: *expected,
                current: live.version,
            });
        }
    }
    let range = hit.range.clone();
    if range.start > range.end {
        return Err(StaleReason::OutOfRange);
    }
    live.text
        .get(range.clone())
        .ok_or(StaleReason::OutOfRange)?;
    let at = Diagnostic::at(&live.text, range.start, "").ok_or(StaleReason::OutOfRange)?;
    if (at.line, at.column) != (hit.line, hit.column) {
        return Err(StaleReason::Moved);
    }
    // The preview is (part of) the line holding the match start. Producers
    // may trim it, cut a window or elide with '…', so every elided piece must
    // still occur in the live line. This catches edits that keep the same
    // line and column but change the text around the match.
    let text = live.text.as_str();
    let line_start = text[..range.start].rfind(['\n', '\r']).map_or(0, |i| i + 1);
    let line_end = text[range.start..]
        .find(['\n', '\r'])
        .map_or(text.len(), |i| range.start + i);
    let line = normalize(&text[line_start..line_end]);
    let preview = normalize(&hit.preview);
    let pieces_present = preview
        .split('…')
        .map(str::trim)
        .filter(|piece| !piece.is_empty())
        .all(|piece| line.contains(piece));
    if !pieces_present {
        return Err(StaleReason::ContentChanged);
    }
    Ok(())
}

fn normalize(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// One line, no control characters, at most `PREVIEW_CHARS` scalars.
pub fn sanitize_preview(preview: &str) -> String {
    let line: String = preview
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let line = line.trim();
    if line.chars().count() <= PREVIEW_CHARS {
        return line.to_owned();
    }
    let mut out: String = line.chars().take(PREVIEW_CHARS - 1).collect();
    out.push('…');
    out
}

/// Basenames, extended with the fewest parent folders that make them unique:
/// `mod.rs — a/src` and `mod.rs — b/src`. Paths that stay ambiguous (for
/// example relative and absolute forms) fall back to the full path.
pub fn file_labels(paths: &[&Path]) -> Vec<String> {
    let parts: Vec<Vec<String>> = paths
        .iter()
        .map(|path| {
            path.components()
                .filter_map(|c| match c {
                    Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
                    _ => None,
                })
                .collect()
        })
        .collect();
    let mut depth = vec![1usize; paths.len()];
    let label = |i: usize, depth: usize| -> String {
        let segments = &parts[i];
        let Some((name, parents)) = segments.split_last() else {
            return paths[i].display().to_string();
        };
        let take = depth.saturating_sub(1).min(parents.len());
        if take == 0 {
            name.clone()
        } else {
            format!("{name} — {}", parents[parents.len() - take..].join("/"))
        }
    };
    loop {
        let mut by_label: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, &d) in depth.iter().enumerate() {
            by_label.entry(label(i, d)).or_default().push(i);
        }
        let mut grew = false;
        let mut ambiguous = Vec::new();
        for members in by_label.values().filter(|m| m.len() > 1) {
            for &i in members {
                if depth[i] < parts[i].len() {
                    depth[i] += 1;
                    grew = true;
                } else {
                    ambiguous.push(i);
                }
            }
        }
        if !grew {
            let mut labels: Vec<String> = (0..paths.len()).map(|i| label(i, depth[i])).collect();
            for i in ambiguous {
                labels[i] = paths[i].display().to_string();
            }
            return labels;
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use rustpad_contracts::Revision;
    use std::cell::RefCell;

    fn version(document: u64, revision: u64) -> Version {
        Version {
            document: DocumentId(document),
            revision: Revision(revision),
        }
    }

    /// Build a hit whose line/column/preview are derived from `text`.
    pub(crate) fn hit_in(target: SearchTarget, text: &str, needle: &str, nth: usize) -> SearchHit {
        let start = text.match_indices(needle).nth(nth).expect("needle").0;
        let at = Diagnostic::at(text, start, "").unwrap();
        let line_start = text[..start].rfind('\n').map_or(0, |i| i + 1);
        let line_end = text[start..].find('\n').map_or(text.len(), |i| start + i);
        SearchHit {
            target,
            range: start..start + needle.len(),
            line: at.line,
            column: at.column,
            preview: text[line_start..line_end].to_owned(),
        }
    }

    #[derive(Default)]
    pub(crate) struct FakeActivator {
        pub documents: RefCell<HashMap<DocumentId, LiveTarget>>,
        pub files: RefCell<HashMap<PathBuf, LiveTarget>>,
        pub opened: RefCell<Vec<PathBuf>>,
        pub revealed: RefCell<Vec<(Version, Range<usize>)>>,
    }

    impl ResultActivator for FakeActivator {
        fn document(&self, id: DocumentId) -> Option<LiveTarget> {
            self.documents.borrow().get(&id).cloned()
        }

        fn open_file(&self, path: &Path) -> Result<LiveTarget, String> {
            self.opened.borrow_mut().push(path.to_owned());
            self.files
                .borrow()
                .get(path)
                .cloned()
                .ok_or_else(|| "No such file".to_owned())
        }

        fn reveal(&self, version: Version, range: Range<usize>) {
            self.revealed.borrow_mut().push((version, range));
        }
    }

    const MAIN_A: &str = "fn main() {\n    let İstanbul = 1;\n    run(İstanbul);\n}\n";
    const MAIN_B: &str = "// 🌊 other crate\nfn main() { İstanbul(); }\n";

    #[test]
    fn t041_batches_group_repeated_basenames_and_keep_full_paths() {
        let a = PathBuf::from("/work/crate_a/src/main.rs");
        let b = PathBuf::from("/work/crate_b/src/main.rs");
        let mut model = ResultsModel::new();
        let cancel = Cancellation::default();
        let run = model.begin(cancel.clone());

        let first = model
            .push_batch(
                run,
                vec![
                    hit_in(SearchTarget::File(a.clone()), MAIN_A, "İstanbul", 0),
                    hit_in(SearchTarget::File(a.clone()), MAIN_A, "İstanbul", 1),
                ],
            )
            .unwrap();
        assert_eq!(first.added.len(), 2);
        assert_eq!(first.new_groups, vec![0]);
        assert_eq!(model.groups()[0].label, "main.rs");
        model
            .set_progress(
                run,
                Progress {
                    searched: 1,
                    total: Some(2),
                },
            )
            .unwrap();
        assert_eq!(model.progress().fraction(), Some(0.5));
        assert!(model
            .summary()
            .starts_with("Searching… 2 matches in 1 file"));

        // Second batch: same basename in another folder, plus a duplicate.
        let second = model
            .push_batch(
                run,
                vec![
                    hit_in(SearchTarget::File(b.clone()), MAIN_B, "İstanbul", 0),
                    hit_in(SearchTarget::File(a.clone()), MAIN_A, "İstanbul", 1),
                ],
            )
            .unwrap();
        assert_eq!(second.added.len(), 1);
        assert_eq!(second.duplicates, 1);
        assert_eq!(second.new_groups, vec![1]);
        assert_eq!(second.relabeled, vec![0]);
        let labels: Vec<&str> = model.groups().iter().map(|g| g.label.as_str()).collect();
        assert_eq!(labels, ["main.rs — crate_a/src", "main.rs — crate_b/src"]);
        assert_eq!(model.groups()[0].key, GroupKey::File(a.clone()));
        assert_eq!(model.groups()[1].detail, b.display().to_string());
        assert_eq!(model.groups()[0].rows.len(), 2);

        let row = model.row(second.added[0]).unwrap();
        assert_eq!(row.location(), "2:13");
        assert_eq!(row.preview, "fn main() { İstanbul(); }");
        assert_eq!(row.hit.target, SearchTarget::File(b.clone()));

        model.finish(run, Ok(())).unwrap();
        assert_eq!(model.state(), &RunState::Completed);
        assert_eq!(model.summary(), "3 matches in 2 files");
        assert_eq!(model.push_batch(run, vec![]), Err(BatchError::NotRunning));
        assert!(!cancel.is_cancelled());
    }

    #[test]
    fn t041_cancel_and_new_run_reject_late_batches() {
        let path = PathBuf::from("/tmp/x.txt");
        let mut model = ResultsModel::new();
        let first_token = Cancellation::default();
        let first = model.begin(first_token.clone());
        model
            .push_batch(
                first,
                vec![hit_in(SearchTarget::File(path.clone()), "abc", "b", 0)],
            )
            .unwrap();
        assert!(model.cancel());
        assert!(first_token.is_cancelled());
        assert!(!model.cancel());
        assert_eq!(
            model.push_batch(
                first,
                vec![hit_in(SearchTarget::File(path.clone()), "abc", "c", 0)]
            ),
            Err(BatchError::NotRunning)
        );
        assert_eq!(model.finish(first, Ok(())), Err(BatchError::NotRunning));
        assert_eq!(
            model.summary(),
            "Search cancelled: 1 match in 1 file so far"
        );

        // A new run replaces the old rows; an old run cannot publish into it.
        let second_token = Cancellation::default();
        let second = model.begin(second_token.clone());
        let old_row = RowId {
            run: first,
            index: 0,
        };
        assert!(model.row(old_row).is_none());
        assert_eq!(
            model.push_batch(
                first,
                vec![hit_in(SearchTarget::File(path.clone()), "abc", "a", 0)]
            ),
            Err(BatchError::StaleRun)
        );
        assert!(model.rows().is_empty());

        // Starting yet another run cancels a still-running one.
        model.begin(Cancellation::default());
        assert!(second_token.is_cancelled());
        assert_eq!(
            model.set_progress(second, Progress::default()),
            Err(BatchError::StaleRun)
        );

        let third = model.run().unwrap();
        let big = vec![hit_in(SearchTarget::File(path), "abc", "a", 0); MAX_BATCH + 1];
        assert_eq!(
            model.push_batch(third, big),
            Err(BatchError::TooLarge {
                len: MAX_BATCH + 1,
                limit: MAX_BATCH
            })
        );
        model
            .finish(third, Err(SearchError::InvalidQuery("bad (".into())))
            .unwrap();
        assert_eq!(
            model.summary(),
            "Search failed: bad ( (0 matches in 0 files)"
        );
    }

    #[test]
    fn t041_result_limit_counts_dropped_hits() {
        let mut model = ResultsModel::new();
        let run = model.begin(Cancellation::default());
        let text = "x".repeat(MAX_RESULTS + 10);
        let mut start = 0;
        while start < text.len() {
            let batch: Vec<SearchHit> = (start..(start + MAX_BATCH).min(text.len()))
                .map(|i| SearchHit {
                    target: SearchTarget::File(PathBuf::from("/big.txt")),
                    range: i..i + 1,
                    line: 1,
                    column: i + 1,
                    preview: String::new(),
                })
                .collect();
            start += batch.len();
            model.push_batch(run, batch).unwrap();
        }
        assert_eq!(model.rows().len(), MAX_RESULTS);
        assert_eq!(model.dropped(), 10);
        model.finish(run, Ok(())).unwrap();
        assert!(model
            .summary()
            .ends_with(&format!("showing the first {MAX_RESULTS} results")));
    }

    #[test]
    fn t041_activation_opens_correct_document_and_range() {
        let a = PathBuf::from("/work/crate_a/src/main.rs");
        let b = PathBuf::from("/work/crate_b/src/main.rs");
        let open = version(7, 3);
        let tab_text = "first İstanbul\nsecond İstanbul";
        let fake = FakeActivator::default();
        fake.documents.borrow_mut().insert(
            open.document,
            LiveTarget {
                version: open,
                text: tab_text.to_owned(),
            },
        );
        for (path, text, id) in [(&a, MAIN_A, 21), (&b, MAIN_B, 22)] {
            fake.files.borrow_mut().insert(
                path.clone(),
                LiveTarget {
                    version: version(id, 0),
                    text: text.to_owned(),
                },
            );
        }

        let mut model = ResultsModel::new();
        model.set_document_namer(|id| (id == DocumentId(7)).then_some("notes.txt".to_owned()));
        let run = model.begin(Cancellation::default());
        let added = model
            .push_batch(
                run,
                vec![
                    hit_in(SearchTarget::File(a.clone()), MAIN_A, "İstanbul", 1),
                    hit_in(SearchTarget::File(b.clone()), MAIN_B, "İstanbul", 0),
                    hit_in(SearchTarget::Document(open), tab_text, "İstanbul", 1),
                ],
            )
            .unwrap()
            .added;
        assert_eq!(model.groups()[2].label, "notes.txt");

        let jumped = model.activate(added[1], &fake).unwrap();
        assert_eq!(jumped.version, version(22, 0));
        assert_eq!(&MAIN_B[jumped.range.clone()], "İstanbul");
        assert_eq!(fake.opened.borrow().as_slice(), std::slice::from_ref(&b));

        let jumped = model.activate(added[0], &fake).unwrap();
        let expected = MAIN_A.match_indices("İstanbul").nth(1).unwrap().0;
        assert_eq!(jumped.range, expected..expected + "İstanbul".len());
        assert_eq!(fake.opened.borrow().last(), Some(&a));

        let jumped = model.activate(added[2], &fake).unwrap();
        assert_eq!(jumped.version, open);
        assert_eq!(jumped.range, 23..32);
        assert_eq!(
            fake.revealed.borrow().as_slice(),
            [
                (
                    version(22, 0),
                    MAIN_B.find("İstanbul").unwrap()..MAIN_B.find("İstanbul").unwrap() + 9
                ),
                (version(21, 0), expected..expected + 9),
                (open, 23..32),
            ]
        );
        assert!(model.rows().iter().all(|r| r.state == RowState::Fresh));
    }

    #[test]
    fn t041_stale_and_missing_results_are_identified_not_revealed() {
        let doc = version(9, 1);
        let text = "alpha\nbeta gamma\n";
        let path = PathBuf::from("/work/notes/todo.md");
        let gone = PathBuf::from("/work/notes/deleted.md");
        let fake = FakeActivator::default();
        // Edited after the search: revision 2.
        fake.documents.borrow_mut().insert(
            doc.document,
            LiveTarget {
                version: version(9, 2),
                text: format!("x{text}"),
            },
        );
        // File changed on disk: a line was inserted above the match.
        fake.files.borrow_mut().insert(
            path.clone(),
            LiveTarget {
                version: version(30, 0),
                text: format!("new line\n{text}"),
            },
        );

        let mut model = ResultsModel::new();
        let run = model.begin(Cancellation::default());
        let added = model
            .push_batch(
                run,
                vec![
                    hit_in(SearchTarget::Document(doc), text, "gamma", 0),
                    hit_in(SearchTarget::File(path.clone()), text, "gamma", 0),
                    hit_in(SearchTarget::File(gone.clone()), text, "beta", 0),
                    hit_in(SearchTarget::Document(version(10, 0)), text, "alpha", 0),
                ],
            )
            .unwrap()
            .added;

        let error = model.activate(added[0], &fake).unwrap_err();
        assert!(matches!(
            error,
            ActivationError::Stale {
                reason: StaleReason::RevisionChanged { .. },
                ..
            }
        ));
        assert_eq!(
            model.activate(added[1], &fake),
            Err(ActivationError::Stale {
                row: added[1],
                reason: StaleReason::Moved
            })
        );
        let missing = model.activate(added[2], &fake).unwrap_err();
        let ActivationError::Stale { reason, .. } = &missing else {
            panic!()
        };
        assert!(reason.is_missing());
        assert_eq!(
            model.activate(added[3], &fake),
            Err(ActivationError::Stale {
                row: added[3],
                reason: StaleReason::Closed
            })
        );
        assert!(fake.revealed.borrow().is_empty());
        for id in &added {
            assert!(matches!(model.row(*id).unwrap().state, RowState::Stale(_)));
        }
        assert!(missing.to_string().contains("cannot be opened"));

        // Restoring the file makes the same row valid again.
        fake.files.borrow_mut().insert(
            path,
            LiveTarget {
                version: version(30, 1),
                text: text.to_owned(),
            },
        );
        assert!(model.activate(added[1], &fake).is_ok());
        assert_eq!(model.row(added[1]).unwrap().state, RowState::Fresh);
        assert_eq!(fake.revealed.borrow().len(), 1);

        // Rows from a replaced run are unknown.
        model.begin(Cancellation::default());
        assert_eq!(
            model.activate(added[1], &fake),
            Err(ActivationError::UnknownRow)
        );
    }

    #[test]
    fn t041_verify_detects_out_of_range_and_changed_text() {
        let live = LiveTarget {
            version: version(1, 0),
            text: "héllo wörld".to_owned(),
        };
        let mut hit = hit_in(SearchTarget::File("/a".into()), "héllo wörld", "wörld", 0);
        assert_eq!(verify(&hit, &live), Ok(()));
        // Same position, different text at the range.
        let changed = LiveTarget {
            version: live.version,
            text: "héllo wirld!".to_owned(),
        };
        assert_eq!(verify(&hit, &changed), Err(StaleReason::ContentChanged));
        // Trimmed or elided previews still verify.
        let mut window = hit.clone();
        window.preview = "  … wörld\t".to_owned();
        assert_eq!(verify(&window, &live), Ok(()));
        // Same line and column, but a line was inserted above.
        let line_hit = hit_in(
            SearchTarget::File("/b".into()),
            "pub fn find() {}",
            "find",
            0,
        );
        let shifted = LiveTarget {
            version: version(2, 0),
            text: "// header\npub fn find() {}".to_owned(),
        };
        assert_eq!((line_hit.line, line_hit.column), (1, 8));
        assert_eq!(
            verify(&line_hit, &shifted),
            Err(StaleReason::ContentChanged)
        );
        hit.range = 2..4; // splits 'é'
        assert_eq!(verify(&hit, &live), Err(StaleReason::OutOfRange));
        hit.range = 7..40;
        assert_eq!(verify(&hit, &live), Err(StaleReason::OutOfRange));
    }

    #[test]
    fn t041_labels_and_previews() {
        let paths = [
            Path::new("/r/a/src/lib.rs"),
            Path::new("/r/b/src/lib.rs"),
            Path::new("/r/b/README.md"),
            Path::new("/r/c/lib.rs"),
        ];
        assert_eq!(
            file_labels(&paths),
            [
                "lib.rs — a/src",
                "lib.rs — b/src",
                "README.md",
                "lib.rs — c"
            ]
        );
        assert_eq!(
            file_labels(&[Path::new("/x/y.txt"), Path::new("x/y.txt")]),
            ["/x/y.txt", "x/y.txt"]
        );
        assert_eq!(sanitize_preview("\t  let x = 1;\r"), "let x = 1;");
        let long = "ş".repeat(PREVIEW_CHARS * 2);
        let preview = sanitize_preview(&long);
        assert_eq!(preview.chars().count(), PREVIEW_CHARS);
        assert!(preview.ends_with('…'));

        let mut model = ResultsModel::new();
        model.set_document_namer(|_| None);
        let run = model.begin(Cancellation::default());
        model
            .push_batch(
                run,
                vec![
                    hit_in(SearchTarget::Document(version(4, 0)), "ab", "a", 0),
                    hit_in(SearchTarget::Document(version(5, 0)), "ab", "b", 0),
                ],
            )
            .unwrap();
        let labels: Vec<&str> = model.groups().iter().map(|g| g.label.as_str()).collect();
        assert_eq!(labels, ["Untitled (#4)", "Untitled (#5)"]);
    }
}
