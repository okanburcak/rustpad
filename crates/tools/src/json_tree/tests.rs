use super::*;
use rustpad_contracts::Revision;

const DOC: DocumentId = DocumentId(67);

/// Nested arrays and repeated keys. The second `"tag"` is at line 3, column 27.
const NESTED: &str = "{\n  \"items\": [\n    {\"id\": 1, \"tag\": \"a\", \"tag\": \"b\"},\n    [1.50e+2, true]\n  ],\n  \"items\": {\"tag\": \"z\"}\n}\n";

fn version(revision: u64) -> Version {
    Version {
        document: DOC,
        revision: Revision(revision),
    }
}

fn snap(text: &str, revision: u64, selection: Option<Selection>) -> Snapshot<'_> {
    Snapshot {
        version: version(revision),
        text,
        selection,
    }
}

fn key(name: &str, occurrence: usize) -> Segment {
    Segment::Key {
        name: name.into(),
        occurrence,
    }
}

fn second_tag() -> Vec<Segment> {
    vec![key("items", 1), Segment::Index(0), key("tag", 2)]
}

fn row<'a>(rows: &'a [Row], path: &str) -> &'a Row {
    rows.iter()
        .find(|r| r.path == path)
        .unwrap_or_else(|| panic!("no row {path}: {rows:#?}"))
}

#[test]
fn t067_repeated_key_navigates_to_exact_occurrence() {
    let mut model = JsonTreeModel::new();
    assert_eq!(
        model.open(&snap(NESTED, 1, None)),
        Ok(Refresh::Built { nodes: 11 })
    );
    let node = model.find(&second_tag()).unwrap();
    let nav = model.navigate(node, version(1)).unwrap();
    assert_eq!(&NESTED[nav.select.clone()], "\"tag\": \"b\"");
    assert_eq!(nav.select.start, NESTED.find("\"tag\": \"b\"").unwrap());
    assert_eq!(&NESTED[nav.value.clone()], "\"b\"");
    assert_eq!(&NESTED[nav.key.clone().unwrap()], "\"tag\"");
    assert_eq!((nav.location.line, nav.location.column), (3, 27));
    assert_eq!(nav.location.byte, nav.select.start);

    // The first occurrence is a different range.
    let first = model
        .find(&[key("items", 1), Segment::Index(0), key("tag", 1)])
        .unwrap();
    let first = model.navigate(first, version(1)).unwrap();
    assert_eq!(&NESTED[first.select.clone()], "\"tag\": \"a\"");
    assert!(first.select.end < nav.select.start);

    // Repeated top-level keys with different types.
    let items2 = model.find(&[key("items", 2)]).unwrap();
    let items2 = model.navigate(items2, version(1)).unwrap();
    assert_eq!(
        &NESTED[items2.select.clone()],
        "\"items\": {\"tag\": \"z\"}"
    );
    assert_eq!((items2.location.line, items2.location.column), (6, 3));

    // Array items and the root select their values only.
    let number = model
        .find(&[key("items", 1), Segment::Index(1), Segment::Index(0)])
        .unwrap();
    let number = model.navigate(number, version(1)).unwrap();
    assert_eq!(&NESTED[number.select.clone()], "1.50e+2");
    assert_eq!(number.key, None);
    let root = model.navigate(model.root().unwrap(), version(1)).unwrap();
    assert_eq!(root.select, 0..NESTED.len() - 1);
    assert_eq!(model.selected(), model.root());
}

