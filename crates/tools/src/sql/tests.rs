//! T068 golden and regression tests for Format SQL.

use super::*;
use rustpad_contracts::{DocumentId, Revision};

const VERSION: Version = Version {
    document: DocumentId(68),
    revision: Revision(3),
};

fn snapshot(text: &str, selection: Option<Selection>) -> Snapshot<'_> {
    Snapshot {
        version: VERSION,
        text,
        selection,
    }
}

/// Source text of every token, in order. Formatting may only change the
/// whitespace between them.
fn token_texts(src: &str) -> Vec<&str> {
    tokenize(src)
        .unwrap()
        .iter()
        .map(|t| &src[t.start..t.end])
        .collect()
}

fn apply(text: &str, edit: &Edit) -> String {
    let mut out = text.to_owned();
    out.replace_range(edit.range.clone(), &edit.replacement);
    out
}

/// What the editor's single undo unit does: put the replaced bytes back.
fn undo(after: &str, original: &str, edit: &Edit) -> String {
    let inserted = edit.range.start..edit.range.start + edit.replacement.len();
    let mut restored = after.to_owned();
    restored.replace_range(inserted, &original[edit.range.clone()]);
    restored
}

/// Format through the document entry point and return the new text and the
/// one edit that produced it.
fn format_document(text: &str, selection: Option<Selection>) -> (String, Edit) {
    let outcome = format_sql(&snapshot(text, selection)).unwrap();
    assert_eq!(outcome.status_message(), "Formatted SQL", "{outcome:?}");
    let edit = outcome.into_edit(VERSION).unwrap().expect("an edit");
    (apply(text, &edit), edit)
}

