use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;

use rustpad_contracts::Revision;

use super::*;

fn v(id: u64, revision: u64) -> Version {
    Version {
        document: DocumentId(id),
        revision: Revision(revision),
    }
}

fn literal(text: &str) -> SearchQuery {
    SearchQuery {
        text: text.into(),
        case_sensitive: true,
        ..SearchQuery::default()
    }
}

fn regex_query(text: &str) -> SearchQuery {
    SearchQuery {
        text: text.into(),
        case_sensitive: true,
        regex: true,
        ..SearchQuery::default()
    }
}

struct FakeDoc {
    revision: u64,
    text: String,
    label: String,
    path: Option<PathBuf>,
    undo: Vec<String>,
}

/// Fake tab host: every successful `replace` is exactly one undo unit and
/// every content change (including undo) bumps the revision.
#[derive(Default)]
struct FakeTabs {
    docs: RefCell<HashMap<u64, FakeDoc>>,
    replace_calls: RefCell<Vec<Version>>,
    /// Simulate a user edit racing in just before `replace` runs.
    race_on_replace: Cell<bool>,
}

impl FakeTabs {
    fn open(&self, id: u64, label: &str, path: Option<&str>, text: &str) -> Version {
        self.docs.borrow_mut().insert(
            id,
            FakeDoc {
                revision: 0,
                text: text.into(),
                label: label.into(),
                path: path.map(PathBuf::from),
                undo: Vec::new(),
            },
        );
        v(id, 0)
    }

    fn snapshot(&self, id: u64) -> TabSnapshot {
        let docs = self.docs.borrow();
        let doc = &docs[&id];
        TabSnapshot::new(
            v(id, doc.revision),
            doc.path.clone(),
            doc.label.clone(),
            !doc.undo.is_empty(),
            doc.text.as_str(),
        )
    }

    fn type_at_end(&self, id: u64, extra: &str) {
        let mut docs = self.docs.borrow_mut();
        let doc = docs.get_mut(&id).unwrap();
        doc.undo.push(doc.text.clone());
        doc.text.push_str(extra);
        doc.revision += 1;
    }

    fn close(&self, id: u64) {
        self.docs.borrow_mut().remove(&id);
    }

    fn text(&self, id: u64) -> Option<String> {
        self.docs.borrow().get(&id).map(|doc| doc.text.clone())
    }

    fn undo_depth(&self, id: u64) -> usize {
        self.docs.borrow()[&id].undo.len()
    }

    fn undo(&self, id: u64) -> bool {
        let mut docs = self.docs.borrow_mut();
        let doc = docs.get_mut(&id).unwrap();
        match doc.undo.pop() {
            Some(previous) => {
                doc.text = previous;
                doc.revision += 1;
                true
            }
            None => false,
        }
    }
}

impl TabTransactions for FakeTabs {
    fn live_version(&self, document: DocumentId) -> Option<Version> {
        self.docs
            .borrow()
            .get(&document.0)
            .map(|doc| v(document.0, doc.revision))
    }

    fn replace(&self, expected: Version, edit: &Edit) -> Result<Version, CommandError> {
        self.replace_calls.borrow_mut().push(expected);
        if self.race_on_replace.get() {
            self.type_at_end(expected.document.0, "!");
        }
        let mut docs = self.docs.borrow_mut();
        let doc = docs
            .get_mut(&expected.document.0)
            .ok_or(CommandError::WrongDocument)?;
        if doc.revision != expected.revision.0 {
            return Err(CommandError::StaleRevision);
        }
        if doc.text.get(edit.range.clone()).is_none() {
            return Err(CommandError::InvalidSelection);
        }
        doc.undo.push(doc.text.clone());
        doc.text
            .replace_range(edit.range.clone(), &edit.replacement);
        doc.revision += 1;
        Ok(v(expected.document.0, doc.revision))
    }
}

fn search(snapshots: &[TabSnapshot], query: &SearchQuery) -> OpenTabsResults {
    search_open_tabs(snapshots, query, &Cancellation::default()).unwrap()
}

