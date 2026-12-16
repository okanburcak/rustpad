use super::*;
use rustpad_contracts::{DocumentId, Revision};

fn version(revision: u64) -> Version {
    Version {
        document: DocumentId(37),
        revision: Revision(revision),
    }
}

fn query(text: &str, case_sensitive: bool, whole_word: bool) -> SearchQuery {
    SearchQuery {
        text: text.to_owned(),
        case_sensitive,
        whole_word,
        ..SearchQuery::default()
    }
}

fn all(text: &str, q: &SearchQuery) -> Vec<Range<usize>> {
    find_all(text, q, 0..text.len(), &Cancellation::default()).expect("valid search")
}

fn scoped(text: &str, q: &SearchQuery, scope: Range<usize>) -> Vec<Range<usize>> {
    find_all(text, q, scope, &Cancellation::default()).expect("valid search")
}

fn assert_on_boundaries(text: &str, ranges: &[Range<usize>]) {
    for range in ranges {
        assert!(text.is_char_boundary(range.start), "start {range:?}");
        assert!(text.is_char_boundary(range.end), "end {range:?}");
    }
}

fn step(
    text: &str,
    q: &SearchQuery,
    scope: Range<usize>,
    from: usize,
    direction: Direction,
    wrap: bool,
) -> Option<(Range<usize>, usize, usize, bool)> {
    find_adjacent(
        Snapshot::new(version(1), text),
        q,
        scope,
        from,
        direction,
        wrap,
        &Cancellation::default(),
    )
    .expect("valid search")
    .map(|hit| (hit.range, hit.index, hit.total, hit.wrapped))
}

#[test]
fn t037_matches_are_sorted_and_non_overlapping() {
    assert_eq!(all("aaaaa", &query("aa", true, false)), vec![0..2, 2..4]);
    assert_eq!(
        all("abAB ab", &query("ab", false, false)),
        vec![0..2, 2..4, 5..7]
    );
    assert_eq!(all("abAB ab", &query("ab", true, false)), vec![0..2, 5..7]);
}

#[test]
fn t037_multibyte_character_boundaries() {
    let text = "żółć ŻÓŁĆ 🦀x🦀";
    let insensitive = all(text, &query("żółć", false, false));
    assert_eq!(insensitive, vec![0..8, 9..17]);
    assert_on_boundaries(text, &insensitive);

    let sensitive = all(text, &query("żółć", true, false));
    assert_eq!(sensitive, vec![0..8]);

    let crabs = all(text, &query("🦀", false, false));
    assert_eq!(crabs, vec![18..22, 23..27]);
    assert_on_boundaries(text, &crabs);
    assert_eq!(&text[crabs[1].clone()], "🦀");

    // Precomposed letters never match their base letter.
    assert!(all("ä Ä", &query("a", false, false)).is_empty());
    // Lead bytes shared by different scalars do not produce partial matches.
    assert!(all("İ", &query("ı", true, false)).is_empty());
}

#[test]
fn t037_scope_must_be_char_aligned_and_in_bounds() {
    let text = "é é";
    let cancel = Cancellation::default();
    let q = query("é", true, false);
    assert_eq!(
        find_all(text, &q, 1..5, &cancel),
        Err(SearchError::InvalidScope)
    );
    assert_eq!(
        find_all(text, &q, 0..4, &cancel),
        Err(SearchError::InvalidScope)
    );
    assert_eq!(
        find_all(text, &q, 0..6, &cancel),
        Err(SearchError::InvalidScope)
    );
    let reversed = Range { start: 3, end: 0 };
    assert_eq!(
        find_all(text, &q, reversed, &cancel),
        Err(SearchError::InvalidScope)
    );
    assert_eq!(find_all(text, &q, 0..5, &cancel), Ok(vec![0..2, 3..5]));
}

#[test]
fn t037_dotted_and_dotless_i_rules() {
    // I=0..1, i=2..3, İ=4..6, ı=7..9
    let text = "I i İ ı";
    assert_eq!(all(text, &query("i", false, false)), vec![0..1, 2..3]);
    assert_eq!(all(text, &query("I", false, false)), vec![0..1, 2..3]);
    assert_eq!(all(text, &query("İ", false, false)), vec![4..6]);
    assert_eq!(all(text, &query("ı", false, false)), vec![7..9]);

    assert_eq!(all(text, &query("i", true, false)), vec![2..3]);
    assert_eq!(all(text, &query("I", true, false)), vec![0..1]);
    assert_eq!(all(text, &query("İ", true, false)), vec![4..6]);
    assert_eq!(all(text, &query("ı", true, false)), vec![7..9]);

    // ISTANBUL=0..8, istanbul=9..17, İstanbul=18..27
    let city = "ISTANBUL istanbul İstanbul";
    assert_eq!(
        all(city, &query("istanbul", false, false)),
        vec![0..8, 9..17]
    );
    assert_eq!(all(city, &query("İSTANBUL", false, false)), vec![18..27]);
    // İ only matches İ, while I/i fold together; ı never matches I.
    assert_eq!(
        all("DİYARBAKIR diyarbakır", &query("dİyarbakir", false, false)),
        vec![0..11]
    );
    assert_eq!(
        all("DİYARBAKIR diyarbakır", &query("diyarbakır", false, false)),
        vec![12..23]
    );

    assert_eq!(fold_char('I'), 'i');
    assert_eq!(fold_char('i'), 'i');
    assert_eq!(fold_char('\u{0130}'), '\u{0130}');
    assert_eq!(fold_char('\u{0131}'), '\u{0131}');
}