#[allow(clippy::type_complexity)]
const GOLDEN: &[(&str, &str, &[&str])] = &[
    (
        "nested subquery in WHERE",
        "select u.id, u.name from users u where u.id in (select o.user_id from orders o \
         where o.total > 100 and o.status = 'paid') and u.active order by u.name;",
        &[
            "select u.id,",
            "  u.name",
            "from users u",
            "where u.id in (",
            "  select o.user_id",
            "  from orders o",
            "  where o.total > 100",
            "    and o.status = 'paid'",
            ")",
            "  and u.active",
            "order by u.name;",
        ],
    ),
    (
        "CTE, scalar subquery and derived table",
        "WITH recent AS (SELECT id FROM orders WHERE created_at > now() - interval '7 days') \
         SELECT r.id, (SELECT count(*) FROM items i WHERE i.order_id = r.id) AS n \
         FROM recent r JOIN (SELECT id FROM vip) v ON v.id = r.id",
        &[
            "WITH recent AS (",
            "  SELECT id",
            "  FROM orders",
            "  WHERE created_at > now() - interval '7 days'",
            ")",
            "SELECT r.id,",
            "  (",
            "    SELECT count(*)",
            "    FROM items i",
            "    WHERE i.order_id = r.id",
            "  ) AS n",
            "FROM recent r",
            "JOIN (",
            "  SELECT id",
            "  FROM vip",
            ") v ON v.id = r.id",
        ],
    ),
    (
        "joins with modifiers",
        "select * from a left outer join b on a.id = b.id and b.x > 0 inner join c using (id)",
        &[
            "select *",
            "from a",
            "left outer join b on a.id = b.id",
            "  and b.x > 0",
            "inner join c using (id)",
        ],
    ),
    (
        "CASE and BETWEEN keep their AND inline",
        "SELECT CASE WHEN a AND b THEN 1 END AS c FROM t WHERE d BETWEEN 1 AND 5 OR e",
        &[
            "SELECT CASE WHEN a AND b THEN 1 END AS c",
            "FROM t",
            "WHERE d BETWEEN 1 AND 5",
            "  OR e",
        ],
    ),
    (
        "PostgreSQL parameters, casts and operators",
        "select * from t where id = $1 and payload->>'k' = $2::text and tags ?| array['a'] \
         and name = :name and code = ? limit $3",
        &[
            "select *",
            "from t",
            "where id = $1",
            "  and payload->>'k' = $2::text",
            "  and tags ?| array['a']",
            "  and name = :name",
            "  and code = ?",
            "limit $3",
        ],
    ),
    (
        "other placeholder styles",
        "select @id, :name, %(name)s, %s, ?, $1 from t",
        &[
            "select @id,",
            "  :name,",
            "  %(name)s,",
            "  %s,",
            "  ?,",
            "  $1",
            "from t",
        ],
    ),
    (
        "dollar-quoted body is untouched",
        "CREATE  FUNCTION f()\n RETURNS int AS $body$ SELECT  1 ;  $body$\nLANGUAGE sql;",
        &["CREATE FUNCTION f() RETURNS int AS $body$ SELECT  1 ;  $body$ LANGUAGE sql;"],
    ),
    (
        "escaped quotes in literals and identifiers",
        r#"SELECT 'It''s', E'line\'s\n', "Col ""X""", U&'d\0061t\+000061' FROM "My  Table" WHERE note='a  --  b' AND tag = 'x /* y */'"#,
        &[
            r#"SELECT 'It''s',"#,
            r#"  E'line\'s\n',"#,
            r#"  "Col ""X""","#,
            r#"  U&'d\0061t\+000061'"#,
            r#"FROM "My  Table""#,
            r#"WHERE note='a  --  b'"#,
            r#"  AND tag = 'x /* y */'"#,
        ],
    ),
    (
        "comments: header, trailing, block, between statements",
        "-- header comment\nselect a, -- first column\n  /* block\n     comment */ b\n\
         from t /* inline */ where x = 1 -- trailing\n  and y = 2;\n-- between statements\nselect 2;",
        &[
            "-- header comment",
            "select a, -- first column",
            "  /* block",
            "     comment */ b",
            "from t /* inline */",
            "where x = 1 -- trailing",
            "  and y = 2;",
            "",
            "-- between statements",
            "select 2;",
        ],
    ),
    (
        "insert with upsert and returning",
        "insert into t (a, b) values (1, 'x'), (2, 'y') on conflict (a) do update \
         set b = excluded.b returning a;",
        &[
            "insert into t (a, b)",
            "values (1, 'x'),",
            "  (2, 'y')",
            "on conflict (a) do update",
            "set b = excluded.b",
            "returning a;",
        ],
    ),
    (
        "update",
        "update t set a = 1, b = now() where id = $1",
        &["update t", "set a = 1,", "  b = now()", "where id = $1"],
    ),
    (
        "plain statements turning into queries",
        "CREATE VIEW v AS SELECT a FROM t; GRANT SELECT, INSERT ON t TO u;",
        &[
            "CREATE VIEW v AS",
            "SELECT a",
            "FROM t;",
            "",
            "GRANT SELECT, INSERT ON t TO u;",
        ],
    ),
];

#[test]
fn t068_golden_outputs_preserve_tokens_and_are_idempotent() {
    for (name, input, expected) in GOLDEN {
        let expected = expected.join("\n");
        let out = format(input).unwrap_or_else(|d| panic!("{name}: {d}"));
        assert_eq!(out, expected, "{name}");
        assert_eq!(
            token_texts(input),
            token_texts(&out),
            "{name}: only whitespace between tokens may change"
        );
        assert_eq!(format(&out).unwrap(), out, "{name}: idempotent");
    }
}

#[test]
fn t068_document_format_is_one_edit_and_one_undo_restores_exact_input() {
    for (name, input, expected) in GOLDEN {
        let expected = expected.join("\n");
        let document = format!("{input}\n");
        let (after, edit) = format_document(&document, None);
        assert_eq!(
            after,
            format!("{expected}\n"),
            "{name}: trailing newline kept"
        );
        assert_eq!(undo(&after, &document, &edit), document, "{name}: undo");
        // Formatting the result again produces no edit and no undo step.
        let again = format_sql(&snapshot(&after, None)).unwrap();
        assert_eq!(again.status_message(), "SQL is already formatted", "{name}");
        assert_eq!(again.into_edit(VERSION), Ok(None), "{name}");
    }
}