#[test]
fn t044_search_includes_unsaved_and_unnamed_tabs() {
    let tabs = FakeTabs::default();
    // Saved file whose buffer has unsaved changes: the buffer text is searched.
    tabs.open(1, "notes.txt", Some("/tmp/notes.txt"), "alpha");
    tabs.type_at_end(1, " beta\nBeta gamma");
    tabs.open(2, "Untitled 1", None, "no match here\r\nbeta🎉beta");
    tabs.open(3, "other.rs", Some("/tmp/other.rs"), "nothing");
    let snapshots = [tabs.snapshot(1), tabs.snapshot(2), tabs.snapshot(3)];
    assert!(snapshots[0].modified && !snapshots[0].is_unnamed());
    assert!(snapshots[1].is_unnamed());

    let mut query = literal("BETA");
    query.case_sensitive = false;
    let results = search(&snapshots, &query);
    assert_eq!(results.searched_tabs, 3);
    assert_eq!(results.tabs.len(), 2);
    assert_eq!(results.total_matches(), 4);

    let first = results.tab(DocumentId(1)).unwrap();
    assert_eq!(first.version(), v(1, 1));
    let found: Vec<_> = first
        .matches
        .iter()
        .map(|m| (m.range.clone(), m.line, m.column, m.preview.as_str()))
        .collect();
    assert_eq!(
        found,
        vec![(6..10, 1, 7, "alpha beta"), (11..15, 2, 1, "Beta gamma")]
    );

    let unnamed = results.tab(DocumentId(2)).unwrap();
    let found: Vec<_> = unnamed
        .matches
        .iter()
        .map(|m| (m.range.clone(), m.line, m.column))
        .collect();
    assert_eq!(found, vec![(15..19, 2, 1), (23..27, 2, 6)]);
    assert_eq!(unnamed.matches[1].preview, "beta🎉beta");

    for hit in results.hits() {
        assert!(matches!(hit.target, SearchTarget::Document(_)));
    }
    assert_eq!(
        results.hits()[0].target,
        SearchTarget::Document(v(1, 1)),
        "hits are keyed by version, not by label or path"
    );
}

#[test]
fn t044_regex_preview_expands_captures_per_tab() {
    let tabs = FakeTabs::default();
    tabs.open(1, "a.txt", Some("/tmp/a.txt"), "let x = 1;\nlet yy = 22;");
    tabs.open(2, "Untitled 2", None, "z = 3");
    let snapshots = [tabs.snapshot(1), tabs.snapshot(2)];
    let results = search(&snapshots, &regex_query(r"(\w+) = (\d+)"));
    let preview = preview_replacements(&results, "$2 = $1", &Cancellation::default()).unwrap();
    assert_eq!(preview.total_edits(), 3);
    let plan = preview.tab(DocumentId(1)).unwrap();
    assert_eq!(plan.edits[0].original, "x = 1");
    assert_eq!(plan.edits[0].replacement, "1 = x");
    assert_eq!((plan.edits[1].line, plan.edits[1].column), (2, 5));
    assert_eq!(plan.preview_text(), "let 1 = x;\nlet 22 = yy;");
    assert_eq!(preview.tab(DocumentId(2)).unwrap().preview_text(), "3 = z");
    // Previewing writes nothing.
    assert_eq!(tabs.text(1).unwrap(), "let x = 1;\nlet yy = 22;");
    assert!(tabs.replace_calls.borrow().is_empty());

    assert!(matches!(
        preview_replacements(&results, "$9", &Cancellation::default()),
        Err(SearchError::InvalidReplacement(_))
    ));

    // An invalid pattern fails before any tab is reported.
    let mut calls = 0;
    let outcome = search_open_tabs_batched(
        &snapshots,
        &regex_query("a("),
        &Cancellation::default(),
        8,
        &mut |_| calls += 1,
    );
    assert!(matches!(outcome, Err(SearchError::InvalidQuery(_))));
    assert_eq!(calls, 0);
}