#[test]
fn t037_case_folding_with_different_byte_lengths() {
    // KELVIN SIGN (3 bytes) folds to ASCII k.
    let text = "\u{212A}m km";
    assert_eq!(all(text, &query("KM", false, false)), vec![0..4, 5..7]);
    // Final sigma folds to sigma.
    assert_eq!(
        all("ΣΑΣ σας", &query("σας", false, false)),
        vec![0..6, 7..13]
    );
    // No multi-scalar expansion: ß does not match "ss".
    assert!(all("straße", &query("strasse", false, false)).is_empty());
    assert_eq!(
        all("STRAẞE straße", &query("straße", false, false)),
        vec![0..8, 9..16]
    );
}

#[test]
fn t037_whole_word_matching() {
    let text = "cat concat cat_ cat. Cat";
    assert_eq!(
        all(text, &query("cat", false, true)),
        vec![0..3, 16..19, 21..24]
    );
    assert_eq!(all(text, &query("cat", true, true)), vec![0..3, 16..19]);
    // Non-word query edges impose no boundary constraint.
    assert_eq!(all("a-x b", &query("-x", true, true)), vec![1..3]);
    // A rejected candidate does not consume text.
    assert_eq!(all("aaa aa", &query("aa", true, true)), vec![4..6]);
    // Multibyte letters are word characters.
    assert_eq!(all("éa a", &query("a", true, true)), vec![4..5]);
    assert_eq!(
        all("ıd id", &query("d", true, true)),
        Vec::<Range<usize>>::new()
    );
}

#[test]
fn t037_selection_bounds() {
    // foo=0..3, foo=4..7, foo=8..11
    let text = "foo foo foo";
    let q = query("foo", true, false);
    assert_eq!(scoped(text, &q, 2..9), vec![4..7]);
    assert_eq!(scoped(text, &q, 4..7), vec![4..7]);
    assert_eq!(scoped(text, &q, 0..11), vec![0..3, 4..7, 8..11]);
    assert!(scoped(text, &q, 4..4).is_empty());
    assert!(scoped(text, &q, 4..6).is_empty());

    // Whole-word boundaries look outside the selection.
    let text = "foobar bar";
    assert_eq!(scoped(text, &query("bar", true, false), 3..6), vec![3..6]);
    assert!(scoped(text, &query("bar", true, true), 3..6).is_empty());
    assert_eq!(scoped(text, &query("bar", true, true), 7..10), vec![7..10]);

    // Multibyte selection edges.
    let text = "ğa ğa ğa"; // ğa=0..3, 4..7, 8..11
    assert_eq!(
        scoped(text, &query("Ğa", false, false), 4..11),
        vec![4..7, 8..11]
    );
}

#[test]
fn t037_empty_query() {
    let text = "abc";
    let q = query("", false, false);
    assert!(all(text, &q).is_empty());
    assert!(all("", &q).is_empty());
    assert!(all("", &query("a", false, false)).is_empty());
    for direction in [Direction::Forward, Direction::Backward] {
        assert_eq!(step(text, &q, 0..3, 0, direction, true), None);
        assert_eq!(step(text, &q, 0..3, 3, direction, true), None);
    }
    // Scope is still validated for an empty query.
    assert_eq!(
        find_all("é", &q, 0..1, &Cancellation::default()),
        Err(SearchError::InvalidScope)
    );
}

#[test]
fn t037_wraparound_forward() {
    // öl=0..3, Öl=4..7, öL=8..11
    let text = "öl Öl öL";
    let q = query("öl", false, false);
    let scope = 0..text.len();
    assert_eq!(
        step(text, &q, scope.clone(), 0, Direction::Forward, true),
        Some((0..3, 0, 3, false))
    );
    assert_eq!(
        step(text, &q, scope.clone(), 3, Direction::Forward, true),
        Some((4..7, 1, 3, false))
    );
    assert_eq!(
        step(text, &q, scope.clone(), 7, Direction::Forward, true),
        Some((8..11, 2, 3, false))
    );
    assert_eq!(
        step(text, &q, scope.clone(), 11, Direction::Forward, true),
        Some((0..3, 0, 3, true))
    );
    assert_eq!(
        step(text, &q, scope.clone(), 9, Direction::Forward, true),
        Some((0..3, 0, 3, true))
    );
    assert_eq!(step(text, &q, scope, 11, Direction::Forward, false), None);
}

