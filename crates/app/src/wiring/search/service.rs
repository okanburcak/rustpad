//! GTK-free search operations behind the Find dialog (T049).
//!
//! Each function takes one live [`EditorEngine`], snapshots its text and
//! version, plans the work with `rustpad_search::replace_document` and only
//! then touches the engine. Writes always go through
//! [`EditorEngine::replace`] with the snapshot version, so a document that
//! changed in between is rejected instead of edited, and a whole Replace All
//! is exactly one undo unit.
//!
//! Rules:
//! * The current position is the non-empty selection, or the caret.
//! * Find Next / Previous wrap around inside the scope.
//! * Replace replaces the selection only when it is exactly a match, then
//!   selects the next match; otherwise it only selects the next match.
//! * Replace All in a selection scope keeps the (resized) scope selected;
//!   in document scope the caret is placed after the last replacement.

use std::ops::Range;

use rustpad_contracts::{CommandError, Diagnostic, Edit, Version};
use rustpad_editor::EditorEngine;
use rustpad_search::literal::Direction;
use rustpad_search::open_tabs::{
    apply_approved, preview_replacements, search_open_tabs, TabApplyReport, TabApplyStatus,
    TabApproval, TabSnapshot, TabTransactions,
};
use rustpad_search::replace_document::{
    self as document, DocumentSnapshot, ReplaceError, ReplaceOneOutcome, ReplaceScope, TextEdit,
};
use rustpad_search::{in_files, Cancellation, SearchError, SearchHit, SearchQuery, SearchTarget};

use crate::find_dialog::FindOutcome;

/// What one document operation did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    pub outcome: FindOutcome,
    /// The range left selected and the version it belongs to.
    pub selected: Option<(Version, Range<usize>)>,
}

impl Step {
    fn plain(outcome: FindOutcome) -> Self {
        Self {
            outcome,
            selected: None,
        }
    }
}

/// Map a planning error onto the dialog's error vocabulary.
pub fn search_error(error: ReplaceError) -> SearchError {
    match error {
        ReplaceError::Search(error) => error,
        // The document changed under the plan: the scope it was built for is
        // no longer valid, so ask the user to search again.
        ReplaceError::WrongDocument | ReplaceError::StaleRevision | ReplaceError::ChangedText => {
            SearchError::InvalidScope
        }
    }
}

fn command_error(_: CommandError) -> SearchError {
    SearchError::InvalidScope
}

/// The selection, or an empty range at the caret.
pub fn current_range(engine: &dyn EditorEngine) -> Range<usize> {
    engine.selection().unwrap_or_else(|| {
        let caret = engine.caret().unwrap_or(0);
        caret..caret
    })
}

/// Find Next (`Forward`) or Find Previous (`Backward`) with wraparound.
pub fn find_step(
    engine: &dyn EditorEngine,
    query: &SearchQuery,
    scope: &ReplaceScope,
    direction: Direction,
) -> Result<Step, SearchError> {
    let text = engine.text();
    let version = engine.version();
    find_step_in(engine, &text, version, query, scope, direction)
}

/// Like [`find_step`] but uses `text` already materialized for `version`
/// (for example a shared cache snapshot) instead of copying the buffer again.
pub(super) fn find_step_in(
    engine: &dyn EditorEngine,
    text: &str,
    version: Version,
    query: &SearchQuery,
    scope: &ReplaceScope,
    direction: Direction,
) -> Result<Step, SearchError> {
    let current = current_range(engine);
    let hit = document::find_adjacent(
        DocumentSnapshot::new(version, text),
        query,
        scope,
        current,
        direction,
        true,
        &Cancellation::default(),
    )
    .map_err(search_error)?;
    match hit {
        None => Ok(Step::plain(FindOutcome::NotFound)),
        Some(hit) => {
            engine.select(hit.range.clone()).map_err(command_error)?;
            Ok(Step {
                outcome: FindOutcome::Found {
                    current: hit.index + 1,
                    total: hit.total,
                },
                selected: Some((version, hit.range)),
            })
        }
    }
}