/// `(input, line, column, message fragment)`; every case must fail and
/// leave no output.
const FAILURES: &[(&str, usize, usize, &str)] = &[
    ("SELECT 'abc FROM t", 1, 8, "unterminated string literal"),
    (
        "SELECT \"abc FROM t",
        1,
        8,
        "unterminated quoted identifier",
    ),
    ("SELECT `abc FROM t", 1, 8, "unterminated quoted identifier"),
    (
        "SELECT E'abc\\' FROM t",
        1,
        8,
        "unterminated string literal",
    ),
    ("SELECT 1 /* open", 1, 10, "unterminated block comment"),
    ("SELECT 1 /* a /* b */", 1, 10, "unterminated block comment"),
    (
        "SELECT $fn$ body",
        1,
        8,
        "unterminated dollar-quoted string $fn$",
    ),
    (
        "SELECT 'It\\'s'",
        1,
        11,
        "backslash before a quote is ambiguous",
    ),
    (
        "SELECT \"a\\\"b\"",
        1,
        10,
        "backslash before a quote is ambiguous",
    ),
    ("SELECT * FROM {{ ref('x') }}", 1, 15, "braces"),
    ("# note\nSELECT 1", 1, 1, "'#' comments are MySQL"),
    ("\\copy t FROM 'f'", 1, 1, "psql meta-commands"),
    (
        "DELIMITER //\nCREATE PROCEDURE p() BEGIN SELECT 1; END//",
        1,
        1,
        "DELIMITER",
    ),
    // `$$` is tokenized before the statement check; either way it fails safely.
    (
        "SELECT 1;\ndelimiter $$",
        2,
        11,
        "unterminated dollar-quoted string $$",
    ),
    ("SELECT (1, 2", 1, 8, "unclosed '('"),
    ("SELECT 1)", 1, 9, "unmatched ')'"),
    ("SELECT a[1)", 1, 11, "')' does not match the open '['"),
    ("SELECT a ≥ b", 1, 10, "unsupported character"),
    ("SELECT 1\n  FROM t WHERE x = $", 2, 20, "unexpected '$'"),
];

#[test]
fn t068_failed_format_reports_position_and_produces_nothing() {
    for (input, line, column, fragment) in FAILURES {
        for result in [
            format(input).map(drop),
            SqlFormatter::default().minify(input).map(drop),
            SqlFormatter::default().validate(input),
        ] {
            let diagnostic = result.expect_err(input);
            assert_eq!(
                (diagnostic.line, diagnostic.column),
                (*line, *column),
                "{input}: {diagnostic}"
            );
            assert!(
                diagnostic.message.contains(fragment),
                "{input}: {diagnostic}"
            );
        }
    }
}

#[test]
fn t068_failed_format_in_document_is_rejected_without_edit() {
    let text = "-- report\nSELECT name\n  FROM people WHERE note = 'It\\'s' ;\n";
    for command in Command::ALL {
        let outcome = run_sql(&snapshot(text, None), command).unwrap();
        let SqlOutcome::Rejected { diagnostic, .. } = &outcome else {
            panic!("{command:?}: {outcome:?}");
        };
        // Whole-document coordinates of the backslash.
        assert_eq!((diagnostic.line, diagnostic.column), (3, 31), "{command:?}");
        assert_eq!(outcome.clone().into_edit(VERSION), Ok(None));
    }
    let outcome = format_sql(&snapshot(text, None)).unwrap();
    assert!(outcome
        .status_message()
        .starts_with("Cannot format SQL: line 3, column 31: unsupported: a backslash"));

    // A selection that starts inside a string literal is refused, in
    // document coordinates, rather than reinterpreting the rest.
    let text = "first line\nselect 'x\nend";
    let start = text.find("select").unwrap();
    let outcome = format_sql(&snapshot(text, Some(start..start + 9))).unwrap();
    assert_eq!(
        outcome.status_message(),
        "Cannot format SQL: line 2, column 8: unterminated string literal"
    );
    assert_eq!(outcome.into_edit(VERSION), Ok(None));
}