#[test]
fn t037_wraparound_backward() {
    let text = "öl Öl öL";
    let q = query("öl", false, false);
    let scope = 0..text.len();
    assert_eq!(
        step(text, &q, scope.clone(), 11, Direction::Backward, true),
        Some((8..11, 2, 3, false))
    );
    assert_eq!(
        step(text, &q, scope.clone(), 8, Direction::Backward, true),
        Some((4..7, 1, 3, false))
    );
    assert_eq!(
        step(text, &q, scope.clone(), 4, Direction::Backward, true),
        Some((0..3, 0, 3, false))
    );
    assert_eq!(
        step(text, &q, scope.clone(), 0, Direction::Backward, true),
        Some((8..11, 2, 3, true))
    );
    assert_eq!(
        step(text, &q, scope.clone(), 2, Direction::Backward, true),
        Some((8..11, 2, 3, true))
    );
    assert_eq!(step(text, &q, scope, 0, Direction::Backward, false), None);
}

#[test]
fn t037_wraparound_stays_inside_selection() {
    // ab=0..2, 3..5, 6..8, 9..11
    let text = "ab ab ab ab";
    let q = query("ab", true, false);
    let scope = 3..8;
    assert_eq!(
        step(text, &q, scope.clone(), 8, Direction::Forward, true),
        Some((3..5, 0, 2, true))
    );
    assert_eq!(
        step(text, &q, scope.clone(), 3, Direction::Backward, true),
        Some((6..8, 1, 2, true))
    );
    // `from` outside the scope is clamped into it.
    assert_eq!(
        step(text, &q, scope.clone(), 0, Direction::Forward, false),
        Some((3..5, 0, 2, false))
    );
    assert_eq!(
        step(text, &q, scope.clone(), 11, Direction::Backward, false),
        Some((6..8, 1, 2, false))
    );
    assert_eq!(
        step(text, &q, scope.clone(), 11, Direction::Forward, false),
        None
    );
    assert_eq!(step(text, &q, scope, 0, Direction::Backward, false), None);
}

#[test]
fn t037_single_match_wraps_to_itself() {
    let text = "x needle y";
    let q = query("needle", true, false);
    let scope = 0..text.len();
    assert_eq!(
        step(text, &q, scope.clone(), 8, Direction::Forward, true),
        Some((2..8, 0, 1, true))
    );
    assert_eq!(
        step(text, &q, scope, 2, Direction::Backward, true),
        Some((2..8, 0, 1, true))
    );
}

#[test]
fn t037_results_are_revision_tagged() {
    let text = "one two one";
    let q = query("one", true, false);
    let snapshot = Snapshot::new(version(5), text);
    let cancel = Cancellation::default();

    let tagged = find_all_versioned(snapshot, &q, snapshot.document_scope(), &cancel).unwrap();
    assert_eq!(tagged.len(), 2);
    assert!(tagged.iter().all(|hit| hit.version == version(5)));
    assert!(tagged[0].is_current(version(5)));
    assert!(!tagged[0].is_current(version(6)));
    assert_eq!(tagged[1].range, 8..11);

    let next = find_next(snapshot, &q, 0..text.len(), 3, true, &cancel)
        .unwrap()
        .unwrap();
    assert_eq!(next.version, version(5));
    assert_eq!(next.range, 8..11);
    assert!(!next.is_current(version(6)));

    let previous = find_previous(snapshot, &q, 0..text.len(), 8, true, &cancel)
        .unwrap()
        .unwrap();
    assert_eq!(previous.range, 0..3);
    assert_eq!(previous.version, version(5));
}

#[test]
fn t037_cancellation_is_reported() {
    let cancel = Cancellation::default();
    cancel.cancel();
    let q = query("a", false, false);
    assert_eq!(
        find_all("aaa", &q, 0..3, &cancel),
        Err(SearchError::Cancelled)
    );
    let snapshot = Snapshot::new(version(1), "aaa");
    assert_eq!(
        find_next(snapshot, &q, 0..3, 0, true, &cancel),
        Err(SearchError::Cancelled)
    );

    // Long scans without matches still finish when not cancelled.
    let long = "b".repeat(3 * CANCEL_STRIDE + 7);
    assert!(all(&long, &q).is_empty());
}

#[test]
fn t037_query_text_is_literal() {
    let q = SearchQuery {
        text: "a.b".to_owned(),
        regex: true,
        ..SearchQuery::default()
    };
    assert_eq!(all("axb a.b", &q), vec![4..7]);
    assert_eq!(
        all("x\ny\nx\ny", &query("x\ny", true, false)),
        vec![0..3, 4..7]
    );
}