#[test]
fn t044_closing_or_editing_during_query_cannot_redirect_results() {
    let tabs = FakeTabs::default();
    tabs.open(1, "Untitled 1", None, "foo one");
    tabs.open(2, "b.txt", Some("/tmp/b.txt"), "foo two");
    let snapshots = [tabs.snapshot(1), tabs.snapshot(2)];

    let mut first_batch = true;
    let results = search_open_tabs_batched(
        &snapshots,
        &literal("foo"),
        &Cancellation::default(),
        4,
        &mut |_| {
            if first_batch {
                first_batch = false;
                // While the query runs: close tab 1, open a new tab with the
                // same title in its place, and edit tab 2.
                tabs.close(1);
                tabs.open(3, "Untitled 1", None, "foo three");
                tabs.type_at_end(2, " foo");
            }
        },
    )
    .unwrap();

    // Results still describe the snapshots that were searched.
    assert_eq!(results.tabs.len(), 2);
    assert_eq!(results.tabs[0].version(), v(1, 0));
    assert_eq!(results.tabs[1].version(), v(2, 0));
    assert!(results.tab(DocumentId(3)).is_none());

    let hits = results.hits();
    assert_eq!(resolve_hit(&hits[0], &tabs), HitResolution::Closed);
    assert_eq!(
        resolve_hit(&hits[1], &tabs),
        HitResolution::Stale { current: v(2, 1) }
    );

    let preview = preview_replacements(&results, "bar", &Cancellation::default()).unwrap();
    let reports = apply_approved(
        &preview,
        &[TabApproval::all(v(1, 0)), TabApproval::all(v(2, 0))],
        &tabs,
    );
    assert_eq!(reports[0].status, TabApplyStatus::Closed);
    assert_eq!(reports[0].label, "Untitled 1");
    assert_eq!(
        reports[1].status,
        TabApplyStatus::Stale { current: v(2, 1) }
    );
    assert!(tabs.replace_calls.borrow().is_empty());
    assert_eq!(tabs.text(3).unwrap(), "foo three");
    assert_eq!(tabs.text(2).unwrap(), "foo two foo");
    assert_eq!(tabs.text(1), None);
}

#[test]
fn t044_edit_racing_the_write_is_reported_stale() {
    let tabs = FakeTabs::default();
    tabs.open(1, "a", None, "foo");
    let results = search(&[tabs.snapshot(1)], &literal("foo"));
    let preview = preview_replacements(&results, "bar", &Cancellation::default()).unwrap();
    tabs.race_on_replace.set(true);
    let reports = apply_approved(&preview, &[TabApproval::all(v(1, 0))], &tabs);
    assert_eq!(
        reports[0].status,
        TabApplyStatus::Stale { current: v(1, 1) }
    );
    assert_eq!(tabs.text(1).unwrap(), "foo!");
}

#[test]
fn t044_confirmed_changes_undo_independently_per_tab() {
    let tabs = FakeTabs::default();
    tabs.open(1, "one", Some("/tmp/one"), "a-a-a");
    tabs.open(2, "Untitled 3", None, "x a y a");
    let results = search(&[tabs.snapshot(1), tabs.snapshot(2)], &literal("a"));
    let preview = preview_replacements(&results, "BB", &Cancellation::default()).unwrap();
    let reports = apply_approved(
        &preview,
        &[TabApproval::all(v(1, 0)), TabApproval::all(v(2, 0))],
        &tabs,
    );
    assert_eq!(
        reports.iter().map(|r| r.status.clone()).collect::<Vec<_>>(),
        vec![
            TabApplyStatus::Applied {
                version: v(1, 1),
                replacements: 3
            },
            TabApplyStatus::Applied {
                version: v(2, 1),
                replacements: 2
            },
        ]
    );
    assert_eq!(tabs.text(1).unwrap(), "BB-BB-BB");
    assert_eq!(tabs.text(2).unwrap(), "x BB y BB");
    // Exactly one undo unit per tab.
    assert_eq!(tabs.undo_depth(1), 1);
    assert_eq!(tabs.undo_depth(2), 1);

    assert!(tabs.undo(1));
    assert_eq!(tabs.text(1).unwrap(), "a-a-a");
    assert_eq!(tabs.text(2).unwrap(), "x BB y BB");
    assert!(!tabs.undo(1));
    assert!(tabs.undo(2));
    assert_eq!(tabs.text(2).unwrap(), "x a y a");
}

#[test]
fn t044_partial_approval_preserves_text_outside_edits() {
    let tabs = FakeTabs::default();
    tabs.open(1, "t", None, "cat é cat 🎉 cat!");
    tabs.open(2, "u", None, "cat");
    let results = search(&[tabs.snapshot(1), tabs.snapshot(2)], &literal("cat"));
    let preview = preview_replacements(&results, "dog", &Cancellation::default()).unwrap();
    let reports = apply_approved(
        &preview,
        &[TabApproval::only(v(1, 0), vec![2, 0, 2])],
        &tabs,
    );
    assert_eq!(
        reports[0].status,
        TabApplyStatus::Applied {
            version: v(1, 1),
            replacements: 2
        }
    );
    assert_eq!(tabs.text(1).unwrap(), "dog é cat 🎉 dog!");
    // Unapproved tabs are never touched.
    assert_eq!(tabs.text(2).unwrap(), "cat");
    assert_eq!(tabs.undo_depth(2), 0);
}