/// Replace the selected match, then select the next one.
pub fn replace_one_step(
    engine: &dyn EditorEngine,
    query: &SearchQuery,
    replacement: &str,
    scope: &ReplaceScope,
) -> Result<Step, SearchError> {
    let text = engine.text();
    let version = engine.version();
    replace_one_step_in(engine, &text, version, query, replacement, scope)
}

/// Like [`replace_one_step`] but reuses `text` for `version` and for live
/// validation while the revision is unchanged.
pub(super) fn replace_one_step_in(
    engine: &dyn EditorEngine,
    text: &str,
    version: Version,
    query: &SearchQuery,
    replacement: &str,
    scope: &ReplaceScope,
) -> Result<Step, SearchError> {
    let cancel = Cancellation::default();
    let planned = document::plan_replace_one(
        DocumentSnapshot::new(version, text),
        query,
        replacement,
        scope,
        current_range(engine),
        true,
        &cancel,
    )
    .map_err(search_error)?;
    match planned {
        ReplaceOneOutcome::NoMatch => Ok(Step::plain(FindOutcome::NotFound)),
        ReplaceOneOutcome::Select(hit) => {
            engine.select(hit.range.clone()).map_err(command_error)?;
            Ok(Step {
                outcome: FindOutcome::Found {
                    current: hit.index + 1,
                    total: hit.total,
                },
                selected: Some((version, hit.range)),
            })
        }
        ReplaceOneOutcome::Replace(plan) => {
            let next_scope = match scope {
                ReplaceScope::Document => ReplaceScope::Document,
                ReplaceScope::Selection(_) => ReplaceScope::Selection(plan.scope_after()),
            };
            let Some(edit) = plan.edits.first().cloned() else {
                return Ok(Step::plain(FindOutcome::NotFound));
            };
            let after = plan
                .selection_after()
                .unwrap_or(edit.range.start..edit.range.start);
            let live_version = engine.version();
            let live_owned = (live_version != version).then(|| engine.text());
            let live = live_owned.as_deref().unwrap_or(text);
            plan.validate(DocumentSnapshot::new(live_version, live))
                .map_err(search_error)?;
            let new_version = engine
                .replace(
                    version,
                    &Edit {
                        range: edit.range,
                        replacement: edit.replacement,
                    },
                )
                .map_err(command_error)?;
            let _ = engine.select(after.clone());
            let next_text = engine.text();
            let next = document::find_adjacent(
                DocumentSnapshot::new(new_version, &next_text),
                query,
                &next_scope,
                after.clone(),
                Direction::Forward,
                true,
                &cancel,
            );
            let selected = match next {
                Ok(Some(hit)) if engine.select(hit.range.clone()).is_ok() => hit.range,
                _ => after,
            };
            Ok(Step {
                outcome: FindOutcome::Replaced { count: 1 },
                selected: Some((new_version, selected)),
            })
        }
    }
}

/// One edit covering every planned edit, copying the text between them from
/// the snapshot. Applied through `EditorEngine::replace` it is one undo unit.
pub fn combined_edit(text: &str, edits: &[TextEdit]) -> Option<Edit> {
    let first = edits.first()?.range.start;
    let last = edits.last()?.range.end;
    let mut replacement = String::new();
    let mut cursor = first;
    for edit in edits {
        replacement.push_str(text.get(cursor..edit.range.start)?);
        replacement.push_str(&edit.replacement);
        cursor = edit.range.end;
    }
    Some(Edit {
        range: first..last,
        replacement,
    })
}

/// Replace every match in the scope as one undo unit.
pub fn replace_all_step(
    engine: &dyn EditorEngine,
    query: &SearchQuery,
    replacement: &str,
    scope: &ReplaceScope,
) -> Result<Step, SearchError> {
    let text = engine.text();
    let version = engine.version();
    replace_all_step_in(engine, &text, version, query, replacement, scope)
}