#[test]
fn t067_rows_show_key_type_value_and_location() {
    let mut model = JsonTreeModel::new();
    model.open(&snap(NESTED, 1, None)).unwrap();
    let rows = model.rows();
    // Only the root is expanded at first.
    assert_eq!(rows.len(), 3);
    let root = row(&rows, "$");
    assert_eq!(
        (
            root.key_label(),
            root.type_label(),
            root.value.as_str(),
            root.location_label()
        ),
        (
            "(root)".to_owned(),
            "object",
            "{2 members}",
            "1:1".to_owned()
        )
    );
    assert!(root.expandable && root.expanded);
    let items1 = row(&rows, "$.items#1");
    assert_eq!(
        (
            items1.key_label(),
            items1.type_label(),
            items1.value.as_str(),
            items1.location_label()
        ),
        (
            "\"items\" (1 of 2)".to_owned(),
            "array",
            "[2 items]",
            "2:3".to_owned()
        )
    );
    assert!(items1.expandable && !items1.expanded);
    let items2 = row(&rows, "$.items#2");
    assert_eq!(
        (
            items2.key_label(),
            items2.value.as_str(),
            items2.location_label()
        ),
        (
            "\"items\" (2 of 2)".to_owned(),
            "{1 member}",
            "6:3".to_owned()
        )
    );

    let items1 = items1.node;
    assert_eq!(model.set_expanded(items1, true), Ok(true));
    let first = model.find(&[key("items", 1), Segment::Index(0)]).unwrap();
    assert_eq!(model.toggle(first), Ok(true));
    let rows = model.rows();
    let paths: Vec<_> = rows.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(
        paths,
        [
            "$",
            "$.items#1",
            "$.items#1[0]",
            "$.items#1[0].id",
            "$.items#1[0].tag#1",
            "$.items#1[0].tag#2",
            "$.items#1[1]",
            "$.items#2",
        ]
    );
    let tag2 = row(&rows, "$.items#1[0].tag#2");
    assert_eq!(
        (
            tag2.key_label(),
            tag2.type_label(),
            tag2.value.as_str(),
            tag2.location_label()
        ),
        (
            "\"tag\" (2 of 2)".to_owned(),
            "string",
            "b",
            "3:27".to_owned()
        )
    );
    assert_eq!(tag2.depth, 3);
    assert!(!tag2.expandable);
    let array = row(&rows, "$.items#1[1]");
    assert_eq!(
        (array.key_label(), array.index),
        ("[1]".to_owned(), Some(1))
    );
    model.expand_all(model.root().unwrap()).unwrap();
    let rows = model.rows();
    assert_eq!(rows.len(), 11);
    assert_eq!(row(&rows, "$.items#1[1][0]").value, "1.50e+2");
    assert_eq!(row(&rows, "$.items#1[1][1]").type_label(), "boolean");
    model.collapse_all();
    assert_eq!(model.rows().len(), 3);
}

#[test]
fn t067_expanding_never_edits_or_needs_a_revision() {
    let original = NESTED.to_owned();
    let text = original.clone();
    let mut model = JsonTreeModel::new();
    model.open(&snap(&text, 1, None)).unwrap();
    let before = (model.version(), model.node_count(), model.status_message());
    let root = model.root().unwrap();
    model.expand_all(root).unwrap();
    for row in model.rows() {
        // Scalars are not expandable and report so without failing.
        assert_eq!(model.toggle(row.node), Ok(row.expandable));
        assert_eq!(model.toggle(row.node), Ok(row.expandable));
    }
    model.collapse_all();
    // Expansion is panel state only: same text, version, tree and status,
    // and no new tree generation (existing node references stay valid).
    assert_eq!(text, original);
    assert_eq!(
        (model.version(), model.node_count(), model.status_message()),
        before
    );
    assert_eq!(model.set_expanded(root, true), Ok(true));
    // The editor moving on does not block expansion, but navigation waits
    // for a refresh.
    assert_eq!(model.set_expanded(root, false), Ok(true));
    assert_eq!(
        model.navigate(root, version(2)),
        Err(CommandError::StaleRevision)
    );
    assert_eq!(model.selected(), None);
}

#[test]
fn t067_invalid_document_shows_diagnostic() {
    let mut model = JsonTreeModel::new();
    let text = "{\n  \"a\": 1,\n}";
    let Ok(Refresh::Invalid(diagnostic)) = model.open(&snap(text, 1, None)) else {
        panic!("accepted invalid JSON");
    };
    assert_eq!((diagnostic.line, diagnostic.column), (3, 1));
    assert_eq!(model.diagnostic(), Some(&diagnostic));
    assert!(model
        .status_message()
        .starts_with("Invalid JSON: line 3, column 1: "));
    assert!(model.rows().is_empty());
    assert_eq!(model.root(), None);
    assert_eq!(
        model.navigate_selected(version(1)),
        Err(CommandError::Diagnostic(diagnostic))
    );

    // A selected fragment reports whole-document coordinates.
    let log = "line one\nERR payload {\"id\":7,} end";
    let start = log.find('{').unwrap();
    let selection = Some(start..log.find(" end").unwrap());
    let Ok(Refresh::Invalid(diagnostic)) = model.open(&snap(log, 1, selection)) else {
        panic!("accepted invalid fragment");
    };
    assert_eq!((diagnostic.line, diagnostic.column), (2, 21));

    // Empty documents are invalid, not panics.
    assert!(matches!(
        model.open(&snap("", 2, None)),
        Ok(Refresh::Invalid(_))
    ));
    assert!(matches!(
        model.open(&snap(" \r\n", 3, None)),
        Ok(Refresh::Invalid(_))
    ));
}

