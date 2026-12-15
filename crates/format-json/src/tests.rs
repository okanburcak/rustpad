use super::*;

fn check(input: &str, expected: &str) {
    validate(input).unwrap();
    let pretty = pretty_print(input).unwrap();
    assert_eq!(pretty, expected);
    assert_eq!(pretty_print(&pretty).unwrap(), pretty);
}

#[test]
fn t004_nested_arrays_and_objects() {
    check(
        r#" {"z":[true,{"a": [ ]},null], "a":{ }} "#,
        r#"{
  "z": [
    true,
    {
      "a": []
    },
    null
  ],
  "a": {}
}"#,
    );
    check("\u{feff}[\r\n1,2]", "\u{feff}[\r\n  1,\r\n  2\r\n]");
}

#[test]
fn t004_duplicate_keys_turkish_and_literal_spelling() {
    check(
        r#"{"İğne":"Çığ, şüphe \" \\ \/ \u00Fc","İğne":123456789012345678901234567890,"\u0061":-0.0100E+007}"#,
        r#"{
  "İğne": "Çığ, şüphe \" \\ \/ \u00Fc",
  "İğne": 123456789012345678901234567890,
  "\u0061": -0.0100E+007
}"#,
    );
}

#[test]
fn t004_top_level_scalars() {
    for s in [
        "true",
        "false",
        "null",
        "-0",
        "1e-9999",
        r#""\b\f\n\r\t\uD83D\uDE00""#,
    ] {
        check(&format!(" \t{s}\n"), s);
    }
}

#[test]
fn t004_invalid_locations_count_unicode_scalars() {
    for (input, line, column) in [
        ("{\r\n  \"ç😀\": ]}", 2, 9),
        ("[1,]", 1, 4),
        ("{\"a\" 1}", 1, 6),
        ("[\rtrue", 2, 5),
        (r#""ş\u12X4""#, 1, 7),
        ("[1e+]", 1, 5),
    ] {
        let err = validate(input).unwrap_err();
        assert_eq!((err.line, err.column), (line, column), "{input}");
        assert!(!err.message.is_empty());
        assert_eq!(pretty_print(input).unwrap_err(), err);
    }
}

#[test]
fn t004_malformed_input() {
    for input in [
        "",
        " ",
        "01",
        "-",
        "+1",
        "1.",
        "NaN",
        "1e",
        "tru",
        "false null",
        "[1 2]",
        "{x:1}",
        "{\"x\":1,}",
        "[}",
        "\"abc",
        "\"a\nb\"",
        r#""\q""#,
        "/* */1",
        "\u{a0}0",
    ] {
        assert!(validate(input).is_err(), "{input:?}");
        assert!(pretty_print(input).is_err(), "{input:?}");
    }
}

#[test]
fn t004_deep_validation_uses_explicit_stack() {
    let input = format!("{}0{}", "[".repeat(20000), "]".repeat(20000));
    validate(&input).unwrap();
    assert!(validate(&input[1..]).is_err());
}