#[test]
fn t068_selection_keeps_surrounding_bytes_and_line_prefix() {
    let text =
        "fn q() -> &'static str {\n    r\"\n    SELECT a, b FROM t WHERE x = $1\n    \"\n}\n";
    let line_start = text.find("    SELECT").unwrap();
    let end = text.find("$1").unwrap() + 2;
    let (after, edit) = format_document(text, Some(line_start..end));
    assert_eq!(
        after,
        "fn q() -> &'static str {\n    r\"\n    SELECT a,\n      b\n    FROM t\n    WHERE x = $1\n    \"\n}\n"
    );
    // The leading indentation stays outside the edit; everything outside the
    // edited range is byte-identical.
    assert_eq!(edit.range.start, line_start + 4);
    assert_eq!(&after[..edit.range.start], &text[..edit.range.start]);
    assert_eq!(
        &after[edit.range.start + edit.replacement.len()..],
        &text[edit.range.end..]
    );
    assert_eq!(undo(&after, text, &edit), text);
    // Reformatting the replaced range is stable.
    let replaced = edit.range.start..edit.range.start + edit.replacement.len();
    let again = format_sql(&snapshot(&after, Some(replaced))).unwrap();
    assert_eq!(again.into_edit(VERSION), Ok(None));
}

#[test]
fn t068_line_endings_bom_and_cursor() {
    // CRLF document: introduced breaks use CRLF, the final CRLF is kept.
    let (after, _) = format_document("SELECT a,b FROM t\r\n", None);
    assert_eq!(after, "SELECT a,\r\n  b\r\nFROM t\r\n");

    // A collapsed cursor targets the whole document; the BOM stays first.
    let text = "\u{feff}select a,b from t\n";
    let (after, edit) = format_document(text, Some(5..5));
    assert_eq!(after, "\u{feff}select a,\n  b\nfrom t\n");
    assert_eq!(undo(&after, text, &edit), text);
    assert_eq!(
        format("\u{feff}select 1").unwrap(),
        "\u{feff}select 1",
        "the formatter keeps a BOM in place"
    );

    // Bare LF inside a string is not rewritten in a CRLF document.
    let text = "select 'a\nb' ,x\r\n";
    let (after, _) = format_document(text, None);
    assert_eq!(after, "select 'a\nb',\n  x\r\n");
}

#[test]
fn t068_guards_empty_targets_and_stale_results() {
    let empty = format_sql(&snapshot("  \n\t", None)).unwrap();
    assert!(matches!(empty, SqlOutcome::Empty { .. }));
    assert_eq!(empty.status_message(), "No SQL to format");
    assert_eq!(empty.into_edit(VERSION), Ok(None));

    let text = "şselect 1";
    assert_eq!(
        format_sql(&snapshot(text, Some(1..3))),
        Err(CommandError::InvalidSelection)
    );
    assert_eq!(
        format_sql(&snapshot(text, Some(2..99))),
        Err(CommandError::InvalidSelection)
    );

    let outcome = format_sql(&snapshot("select a,b from t", None)).unwrap();
    let stale = Version {
        revision: Revision(4),
        ..VERSION
    };
    assert_eq!(
        outcome.clone().into_edit(stale),
        Err(CommandError::StaleRevision)
    );
    let other = Version {
        document: DocumentId(69),
        ..VERSION
    };
    assert_eq!(
        outcome.clone().into_edit(other),
        Err(CommandError::WrongDocument)
    );
    assert!(outcome.into_edit(VERSION).unwrap().is_some());

    // Validation never edits.
    let valid = run_sql(&snapshot("select a,b from t", None), Command::Validate).unwrap();
    assert!(matches!(valid, SqlOutcome::Applied { changed: false, .. }));
    assert_eq!(valid.into_edit(VERSION), Ok(None));
}