#[test]
fn t044_approvals_are_validated() {
    let tabs = FakeTabs::default();
    tabs.open(1, "t", None, "cat cat");
    let results = search(&[tabs.snapshot(1)], &literal("cat"));
    let preview = preview_replacements(&results, "dog", &Cancellation::default()).unwrap();
    let reports = apply_approved(
        &preview,
        &[
            TabApproval::all(v(99, 0)),
            TabApproval::all(v(1, 7)),
            TabApproval::only(v(1, 0), vec![]),
            TabApproval::all(v(1, 0)),
        ],
        &tabs,
    );
    let statuses: Vec<_> = reports.into_iter().map(|r| r.status).collect();
    assert_eq!(
        statuses,
        vec![
            TabApplyStatus::NotInPreview,
            TabApplyStatus::NotInPreview,
            TabApplyStatus::DuplicateApproval,
            TabApplyStatus::DuplicateApproval,
        ]
    );
    assert_eq!(tabs.text(1).unwrap(), "cat cat");

    let reports = apply_approved(&preview, &[TabApproval::only(v(1, 0), vec![])], &tabs);
    assert_eq!(reports[0].status, TabApplyStatus::NothingSelected);
    let reports = apply_approved(&preview, &[TabApproval::only(v(1, 0), vec![0, 5])], &tabs);
    assert_eq!(reports[0].status, TabApplyStatus::InvalidSelection);
    assert!(tabs.replace_calls.borrow().is_empty());
}

#[test]
fn t044_identical_replacements_write_nothing() {
    let tabs = FakeTabs::default();
    tabs.open(1, "t", None, "a b a");
    let snapshots = [tabs.snapshot(1)];
    for (query, replacement) in [(literal("a"), "a"), (regex_query("(a)"), "$1")] {
        let results = search(&snapshots, &query);
        let preview =
            preview_replacements(&results, replacement, &Cancellation::default()).unwrap();
        let reports = apply_approved(&preview, &[TabApproval::all(v(1, 0))], &tabs);
        assert_eq!(reports[0].status, TabApplyStatus::Unchanged);
    }
    assert_eq!(tabs.live_version(DocumentId(1)), Some(v(1, 0)));
    assert_eq!(tabs.undo_depth(1), 0);
}

#[test]
fn t044_zero_width_regex_edits_combine_into_one_unit() {
    let tabs = FakeTabs::default();
    tabs.open(1, "t", None, "a\nb");
    let mut query = regex_query("^");
    query.multiline = true;
    let results = search(&[tabs.snapshot(1)], &query);
    let preview = preview_replacements(&results, "> ", &Cancellation::default()).unwrap();
    apply_approved(&preview, &[TabApproval::all(v(1, 0))], &tabs);
    assert_eq!(tabs.text(1).unwrap(), "> a\n> b");
    assert_eq!(tabs.undo_depth(1), 1);
}

#[test]
fn t044_cancellation_stops_batches() {
    let tabs = FakeTabs::default();
    tabs.open(1, "t", None, &"x ".repeat(50));
    let snapshots = [tabs.snapshot(1)];

    let cancel = Cancellation::default();
    cancel.cancel();
    let mut calls = 0;
    let outcome =
        search_open_tabs_batched(&snapshots, &literal("x"), &cancel, 1, &mut |_| calls += 1);
    assert_eq!(outcome, Err(SearchError::Cancelled));
    assert_eq!(calls, 0);

    let cancel = Cancellation::default();
    let mut calls = 0;
    let outcome = search_open_tabs_batched(&snapshots, &literal("x"), &cancel, 1, &mut |_| {
        calls += 1;
        cancel.cancel();
    });
    assert_eq!(outcome, Err(SearchError::Cancelled));
    assert_eq!(calls, 1);

    let results = search(&snapshots, &literal("x"));
    let cancel = Cancellation::default();
    cancel.cancel();
    assert_eq!(
        preview_replacements(&results, "y", &cancel),
        Err(SearchError::Cancelled)
    );
}

