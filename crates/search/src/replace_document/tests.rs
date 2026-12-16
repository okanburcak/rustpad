use super::*;
use rustpad_contracts::{DocumentId, Revision};

/// Minimal stand-in for the editor buffer and its undo engine: every committed
/// transaction is one undo step and bumps the revision.
struct FakeBuffer {
    id: DocumentId,
    revision: u64,
    text: String,
    undo: Vec<ReplaceTransaction>,
    redo: Vec<ReplaceTransaction>,
}

impl FakeBuffer {
    fn new(text: &str) -> Self {
        Self {
            id: DocumentId(43),
            revision: 1,
            text: text.to_owned(),
            undo: Vec::new(),
            redo: Vec::new(),
        }
    }

    fn version(&self) -> Version {
        Version {
            document: self.id,
            revision: Revision(self.revision),
        }
    }

    fn snapshot(&self) -> DocumentSnapshot<'_> {
        DocumentSnapshot::new(self.version(), &self.text)
    }

    fn commit(&mut self, plan: ReplacePlan) -> Result<(), ReplaceError> {
        let transaction = plan.commit(self.snapshot())?;
        let inverse = transaction.apply(&mut self.text)?;
        self.undo.push(inverse);
        self.redo.clear();
        self.revision += 1;
        Ok(())
    }

    fn undo(&mut self) -> bool {
        let Some(inverse) = self.undo.pop() else {
            return false;
        };
        let redo = inverse.apply(&mut self.text).expect("undo applies");
        self.redo.push(redo);
        self.revision += 1;
        true
    }

    fn redo(&mut self) -> bool {
        let Some(forward) = self.redo.pop() else {
            return false;
        };
        let inverse = forward.apply(&mut self.text).expect("redo applies");
        self.undo.push(inverse);
        self.revision += 1;
        true
    }
}

fn literal(text: &str) -> SearchQuery {
    SearchQuery {
        text: text.into(),
        case_sensitive: true,
        ..SearchQuery::default()
    }
}

fn regex(text: &str) -> SearchQuery {
    SearchQuery {
        text: text.into(),
        case_sensitive: true,
        regex: true,
        ..SearchQuery::default()
    }
}

fn cancel() -> Cancellation {
    Cancellation::default()
}

fn selection_of(text: &str, inner: &str) -> ReplaceScope {
    let start = text.find(inner).expect("selection text present");
    ReplaceScope::Selection(start..start + inner.len())
}

#[test]
fn t043_literal_replace_all_in_selection_preserves_outside_text() {
    let original = "foo FOO [foo Foo foo] foo";
    let mut buffer = FakeBuffer::new(original);
    let scope = selection_of(original, "[foo Foo foo]");
    let mut q = literal("foo");
    q.case_sensitive = false;
    let plan = plan_replace_all(buffer.snapshot(), &q, "bär$1", &scope, &cancel())
        .unwrap()
        .expect("changes planned");
    assert_eq!(plan.match_count, 3);
    assert_eq!(plan.kind, ReplaceKind::All);
    // The plan is built before any write.
    assert_eq!(buffer.text, original);
    let scope_after = plan.scope_after();
    buffer.commit(plan).unwrap();
    // Literal mode never expands `$1`; text outside the selection is untouched.
    assert_eq!(buffer.text, "foo FOO [bär$1 bär$1 bär$1] foo");
    assert_eq!(&buffer.text[scope_after], "[bär$1 bär$1 bär$1]");
}

#[test]
fn t043_regex_capture_replacement_in_selection() {
    let original = "a=1 b=2\nkey=10 naïve=22\nz=9";
    let mut buffer = FakeBuffer::new(original);
    let scope = selection_of(original, "key=10 naïve=22");
    let q = regex(r"(?<k>\w+)=(\d+)");
    let plan = plan_replace_all(buffer.snapshot(), &q, "$2:${k}$$", &scope, &cancel())
        .unwrap()
        .unwrap();
    assert_eq!(plan.edits.len(), 2);
    assert_eq!(plan.edits[1].original, "naïve=22");
    buffer.commit(plan).unwrap();
    assert_eq!(buffer.text, "a=1 b=2\n10:key$ 22:naïve$\nz=9");
}