#[test]
fn t068_size_limit_is_checked_before_parsing() {
    let mut big = "select 1;\n".repeat(MAX_INPUT_BYTES / 10 + 1);
    big.push('\'');
    assert!(big.len() > MAX_INPUT_BYTES);
    let diagnostic = format(&big).unwrap_err();
    assert_eq!((diagnostic.line, diagnostic.column), (1, 1));
    assert!(diagnostic.message.contains("larger than 4 MiB"));
    let outcome = format_sql(&snapshot(&big, None)).unwrap();
    assert!(matches!(outcome, SqlOutcome::Rejected { .. }));
    assert_eq!(outcome.into_edit(VERSION), Ok(None));
}

/// Regression: a line comment must never swallow the code that followed it
/// on the next line, in either layout.
#[test]
fn t068_line_comment_never_absorbs_following_code() {
    let input = "select f(a -- note\n, b), c -- tail\nfrom t";
    let pretty = format(input).unwrap();
    assert_eq!(pretty, "select f(a -- note\n  , b),\n  c -- tail\nfrom t");
    let compact = SqlFormatter::default().minify(input).unwrap();
    assert_eq!(compact, "select f(a -- note\n, b), c -- tail\nfrom t");
    for out in [&pretty, &compact] {
        assert_eq!(token_texts(input), token_texts(out));
        for line in out.lines() {
            if let Some(at) = line.find("--") {
                // Nothing but the comment itself after `--`.
                assert!(line[at..].starts_with("-- "), "{out:?}");
                assert!(!line[at..].contains(','), "{out:?}");
            }
        }
    }
}

#[test]
fn t068_minify_joins_lines_but_keeps_comments_safe() {
    let input = "SELECT a,\n  b -- c\nFROM t;\n\nSELECT (\n  SELECT 1\n)";
    let out = SqlFormatter::default().minify(input).unwrap();
    assert_eq!(out, "SELECT a, b -- c\nFROM t; SELECT (SELECT 1)");
    assert_eq!(token_texts(input), token_texts(&out));
    let outcome = run_sql(&snapshot(input, None), Command::Minify).unwrap();
    assert_eq!(outcome.status_message(), "Minified SQL");
}

#[test]
fn t068_already_formatted_comment_layout_is_stable() {
    let text = "select a\n-- pick source\nfrom t\nwhere x = 1\n  /* both */\n  and y = 2";
    assert_eq!(format(text).unwrap(), text);
    let outcome = format_sql(&snapshot(text, None)).unwrap();
    assert!(matches!(
        outcome,
        SqlOutcome::Applied { changed: false, .. }
    ));
}

#[test]
fn t068_tokenizer_keeps_operators_placeholders_and_literals_whole() {
    let src = "x::int a:=b ?| ?& ? :n @v %(k)s %s 5%3 $1 $q$ a'b $q$ E'\\\\' N'n' B'01' \
               X'ff' U&\"i\" `b``t` a.b 1.5e-3 .5 0xE-1 /*c*/ <-> a=--c";
    assert_eq!(
        token_texts(src),
        [
            "x",
            "::",
            "int",
            "a",
            ":=",
            "b",
            "?|",
            "?&",
            "?",
            ":n",
            "@v",
            "%(k)s",
            "%s",
            "5",
            "%",
            "3",
            "$1",
            "$q$ a'b $q$",
            "E'\\\\'",
            "N'n'",
            "B'01'",
            "X'ff'",
            "U&\"i\"",
            "`b``t`",
            "a",
            ".",
            "b",
            "1.5e-3",
            ".5",
            "0xE",
            "-",
            "1",
            "/*c*/",
            "<->",
            "a",
            "=",
            "--c",
        ]
    );
}