#[test]
fn t044_batches_are_bounded_and_report_progress() {
    let tabs = FakeTabs::default();
    tabs.open(1, "a", None, "q q q q q");
    tabs.open(2, "b", None, "none");
    tabs.open(3, "c", None, "q q q");
    let snapshots = [tabs.snapshot(1), tabs.snapshot(2), tabs.snapshot(3)];
    let mut batches = Vec::new();
    let results = search_open_tabs_batched(
        &snapshots,
        &literal("q"),
        &Cancellation::default(),
        2,
        &mut |progress| batches.push(progress),
    )
    .unwrap();
    let shape: Vec<_> = batches
        .iter()
        .map(|b| (b.searched_tabs, b.total_tabs, b.hits.len()))
        .collect();
    assert_eq!(
        shape,
        vec![
            (1, 3, 2),
            (1, 3, 2),
            (1, 3, 1),
            (2, 3, 0),
            (3, 3, 2),
            (3, 3, 1)
        ]
    );
    let streamed: Vec<_> = batches.into_iter().flat_map(|b| b.hits).collect();
    assert_eq!(streamed, results.hits());
    assert_eq!(results.total_matches(), 8);
}

#[test]
fn t044_duplicate_snapshots_are_searched_once() {
    let tabs = FakeTabs::default();
    tabs.open(1, "a", None, "dup");
    let snapshot = tabs.snapshot(1);
    let results = search(&[snapshot.clone(), snapshot], &literal("dup"));
    assert_eq!(results.searched_tabs, 1);
    assert_eq!(results.duplicates_skipped, vec![DocumentId(1)]);
    assert_eq!(results.total_matches(), 1);
}

#[test]
fn t044_positions_previews_and_query_options() {
    let tabs = FakeTabs::default();
    tabs.open(1, "a", None, "a\r\nb\rc\nd");
    let snapshots = [tabs.snapshot(1)];
    let mut query = regex_query("[a-d]");
    query.case_sensitive = false;
    let lines: Vec<_> = search(&snapshots, &query).tabs[0]
        .matches
        .iter()
        .map(|m| (m.range.start, m.line, m.column, m.preview.clone()))
        .collect();
    assert_eq!(
        lines,
        vec![
            (0, 1, 1, "a".to_owned()),
            (3, 2, 1, "b".to_owned()),
            (5, 3, 1, "c".to_owned()),
            (7, 4, 1, "d".to_owned()),
        ]
    );

    let long = format!("{}needle{}", "é".repeat(300), "y".repeat(300));
    tabs.open(2, "long", None, &long);
    let results = search(&[tabs.snapshot(2)], &literal("needle"));
    let preview = &results.tabs[0].matches[0].preview;
    assert!(
        preview.starts_with('…') && preview.ends_with('…'),
        "{preview}"
    );
    assert!(preview.contains("needle"));
    assert!(preview.chars().count() <= PREVIEW_MAX_CHARS + 2);

    tabs.open(3, "words", None, "cat concat cat_x cat");
    let mut query = literal("cat");
    query.whole_word = true;
    let ranges: Vec<_> = search(&[tabs.snapshot(3)], &query).tabs[0]
        .matches
        .iter()
        .map(|m| m.range.clone())
        .collect();
    assert_eq!(ranges, vec![0..3, 17..20]);

    let empty = search(&[tabs.snapshot(3)], &literal(""));
    assert!(empty.tabs.is_empty());
    assert_eq!(empty.searched_tabs, 1);
}

#[test]
fn t044_file_hits_are_not_resolved_as_tabs() {
    let tabs = FakeTabs::default();
    let hit = SearchHit {
        target: SearchTarget::File(PathBuf::from("/tmp/x")),
        range: 0..1,
        line: 1,
        column: 1,
        preview: String::new(),
    };
    assert_eq!(resolve_hit(&hit, &tabs), HitResolution::NotADocument);
    tabs.open(4, "a", None, "q");
    let results = search(&[tabs.snapshot(4)], &literal("q"));
    assert_eq!(
        resolve_hit(&results.hits()[0], &tabs),
        HitResolution::Current {
            version: v(4, 0),
            range: 0..1
        }
    );
}