/// Like [`replace_all_step`] but uses the supplied snapshot text and only
/// re-materializes live text if the revision changed before validation.
pub(super) fn replace_all_step_in(
    engine: &dyn EditorEngine,
    text: &str,
    version: Version,
    query: &SearchQuery,
    replacement: &str,
    scope: &ReplaceScope,
) -> Result<Step, SearchError> {
    let cancel = Cancellation::default();
    let snapshot = DocumentSnapshot::new(version, text);
    let plan = document::plan_replace_all(snapshot, query, replacement, scope, &cancel)
        .map_err(search_error)?;
    let Some(plan) = plan else {
        let found = document::find_matches(snapshot, query, scope, &cancel)
            .map_err(search_error)?
            .len();
        return Ok(Step::plain(if found == 0 {
            FindOutcome::NotFound
        } else {
            FindOutcome::Replaced { count: 0 }
        }));
    };
    let live_version = engine.version();
    let live_owned = (live_version != version).then(|| engine.text());
    let live = live_owned.as_deref().unwrap_or(text);
    plan.validate(DocumentSnapshot::new(live_version, live))
        .map_err(search_error)?;
    let edit = combined_edit(text, &plan.edits).ok_or(SearchError::InvalidScope)?;
    let caret = edit.range.start + edit.replacement.len();
    let new_version = engine.replace(version, &edit).map_err(command_error)?;
    let selected = match scope {
        ReplaceScope::Selection(_) => {
            let range = plan.scope_after();
            engine
                .select(range.clone())
                .ok()
                .map(|()| (new_version, range))
        }
        ReplaceScope::Document => {
            let _ = engine.select(caret..caret);
            None
        }
    };
    Ok(Step {
        outcome: FindOutcome::Replaced {
            count: plan.edits.len(),
        },
        selected,
    })
}

/// A results-panel hit for `range` in a document snapshot.
pub fn document_hit(version: Version, text: &str, range: Range<usize>) -> Option<SearchHit> {
    let at = Diagnostic::at(text, range.start, "")?;
    Some(SearchHit {
        target: SearchTarget::Document(version),
        preview: in_files::line_preview(text, &range),
        line: at.line,
        column: at.column,
        range,
    })
}

/// Every match of the scope as results-panel hits (Find All in a document).
pub fn find_all_hits(
    engine: &dyn EditorEngine,
    query: &SearchQuery,
    scope: &ReplaceScope,
) -> Result<Vec<SearchHit>, SearchError> {
    let text = engine.text();
    let version = engine.version();
    find_all_hits_in(version, &text, query, scope)
}

/// Like [`find_all_hits`] over an already available snapshot text.
pub(super) fn find_all_hits_in(
    version: Version,
    text: &str,
    query: &SearchQuery,
    scope: &ReplaceScope,
) -> Result<Vec<SearchHit>, SearchError> {
    let matches = document::find_matches(
        DocumentSnapshot::new(version, text),
        query,
        scope,
        &Cancellation::default(),
    )
    .map_err(search_error)?;
    Ok(matches
        .into_iter()
        .filter_map(|found| document_hit(version, text, found.range))
        .collect())
}

/// Result of Replace All across open tabs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenTabsReplace {
    /// Replacements written (sum over applied tabs).
    pub replaced: usize,
    pub reports: Vec<TabApplyReport>,
}

impl OpenTabsReplace {
    /// Tabs that could not be written because they closed or changed.
    pub fn rejected(&self) -> usize {
        self.reports
            .iter()
            .filter(|report| {
                matches!(
                    report.status,
                    TabApplyStatus::Closed
                        | TabApplyStatus::Stale { .. }
                        | TabApplyStatus::Failed(_)
                )
            })
            .count()
    }
}