#[test]
fn t043_regex_zero_width_insertions_stay_inside_selection() {
    let original = "one\ntwo\nthree\nfour";
    let mut buffer = FakeBuffer::new(original);
    let scope = selection_of(original, "two\nthree");
    let mut q = regex("^");
    q.multiline = true;
    let plan = plan_replace_all(buffer.snapshot(), &q, "> ", &scope, &cancel())
        .unwrap()
        .unwrap();
    buffer.commit(plan).unwrap();
    assert_eq!(buffer.text, "one\n> two\n> three\nfour");
}

#[test]
fn t043_one_undo_reverses_replace_all() {
    let original = "x1 x2 x3 x4 éx5";
    let mut buffer = FakeBuffer::new(original);
    let plan = plan_replace_all(
        buffer.snapshot(),
        &regex(r"x(\d)"),
        "<long-$1>",
        &ReplaceScope::Document,
        &cancel(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(plan.edits.len(), 5);
    buffer.commit(plan).unwrap();
    let replaced = "<long-1> <long-2> <long-3> <long-4> é<long-5>";
    assert_eq!(buffer.text, replaced);
    assert_eq!(buffer.undo.len(), 1, "Replace All is one undo step");
    assert_eq!(buffer.undo[0].label, "Replace All");
    assert!(buffer.undo());
    assert_eq!(buffer.text, original);
    assert!(!buffer.undo());
    assert!(buffer.redo());
    assert_eq!(buffer.text, replaced);
}

#[test]
fn t043_invalid_expressions_produce_no_edit() {
    let original = "a1 a2 a3";
    let buffer = FakeBuffer::new(original);
    let scope = ReplaceScope::Document;
    assert!(matches!(
        plan_replace_all(buffer.snapshot(), &regex("a(\\d"), "b", &scope, &cancel()),
        Err(ReplaceError::Search(SearchError::InvalidQuery(_)))
    ));
    // Every match is valid, but the template refers to a missing group: the
    // whole plan fails instead of partially editing.
    assert!(matches!(
        plan_replace_all(buffer.snapshot(), &regex(r"a(\d)"), "$2", &scope, &cancel()),
        Err(ReplaceError::Search(SearchError::InvalidReplacement(_)))
    ));
    assert!(matches!(
        plan_replace_one(
            buffer.snapshot(),
            &regex(r"a(\d)"),
            "${nope}",
            &scope,
            0..2,
            true,
            &cancel()
        ),
        Err(ReplaceError::Search(SearchError::InvalidReplacement(_)))
    ));
    // Template validation does not depend on finding at least one match.
    assert!(matches!(
        plan_replace_all(buffer.snapshot(), &regex(r"z(\d)"), "$2", &scope, &cancel()),
        Err(ReplaceError::Search(SearchError::InvalidReplacement(_)))
    ));
    assert!(matches!(
        plan_replace_one(
            buffer.snapshot(),
            &regex(r"z(\d)"),
            "$2",
            &scope,
            0..2,
            true,
            &cancel()
        ),
        Err(ReplaceError::Search(SearchError::InvalidReplacement(_)))
    ));
    assert_eq!(buffer.text, original);
    assert!(buffer.undo.is_empty());
    assert_eq!(buffer.revision, 1);
    // Identical replacements change nothing and record no undo step.
    assert_eq!(
        plan_replace_all(
            buffer.snapshot(),
            &regex(r"a(\d)"),
            "a$1",
            &scope,
            &cancel()
        ),
        Ok(None)
    );
}

#[test]
fn t043_stale_or_foreign_plans_are_rejected() {
    let mut buffer = FakeBuffer::new("cat cat");
    let plan = plan_replace_all(
        buffer.snapshot(),
        &literal("cat"),
        "dog",
        &ReplaceScope::Document,
        &cancel(),
    )
    .unwrap()
    .unwrap();

    // The user typed after the plan was built.
    buffer.text.insert_str(0, "a ");
    buffer.revision += 1;
    assert_eq!(
        buffer.commit(plan.clone()),
        Err(ReplaceError::StaleRevision)
    );
    assert_eq!(buffer.text, "a cat cat");

    // Same revision number in another document.
    let mut other = FakeBuffer::new("cat cat");
    other.id = DocumentId(44);
    assert_eq!(other.commit(plan.clone()), Err(ReplaceError::WrongDocument));
    assert_eq!(other.text, "cat cat");

    // Same version but different text (defence against a missed revision bump).
    let mut changed = FakeBuffer::new("cot cat");
    assert_eq!(changed.commit(plan.clone()), Err(ReplaceError::ChangedText));
    assert_eq!(changed.text, "cot cat");

    // A transaction refuses mismatched text atomically, without partial edits.
    let transaction = plan
        .commit(DocumentSnapshot::new(
            Version {
                document: DocumentId(43),
                revision: Revision(1),
            },
            "cat cat",
        ))
        .unwrap();
    let mut text = String::from("cat cow");
    assert_eq!(transaction.apply(&mut text), Err(ReplaceError::ChangedText));
    assert_eq!(text, "cat cow");
    assert!(buffer.undo.is_empty() && other.undo.is_empty() && changed.undo.is_empty());
}

#[test]
fn t043_next_previous_and_wrap_in_selection() {
    let text = "ab [ab ab ab] ab";
    let snap = DocumentSnapshot::new(
        Version {
            document: DocumentId(1),
            revision: Revision(1),
        },
        text,
    );
    let scope = selection_of(text, "[ab ab ab]");
    let q = literal("ab");
    let c = cancel();
    let first = find_next(snap, &q, &scope, 0..0, false, &c)
        .unwrap()
        .unwrap();
    assert_eq!(
        (first.range.clone(), first.index, first.total),
        (4..6, 0, 3)
    );
    let second = find_next(snap, &q, &scope, first.range.clone(), false, &c)
        .unwrap()
        .unwrap();
    assert_eq!(second.range, 7..9);
    let third = find_next(snap, &q, &scope, second.range.clone(), false, &c)
        .unwrap()
        .unwrap();
    assert_eq!(third.range, 10..12);
    // Never leaves the selection: no match at 14..16 without wrap.
    assert_eq!(
        find_next(snap, &q, &scope, third.range.clone(), false, &c),
        Ok(None)
    );
    let wrapped = find_next(snap, &q, &scope, third.range.clone(), true, &c)
        .unwrap()
        .unwrap();
    assert_eq!((wrapped.range, wrapped.wrapped), (4..6, true));
    let back = find_previous(snap, &q, &scope, 4..6, true, &c)
        .unwrap()
        .unwrap();
    assert_eq!((back.range, back.wrapped, back.index), (10..12, true, 2));
    let back = find_previous(snap, &q, &scope, 10..12, false, &c)
        .unwrap()
        .unwrap();
    assert_eq!(back.range, 7..9);
    assert!(back.is_current(snap.version));

    // Zero-width regex matches still advance.
    let empty = regex("(?=b)");
    let hit = find_next(snap, &empty, &scope, 5..5, false, &c)
        .unwrap()
        .unwrap();
    assert_eq!(hit.range, 8..8);
}

#[test]
fn t043_single_match_wraps_to_itself() {
    let text = "x needle y";
    let snap = DocumentSnapshot::new(
        Version {
            document: DocumentId(1),
            revision: Revision(1),
        },
        text,
    );
    let q = literal("needle");
    let c = cancel();

    // Repeated forward and backward navigation from the only match wraps to
    // that match again instead of reporting no match.
    for (range, direction) in [
        (2..8, crate::literal::Direction::Forward),
        (2..8, crate::literal::Direction::Backward),
    ] {
        let hit = find_adjacent(
            snap,
            &q,
            &ReplaceScope::Document,
            range,
            direction,
            true,
            &c,
        )
        .unwrap()
        .unwrap();
        assert_eq!(hit.range, 2..8);
        assert_eq!((hit.index, hit.total, hit.wrapped), (0, 1, true));
    }

    // A single zero-width regex match (e.g. "^" on a one-line document)
    // also wraps to itself in both directions.
    let line = "abc";
    let line_snap = DocumentSnapshot::new(
        Version {
            document: DocumentId(1),
            revision: Revision(1),
        },
        line,
    );
    let anchored = regex("^");
    for direction in [
        crate::literal::Direction::Forward,
        crate::literal::Direction::Backward,
    ] {
        let hit = find_adjacent(
            line_snap,
            &anchored,
            &ReplaceScope::Document,
            0..0,
            direction,
            true,
            &c,
        )
        .unwrap()
        .unwrap();
        assert_eq!(hit.range, 0..0);
        assert_eq!((hit.index, hit.total, hit.wrapped), (0, 1, true));
    }
}

#[test]
fn t043_replace_one_selects_then_replaces() {
    let mut buffer = FakeBuffer::new("n1 n2 n3");
    let q = regex(r"n(\d)");
    let scope = ReplaceScope::Document;
    // Caret is not on a match: select the first one, no edit.
    let outcome =
        plan_replace_one(buffer.snapshot(), &q, "<$1>", &scope, 0..0, true, &cancel()).unwrap();
    let ReplaceOneOutcome::Select(hit) = outcome.clone() else {
        panic!("expected selection, got {outcome:?}");
    };
    assert_eq!(hit.range, 0..2);
    assert_eq!(buffer.text, "n1 n2 n3");

    // Selection is a match: replace it.
    let outcome = plan_replace_one(
        buffer.snapshot(),
        &q,
        "<$1>",
        &scope,
        hit.range,
        true,
        &cancel(),
    )
    .unwrap();
    let ReplaceOneOutcome::Replace(plan) = outcome.clone() else {
        panic!("expected replacement, got {outcome:?}");
    };
    let selected = plan.selection_after().unwrap();
    buffer.commit(plan).unwrap();
    assert_eq!(buffer.text, "<1> n2 n3");
    assert_eq!(&buffer.text[selected.clone()], "<1>");
    assert_eq!(buffer.undo[0].label, "Replace");

    // Continue from the inserted text on the new snapshot.
    let next = find_next(buffer.snapshot(), &q, &scope, selected, true, &cancel())
        .unwrap()
        .unwrap();
    assert_eq!(next.range, 4..6);
    assert!(next.is_current(buffer.version()));

    // A stale Replace One plan is rejected after another edit.
    let outcome =
        plan_replace_one(buffer.snapshot(), &q, "X", &scope, 4..6, true, &cancel()).unwrap();
    let ReplaceOneOutcome::Replace(plan) = outcome else {
        panic!("expected replacement");
    };
    buffer.text.push('!');
    buffer.revision += 1;
    assert_eq!(buffer.commit(plan), Err(ReplaceError::StaleRevision));
    assert_eq!(buffer.text, "<1> n2 n3!");

    assert_eq!(
        plan_replace_one(
            buffer.snapshot(),
            &literal("zzz"),
            "y",
            &scope,
            0..0,
            true,
            &cancel()
        ),
        Ok(ReplaceOneOutcome::NoMatch)
    );
}

#[test]
fn t043_invalid_scopes_and_cancellation() {
    let buffer = FakeBuffer::new("é abc");
    let q = literal("a");
    for scope in [
        ReplaceScope::Selection(1..3),
        ReplaceScope::Selection(3..3),
        ReplaceScope::Selection(0..99),
    ] {
        assert_eq!(
            plan_replace_all(buffer.snapshot(), &q, "b", &scope, &cancel()),
            Err(ReplaceError::Search(SearchError::InvalidScope)),
            "{scope:?}"
        );
    }
    assert_eq!(
        find_next(
            buffer.snapshot(),
            &q,
            &ReplaceScope::Document,
            1..1,
            true,
            &cancel()
        ),
        Err(ReplaceError::Search(SearchError::InvalidScope))
    );
    let cancelled = cancel();
    cancelled.cancel();
    for query in [literal("a"), regex("a")] {
        assert_eq!(
            plan_replace_all(
                buffer.snapshot(),
                &query,
                "b",
                &ReplaceScope::Document,
                &cancelled
            ),
            Err(ReplaceError::Search(SearchError::Cancelled))
        );
    }
}

#[test]
fn t043_inverse_handles_adjacent_and_empty_edits() {
    // `a*` on "baaa" yields 0..0, 1..4 and 4..4.
    let mut buffer = FakeBuffer::new("baaa");
    let plan = plan_replace_all(
        buffer.snapshot(),
        &regex("a*"),
        "[$0]",
        &ReplaceScope::Document,
        &cancel(),
    )
    .unwrap()
    .unwrap();
    buffer.commit(plan).unwrap();
    assert_eq!(buffer.text, "[]b[aaa][]");
    assert!(buffer.undo());
    assert_eq!(buffer.text, "baaa");
}