#[test]
fn t067_refresh_on_revision_changes_keeps_expansion_and_selection() {
    let mut model = JsonTreeModel::new();
    model.open(&snap(NESTED, 1, None)).unwrap();
    let old = model.find(&second_tag()).unwrap();
    model
        .set_expanded(model.find(&[key("items", 1)]).unwrap(), true)
        .unwrap();
    model
        .set_expanded(
            model.find(&[key("items", 1), Segment::Index(0)]).unwrap(),
            true,
        )
        .unwrap();
    model.navigate(old, version(1)).unwrap();
    assert_eq!(
        model.refresh(&snap(NESTED, 1, None), None),
        Ok(Refresh::Unchanged)
    );

    // An edit before the node moves its text.
    let edited = NESTED.replacen("{\n", "{\n  \"new\": 0,\n", 1);
    assert_eq!(
        model.navigate(old, version(2)),
        Err(CommandError::StaleRevision)
    );
    assert_eq!(
        model.refresh(&snap(&edited, 2, None), None),
        Ok(Refresh::Built { nodes: 12 })
    );
    // References into the previous tree are stale even at the new revision.
    assert_eq!(
        model.navigate(old, version(2)),
        Err(CommandError::StaleRevision)
    );
    // Retry by remembered path selects the same occurrence in the new text.
    let nav = model.navigate_selected(version(2)).unwrap().unwrap();
    assert_eq!(nav.select.start, edited.find("\"tag\": \"b\"").unwrap());
    assert_eq!((nav.location.line, nav.location.column), (4, 27));
    assert!(model.rows().iter().any(|r| r.path == "$.items#1[0].tag#2"));

    // An invalid intermediate edit shows a diagnostic and blocks navigation
    // but keeps the remembered state.
    let broken = edited.replacen("\"b\"}", "\"b\"", 1);
    assert!(matches!(
        model.refresh(&snap(&broken, 3, None), None),
        Ok(Refresh::Invalid(_))
    ));
    assert!(model.rows().is_empty());
    assert!(matches!(
        model.navigate_selected(version(3)),
        Err(CommandError::Diagnostic(_))
    ));
    assert_eq!(model.selected_path(), Some(&second_tag()[..]));

    // Undo restores the text at a new revision; the tree, expansion and
    // selection come back.
    assert_eq!(
        model.refresh(&snap(&edited, 4, None), None),
        Ok(Refresh::Built { nodes: 12 })
    );
    let rows = model.rows();
    assert!(row(&rows, "$.items#1[0].tag#2").location_label() == "4:27");
    assert_eq!(model.selected(), model.find(&second_tag()));
    let again = model.navigate_selected(version(4)).unwrap().unwrap();
    assert_eq!(again.select, nav.select);

    // Deleting the selected member leaves nothing to navigate to.
    let removed = edited.replacen(", \"tag\": \"b\"", "", 1);
    model.refresh(&snap(&removed, 5, None), None).unwrap();
    assert_eq!(model.navigate_selected(version(5)), Ok(None));
}

/// Regression: navigation moves the editor selection, so a refresh must not
/// treat that selection as a new scope and shrink the tree to one node.
#[test]
fn t067_refresh_ignores_selection_created_by_navigation() {
    let mut model = JsonTreeModel::new();
    model.open(&snap(NESTED, 1, None)).unwrap();
    let nav = model
        .navigate(model.find(&second_tag()).unwrap(), version(1))
        .unwrap();
    // The GTK thread selects the text; the user then types elsewhere.
    let edited = format!("{NESTED} ");
    let snapshot = snap(&edited, 2, Some(nav.select.clone()));
    assert_eq!(
        model.refresh(&snapshot, None),
        Ok(Refresh::Built { nodes: 11 })
    );
    assert_eq!(model.scope(), &Scope::Document);
    assert_eq!(model.rows()[0].path, "$");
    assert_eq!(model.rows()[0].value, "{2 members}");
    // Reopening deliberately with a selection does scope to it.
    let Ok(Refresh::Built { nodes: 1 }) = model.open(&snap(&edited, 2, Some(nav.value.clone())))
    else {
        panic!("selection scope not applied");
    };
    assert_eq!(model.scope(), &Scope::Range(nav.value.clone()));
}