/// Search the snapshots, plan every replacement, then apply one undo unit per
/// tab. Tabs that changed after their snapshot are reported, never edited.
pub fn replace_in_open_tabs(
    snapshots: &[TabSnapshot],
    query: &SearchQuery,
    replacement: &str,
    host: &dyn TabTransactions,
) -> Result<OpenTabsReplace, SearchError> {
    let cancel = Cancellation::default();
    let results = search_open_tabs(snapshots, query, &cancel)?;
    let preview = preview_replacements(&results, replacement, &cancel)?;
    let approvals: Vec<TabApproval> = preview
        .tabs
        .iter()
        .filter(|plan| !plan.edits.is_empty())
        .map(|plan| TabApproval::all(plan.version()))
        .collect();
    let reports = apply_approved(&preview, &approvals, host);
    let replaced = reports
        .iter()
        .map(|report| match report.status {
            TabApplyStatus::Applied { replacements, .. } => replacements,
            _ => 0,
        })
        .sum();
    Ok(OpenTabsReplace { replaced, reports })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustpad_contracts::DocumentId;
    use rustpad_editor::MemoryEngine;
    use std::collections::HashMap;

    fn query(text: &str) -> SearchQuery {
        SearchQuery {
            text: text.into(),
            ..SearchQuery::default()
        }
    }

    fn regex(text: &str) -> SearchQuery {
        SearchQuery {
            regex: true,
            ..query(text)
        }
    }

    #[test]
    fn t049_find_steps_wrap_inside_selection_scope() {
        let engine = MemoryEngine::new();
        let text = "cat one\ncat two\ncat three\ncat";
        engine.load(text);
        let start = text.find("two").unwrap() - 4;
        let end = text.find("three").unwrap() + 5;
        let scope = ReplaceScope::Selection(start..end);
        engine.select(start..end).unwrap();

        let step = find_step(&engine, &query("cat"), &scope, Direction::Forward).unwrap();
        assert_eq!(
            step.outcome,
            FindOutcome::Found {
                current: 1,
                total: 2
            }
        );
        assert_eq!(engine.selection(), Some(start..start + 3));
        let step = find_step(&engine, &query("cat"), &scope, Direction::Forward).unwrap();
        let second = text.find("cat three").unwrap();
        assert_eq!(step.selected.unwrap().1, second..second + 3);
        // Wraps to the first match of the scope, never outside it.
        find_step(&engine, &query("cat"), &scope, Direction::Forward).unwrap();
        assert_eq!(engine.selection(), Some(start..start + 3));
        find_step(&engine, &query("cat"), &scope, Direction::Backward).unwrap();
        assert_eq!(engine.selection(), Some(second..second + 3));
        let missing = find_step(&engine, &query("dog"), &scope, Direction::Forward).unwrap();
        assert_eq!(missing.outcome, FindOutcome::NotFound);
        assert_eq!(engine.text(), text, "finding never edits");
    }

    #[test]
    fn t051_single_match_find_steps_wrap_to_itself() {
        let engine = MemoryEngine::new();
        let text = "x needle y";
        engine.load(text);
        let scope = ReplaceScope::Document;
        let first = find_step(&engine, &query("needle"), &scope, Direction::Forward).unwrap();
        assert_eq!(
            first.outcome,
            FindOutcome::Found {
                current: 1,
                total: 1
            }
        );
        assert_eq!(engine.selection(), Some(2..8));

        // Repeating either direction from the only match stays on it.
        for direction in [Direction::Forward, Direction::Backward] {
            let step = find_step(&engine, &query("needle"), &scope, direction).unwrap();
            assert_eq!(
                step.outcome,
                FindOutcome::Found {
                    current: 1,
                    total: 1
                }
            );
            assert_eq!(engine.selection(), Some(2..8));
        }

        // The same holds for a single zero-width regex match.
        let anchored = regex("^");
        let step = find_step(&engine, &anchored, &scope, Direction::Forward).unwrap();
        assert_eq!(
            step.outcome,
            FindOutcome::Found {
                current: 1,
                total: 1
            }
        );
        let step = find_step(&engine, &anchored, &scope, Direction::Forward).unwrap();
        assert_eq!(
            step.outcome,
            FindOutcome::Found {
                current: 1,
                total: 1
            }
        );
    }

    #[test]
    fn t049_regex_replace_all_in_selection_is_one_undo_unit() {
        let engine = MemoryEngine::new();
        let text = "a@b keep\nx@y c@d\nlast e@f";
        engine.load(text);
        let start = text.find("x@y").unwrap();
        let end = text.find("\nlast").unwrap();
        let scope = ReplaceScope::Selection(start..end);
        let step = replace_all_step(&engine, &regex(r"(\w)@(\w)"), "$2-$1", &scope).unwrap();
        assert_eq!(step.outcome, FindOutcome::Replaced { count: 2 });
        assert_eq!(engine.text(), "a@b keep\ny-x d-c\nlast e@f");
        let (_, selected) = step.selected.unwrap();
        assert_eq!(&engine.text()[selected], "y-x d-c");
        assert!(engine.undo());
        assert_eq!(engine.text(), text, "one undo restores everything");

        let error = replace_all_step(&engine, &regex("(a"), "x", &ReplaceScope::Document);
        assert!(matches!(error, Err(SearchError::InvalidQuery(_))));
        let error = replace_all_step(&engine, &regex("(a)"), "$9", &ReplaceScope::Document);
        assert!(matches!(error, Err(SearchError::InvalidReplacement(_))));
        assert_eq!(engine.text(), text, "errors never edit");
        let none = replace_all_step(&engine, &query("zzz"), "y", &ReplaceScope::Document);
        assert_eq!(none.unwrap().outcome, FindOutcome::NotFound);
    }

    #[test]
    fn t049_replace_one_selects_then_replaces_and_advances() {
        let engine = MemoryEngine::new();
        engine.load("one ğ two ğ three");
        let scope = ReplaceScope::Document;
        // No match is selected yet: Replace only selects the first match.
        let step = replace_one_step(&engine, &query("ğ"), "G", &scope).unwrap();
        assert_eq!(
            step.outcome,
            FindOutcome::Found {
                current: 1,
                total: 2
            }
        );
        assert_eq!(engine.text(), "one ğ two ğ three");
        let step = replace_one_step(&engine, &query("ğ"), "G", &scope).unwrap();
        assert_eq!(step.outcome, FindOutcome::Replaced { count: 1 });
        assert_eq!(engine.text(), "one G two ğ three");
        let next = engine.text().find('ğ').unwrap();
        assert_eq!(engine.selection(), Some(next..next + 'ğ'.len_utf8()));
        assert_eq!(step.selected.unwrap(), (engine.version(), next..next + 2));
    }

    #[test]
    fn t049_document_find_all_hits_use_snapshot_versions() {
        let engine = MemoryEngine::new();
        engine.load("alpha\nbeta alpha");
        let hits = find_all_hits(&engine, &query("alpha"), &ReplaceScope::Document).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[1].target, SearchTarget::Document(engine.version()));
        assert_eq!((hits[1].line, hits[1].column), (2, 6));
        assert_eq!(hits[1].preview, "beta alpha");
    }

    struct Tabs(HashMap<DocumentId, MemoryEngine>);

    impl TabTransactions for Tabs {
        fn live_version(&self, document: DocumentId) -> Option<Version> {
            self.0.get(&document).map(|engine| engine.version())
        }

        fn replace(&self, expected: Version, edit: &Edit) -> Result<Version, CommandError> {
            self.0
                .get(&expected.document)
                .ok_or(CommandError::WrongDocument)?
                .replace(expected, edit)
        }
    }

    #[test]
    fn t049_open_tab_replace_rejects_changed_tabs_and_undoes_per_tab() {
        let first = MemoryEngine::new();
        let second = MemoryEngine::new();
        let third = MemoryEngine::new();
        first.load("foo foo");
        second.load("no match");
        third.load("foo");
        let snapshots: Vec<TabSnapshot> = [&first, &second, &third]
            .iter()
            .enumerate()
            .map(|(i, engine)| {
                TabSnapshot::new(
                    engine.version(),
                    None,
                    format!("Untitled {i}"),
                    true,
                    engine.text(),
                )
            })
            .collect();
        // The third tab changes after its snapshot.
        third.load("foo changed");
        let ids = [first.version(), second.version(), third.version()];
        let host = Tabs(
            [first, second, third]
                .into_iter()
                .map(|engine| (engine.version().document, engine))
                .collect(),
        );
        let result = replace_in_open_tabs(&snapshots, &query("foo"), "bar", &host).unwrap();
        assert_eq!(result.replaced, 2);
        assert_eq!(result.rejected(), 1);
        assert_eq!(host.0[&ids[0].document].text(), "bar bar");
        assert_eq!(host.0[&ids[1].document].text(), "no match");
        assert_eq!(host.0[&ids[2].document].text(), "foo changed");
        assert!(host.0[&ids[0].document].undo());
        assert_eq!(host.0[&ids[0].document].text(), "foo foo");
    }
}