#[test]
fn t067_selection_scope_uses_document_coordinates() {
    let text = "start\r\nINFO body: {\"id\": 7, \"id\": 8}\r\nende ş\r\n";
    let start = text.find('{').unwrap();
    let end = text.find("\r\nende").unwrap();
    let mut model = JsonTreeModel::new();
    assert_eq!(
        model.open(&snap(text, 1, Some(start..end))),
        Ok(Refresh::Built { nodes: 3 })
    );
    assert_eq!(model.rows()[0].location_label(), "2:12");
    let nav = model
        .navigate(model.find(&[key("id", 2)]).unwrap(), version(1))
        .unwrap();
    assert_eq!(&text[nav.select.clone()], "\"id\": 8");
    assert_eq!((nav.location.line, nav.location.column), (2, 22));

    // The caller tracks the range across an edit before it.
    let shifted = format!("X{text}");
    let scope = Scope::Range(start + 1..end + 1);
    assert_eq!(
        model.refresh(&snap(&shifted, 2, None), Some(scope)),
        Ok(Refresh::Built { nodes: 3 })
    );
    let nav = model.navigate_selected(version(2)).unwrap().unwrap();
    assert_eq!(&shifted[nav.select.clone()], "\"id\": 8");
    assert_eq!(nav.select.start, shifted.find("\"id\": 8").unwrap());

    // A range that splits a character or leaves the text is rejected and the
    // model keeps its state (navigation is then reported as stale).
    let s = shifted.find('ş').unwrap();
    assert_eq!(
        model.refresh(&snap(&shifted, 3, None), Some(Scope::Range(s + 1..s + 2))),
        Err(CommandError::InvalidSelection)
    );
    assert_eq!(
        model.open(&snap(&shifted, 3, Some(0..shifted.len() + 1))),
        Err(CommandError::InvalidSelection)
    );
    assert_eq!(model.version(), Some(version(2)));
    assert_eq!(
        model.navigate_selected(version(3)),
        Err(CommandError::StaleRevision)
    );
}

#[test]
fn t067_other_documents_are_rejected_or_reset() {
    let mut model = JsonTreeModel::new();
    model.open(&snap(NESTED, 1, None)).unwrap();
    model.expand_all(model.root().unwrap()).unwrap();
    model
        .navigate(model.find(&second_tag()).unwrap(), version(1))
        .unwrap();
    let other = Version {
        document: DocumentId(68),
        revision: Revision(1),
    };
    let foreign = Snapshot {
        version: other,
        text: "[1]",
        selection: None,
    };
    assert_eq!(
        model.refresh(&foreign, None),
        Err(CommandError::WrongDocument)
    );
    assert_eq!(
        model.navigate(model.root().unwrap(), other),
        Err(CommandError::WrongDocument)
    );
    assert_eq!(model.version(), Some(version(1)));
    assert_eq!(model.open(&foreign), Ok(Refresh::Built { nodes: 2 }));
    assert_eq!(model.selected_path(), None);
    assert_eq!(model.rows().len(), 2);
    // A fresh model has nothing to navigate.
    let mut empty = JsonTreeModel::default();
    assert_eq!(
        empty.navigate_selected(version(1)),
        Err(CommandError::StaleRevision)
    );
    assert_eq!(empty.status_message(), "No JSON tree");
}

#[test]
fn t067_previews_are_bounded_single_line_and_lossless() {
    let long = "ş".repeat(5000);
    let text = format!(
        "{{\"k\\nx\": \"a\\tb\\u0001\", \"long\": \"{long}\", \"emoji\": \"\\ud83d\\ude00\", \"lone\": \"\\ud800\", \"n\": -0.0e-0}}"
    );
    let mut model = JsonTreeModel::new();
    model.open(&snap(&text, 1, None)).unwrap();
    let rows = model.rows();
    assert_eq!(rows[1].key_label(), "\"k\\nx\"");
    assert_eq!(rows[1].value, "a\\tb\\u0001");
    assert_eq!(rows[2].value, format!("{}…", "ş".repeat(PREVIEW_CHARS)));
    assert_eq!(rows[3].value, "😀");
    assert_eq!(rows[4].value, "\\uD800");
    assert_eq!(rows[5].value, "-0.0e-0");
    assert_eq!(rows[5].type_label(), "number");
}

#[test]
fn t067_size_limits_produce_a_diagnostic() {
    let mut model = JsonTreeModel::with_limits(Limits {
        max_bytes: 8,
        max_nodes: 100,
    });
    let Ok(Refresh::Invalid(diagnostic)) = model.open(&snap("[1, 2, 3, 4]", 1, None)) else {
        panic!("size limit ignored");
    };
    assert!(diagnostic.message.contains("too large"));
    let mut model = JsonTreeModel::with_limits(Limits {
        max_bytes: 1000,
        max_nodes: 2,
    });
    let Ok(Refresh::Invalid(diagnostic)) = model.open(&snap("x [1,\n 2]", 1, Some(2..9))) else {
        panic!("node limit ignored");
    };
    assert_eq!((diagnostic.line, diagnostic.column), (2, 2));
}

#[test]
fn t067_bom_counts_as_a_column() {
    let text = "\u{feff}{\"a\": [true]}";
    let mut model = JsonTreeModel::new();
    model.open(&snap(text, 1, None)).unwrap();
    assert_eq!(model.rows()[0].location_label(), "1:2");
    let nav = model.navigate(model.root().unwrap(), version(1)).unwrap();
    assert_eq!(&text[nav.select], "{\"a\": [true]}");
}
