use super::*;
use rustpad_contracts::{DocumentId, Revision, Selection};

const S: EpochUnit = EpochUnit::Seconds;
const MS: EpochUnit = EpochUnit::Milliseconds;

/// Synthetic zone: +02:00 in winter, +03:00 between the 2024 changes.
const SPRING: i64 = 1_711_846_800; // 2024-03-31T01:00:00Z
const AUTUMN: i64 = 1_729_990_800; // 2024-10-27T01:00:00Z

fn synthetic_local(epoch_seconds: i64) -> Option<i32> {
    Some(if (SPRING..AUTUMN).contains(&epoch_seconds) {
        10_800
    } else {
        7_200
    })
}

fn plus3() -> Zone {
    Zone::Fixed(UtcOffset::parse("+03:00").unwrap())
}

fn to_ts(input: &str, unit: EpochUnit, zone: Zone) -> Result<String, TimestampError> {
    epoch_to_timestamp(input, Some(unit), zone, &NoLocalOffsets)
}

fn to_epoch(input: &str, unit: Option<EpochUnit>) -> Result<String, TimestampError> {
    timestamp_to_epoch(input, unit, None, &NoLocalOffsets)
}

fn version(revision: u64) -> Version {
    Version {
        document: DocumentId(74),
        revision: Revision(revision),
    }
}

fn snapshot(text: &str, selection: Option<Selection>) -> Snapshot<'_> {
    Snapshot {
        version: version(3),
        text,
        selection,
    }
}

fn apply(text: &str, edit: Edit) -> String {
    let mut out = text.to_owned();
    out.replace_range(edit.range, &edit.replacement);
    out
}

fn position(error: &TimestampError) -> (usize, usize) {
    let d = error.diagnostic().expect("diagnostic");
    (d.line, d.column)
}

#[test]
fn t074_zero_in_both_units_and_zones() {
    assert_eq!(to_ts("0", S, Zone::Utc).unwrap(), "1970-01-01T00:00:00Z");
    assert_eq!(
        to_ts("0", MS, Zone::Utc).unwrap(),
        "1970-01-01T00:00:00.000Z"
    );
    assert_eq!(to_ts("-0", S, Zone::Utc).unwrap(), "1970-01-01T00:00:00Z");
    assert_eq!(to_ts("0", S, plus3()).unwrap(), "1970-01-01T03:00:00+03:00");
    let zero_offset = Zone::Fixed(UtcOffset::ZERO);
    assert_eq!(
        to_ts("0", S, zero_offset).unwrap(),
        "1970-01-01T00:00:00+00:00"
    );
    assert_eq!(to_epoch("1970-01-01T00:00:00Z", None).unwrap(), "0");
    assert_eq!(to_epoch("1970-01-01T00:00:00.000Z", None).unwrap(), "0");
    assert_eq!(
        to_epoch("1970-01-01T03:00:00+03:00", Some(MS)).unwrap(),
        "0"
    );
    assert_eq!(to_epoch("1970-01-01T00:00:00-00:00", None).unwrap(), "0");
}

#[test]
fn t074_negative_epochs() {
    assert_eq!(to_ts("-1", S, Zone::Utc).unwrap(), "1969-12-31T23:59:59Z");
    assert_eq!(
        to_ts("-1", MS, Zone::Utc).unwrap(),
        "1969-12-31T23:59:59.999Z"
    );
    assert_eq!(
        to_ts("-86400", S, Zone::Utc).unwrap(),
        "1969-12-31T00:00:00Z"
    );
    assert_eq!(
        to_ts("-1234567890", S, Zone::Utc).unwrap(),
        "1930-11-18T00:28:30Z"
    );
    assert_eq!(
        to_ts("-1", MS, plus3()).unwrap(),
        "1970-01-01T02:59:59.999+03:00"
    );
    // Negative decimal seconds keep millisecond precision both ways.
    assert_eq!(
        to_ts("-1.5", S, Zone::Utc).unwrap(),
        "1969-12-31T23:59:58.500Z"
    );
    assert_eq!(
        to_epoch("1969-12-31T23:59:58.500Z", Some(S)).unwrap(),
        "-1.500"
    );
    assert_eq!(
        to_epoch("1969-12-31T23:59:59.500Z", Some(S)).unwrap(),
        "-0.500"
    );
    assert_eq!(to_epoch("1969-12-31T23:59:58.500Z", None).unwrap(), "-1500");
    assert_eq!(
        to_epoch("1930-11-18T00:28:30Z", None).unwrap(),
        "-1234567890"
    );
    // The RFC 3339 range bounds.
    assert_eq!(
        to_ts(&MIN_EPOCH_SECONDS.to_string(), S, Zone::Utc).unwrap(),
        "0001-01-01T00:00:00Z"
    );
    assert_eq!(
        to_ts(&MAX_EPOCH_SECONDS.to_string(), S, Zone::Utc).unwrap(),
        "9999-12-31T23:59:59Z"
    );
    assert_eq!(
        to_ts("253402300799999", MS, Zone::Utc).unwrap(),
        "9999-12-31T23:59:59.999Z"
    );
    assert!(matches!(
        to_ts(&(MIN_EPOCH_SECONDS - 1).to_string(), S, Zone::Utc),
        Err(TimestampError::OutOfRange(_))
    ));
    assert!(matches!(
        to_ts("253402300800", S, Zone::Utc),
        Err(TimestampError::OutOfRange(_))
    ));
    // In range as UTC but year 0000 once shifted west.
    let west = Zone::Fixed(UtcOffset::parse("-03:00").unwrap());
    assert!(matches!(
        to_ts(&MIN_EPOCH_SECONDS.to_string(), S, west),
        Err(TimestampError::OutOfRange(_))
    ));
}

#[test]
fn t074_millisecond_precision() {
    assert_eq!(
        to_ts("1700000000123", MS, Zone::Utc).unwrap(),
        "2023-11-14T22:13:20.123Z"
    );
    assert_eq!(
        to_ts("1700000000.123", S, Zone::Utc).unwrap(),
        "2023-11-14T22:13:20.123Z"
    );
    assert_eq!(
        to_ts("1.2", S, Zone::Utc).unwrap(),
        "1970-01-01T00:00:01.200Z"
    );
    assert_eq!(
        to_ts("1.230000", S, Zone::Utc).unwrap(),
        "1970-01-01T00:00:01.230Z"
    );
    assert_eq!(
        to_epoch("2023-11-14T22:13:20.123Z", None).unwrap(),
        "1700000000123"
    );
    assert_eq!(
        to_epoch("2023-11-14T22:13:20.123Z", Some(S)).unwrap(),
        "1700000000.123"
    );
    // A seconds timestamp converted to milliseconds is exact.
    assert_eq!(
        to_epoch("2023-11-14T22:13:20Z", Some(MS)).unwrap(),
        "1700000000000"
    );
    // Fractions are padded, and trailing zero digits beyond ms are accepted.
    assert_eq!(to_epoch("1970-01-01T00:00:00.1Z", None).unwrap(), "100");
    assert_eq!(
        to_epoch("1970-01-01T00:00:00.120000000Z", None).unwrap(),
        "120"
    );
    // Finer precision is refused, never truncated.
    let error = to_epoch("1970-01-01T00:00:00.1234Z", None).unwrap_err();
    assert!(matches!(error, TimestampError::InvalidInput(_)));
    assert_eq!(position(&error), (1, 24));
    let error = to_ts("1.2345", S, Zone::Utc).unwrap_err();
    assert!(error.to_string().contains("finer than milliseconds"));
    assert_eq!(position(&error), (1, 6));
}

#[test]
fn t074_explicit_plus_three_offset() {
    assert_eq!(
        to_ts("1700000000123", MS, plus3()).unwrap(),
        "2023-11-15T01:13:20.123+03:00"
    );
    assert_eq!(
        to_ts("1700000000", S, plus3()).unwrap(),
        "2023-11-15T01:13:20+03:00"
    );
    assert_eq!(
        to_epoch("2023-11-15T01:13:20.123+03:00", None).unwrap(),
        "1700000000123"
    );
    assert_eq!(
        to_epoch("2023-11-15T01:13:20+03:00", None).unwrap(),
        "1700000000"
    );
    // Lower-case separators and a space separator are RFC 3339 compatible.
    assert_eq!(
        to_epoch("2023-11-14t22:13:20z", None).unwrap(),
        "1700000000"
    );
    assert_eq!(
        to_epoch("2023-11-14 22:13:20Z", None).unwrap(),
        "1700000000"
    );
    let half = Zone::Fixed(UtcOffset::parse("-05:30").unwrap());
    assert_eq!(to_ts("0", S, half).unwrap(), "1969-12-31T18:30:00-05:30");
    assert_eq!(to_epoch("1969-12-31T18:30:00-05:30", None).unwrap(), "0");

    assert_eq!(UtcOffset::parse("+03:00").unwrap().seconds(), 10_800);
    assert_eq!(UtcOffset::parse("Z"), Some(UtcOffset::ZERO));
    for bad in ["+3:00", "+24:00", "03:00", "+03:60", "+0300", "UTC", ""] {
        assert_eq!(UtcOffset::parse(bad), None, "{bad}");
    }
    assert_eq!(
        UtcOffset::from_seconds(10_800).unwrap().to_string(),
        "+03:00"
    );
    assert_eq!(UtcOffset::from_seconds(10_830), None);
    // Regression: i32::MIN must not overflow while checking the magnitude.
    assert_eq!(UtcOffset::from_seconds(i32::MIN), None);
    assert_eq!(plus3().label(), "UTC+03:00");
}

#[test]
fn t074_invalid_epoch_input_reports_position() {
    let cases: [(&str, EpochUnit, (usize, usize)); 9] = [
        ("", S, (1, 1)),
        ("   ", S, (1, 4)),
        ("abc", S, (1, 1)),
        ("17a0", S, (1, 3)),
        ("1.", S, (1, 3)),
        (".5", S, (1, 1)),
        ("--1", S, (1, 2)),
        ("1e9", S, (1, 2)),
        ("1.5", MS, (1, 2)),
    ];
    for (input, unit, at) in cases {
        let error = to_ts(input, unit, Zone::Utc).unwrap_err();
        assert!(
            matches!(error, TimestampError::InvalidInput(_)),
            "{input:?}: {error:?}"
        );
        assert_eq!(position(&error), at, "{input:?}");
    }
    let huge = "9".repeat(40);
    assert!(matches!(
        to_ts(&huge, MS, Zone::Utc),
        Err(TimestampError::OutOfRange(_))
    ));
    let too_long = "1".repeat(MAX_INPUT_BYTES + 1);
    assert!(matches!(
        to_ts(&too_long, S, Zone::Utc),
        Err(TimestampError::InvalidInput(_))
    ));
    assert!(matches!(
        parse_epoch("x", S),
        Err(TimestampError::InvalidInput(_))
    ));
}

#[test]
fn t074_invalid_timestamp_input_reports_position() {
    let invalid = [
        ("2024-02-30T00:00:00Z", (1, 9)),
        ("2023-02-29T00:00:00Z", (1, 9)),
        ("1900-02-29T00:00:00Z", (1, 9)),
        ("2024-13-01T00:00:00Z", (1, 6)),
        ("2024-01-01T24:00:00Z", (1, 12)),
        ("2024-01-01T00:60:00Z", (1, 15)),
        ("2024-01-01T00:00:60Z", (1, 18)),
        ("2024-01-01T00:00:00+24:00", (1, 20)),
        ("2024-01-01T00:00:00+03", (1, 23)),
        ("2024-01-01", (1, 11)),
        ("2024-01-01T00:00:00.", (1, 21)),
        ("2024-01-01T00:00:00Zjunk", (1, 21)),
        ("24-01-01T00:00:00Z", (1, 3)),
        ("1700000000", (1, 5)),
        ("2024-01-01T00:00:00 Z", (1, 20)),
    ];
    for (input, at) in invalid {
        let error = to_epoch(input, None).unwrap_err();
        assert!(
            matches!(error, TimestampError::InvalidInput(_)),
            "{input:?}: {error:?}"
        );
        assert_eq!(position(&error), at, "{input:?}: {error}");
    }
    assert!(to_epoch("2024-01-01T00:00:60Z", None)
        .unwrap_err()
        .to_string()
        .contains("leap seconds"));
    for input in ["0000-01-01T00:00:00Z", "0001-01-01T00:00:00+01:00"] {
        assert!(
            matches!(to_epoch(input, None), Err(TimestampError::OutOfRange(_))),
            "{input}"
        );
    }
    assert_eq!(
        to_epoch("0001-01-01T00:00:00Z", None).unwrap(),
        MIN_EPOCH_SECONDS.to_string()
    );
    assert_eq!(to_epoch("2000-02-29T00:00:00Z", None).unwrap(), "951782400");
    assert_eq!(
        to_ts("951782400", S, Zone::Utc).unwrap(),
        "2000-02-29T00:00:00Z"
    );
}

#[test]
fn t074_round_trip_preserves_selected_precision() {
    let values = [
        ("0", S),
        ("0", MS),
        ("-1", S),
        ("-1", MS),
        ("1", MS),
        ("1700000000", S),
        ("1700000000123", MS),
        ("1700000000.123", S),
        ("-1.500", S),
        ("-0.001", S),
        ("951782400", S),
        ("-1234567890", S),
        ("4102444800000", MS),
    ];
    let zones = [
        Zone::Utc,
        plus3(),
        Zone::Fixed(UtcOffset::parse("-05:30").unwrap()),
        Zone::Local,
    ];
    for (value, unit) in values {
        for zone in zones {
            let timestamp = epoch_to_timestamp(value, Some(unit), zone, &synthetic_local).unwrap();
            let back = timestamp_to_epoch(&timestamp, Some(unit), None, &synthetic_local).unwrap();
            assert_eq!(back, value, "{value} {unit:?} {zone:?} via {timestamp}");
        }
    }
    // Bounds round-trip in UTC.
    for (value, unit) in [
        (MIN_EPOCH_SECONDS.to_string(), S),
        (MAX_EPOCH_SECONDS.to_string(), S),
        ((MIN_EPOCH_SECONDS * 1000).to_string(), MS),
        ("253402300799999".to_owned(), MS),
    ] {
        let timestamp = to_ts(&value, unit, Zone::Utc).unwrap();
        assert_eq!(to_epoch(&timestamp, Some(unit)).unwrap(), value);
    }
}

#[test]
fn t074_ambiguous_unit_asks_instead_of_guessing() {
    match epoch_to_timestamp("1700000000", None, Zone::Utc, &NoLocalOffsets) {
        Err(TimestampError::AmbiguousUnit {
            diagnostic,
            as_seconds,
            as_milliseconds,
        }) => {
            assert_eq!(as_seconds, "2023-11-14T22:13:20Z");
            assert_eq!(as_milliseconds, "1970-01-20T16:13:20.000Z");
            assert!(diagnostic.message.contains("choose the unit"));
            assert!(diagnostic.message.contains(&as_seconds));
        }
        other => panic!("expected an ambiguity, got {other:?}"),
    }
    // Zero has two precisions, so the unit is asked for as well.
    assert!(matches!(
        epoch_to_timestamp("0", None, Zone::Utc, &NoLocalOffsets),
        Err(TimestampError::AmbiguousUnit { .. })
    ));
    // Only milliseconds are representable, so no question is needed.
    assert_eq!(
        epoch_to_timestamp("1700000000123", None, Zone::Utc, &NoLocalOffsets).unwrap(),
        "2023-11-14T22:13:20.123Z"
    );
    // A decimal point means seconds.
    assert_eq!(
        epoch_to_timestamp("-1.5", None, Zone::Utc, &NoLocalOffsets).unwrap(),
        "1969-12-31T23:59:58.500Z"
    );
    // Invalid in both units reports the error, not an ambiguity.
    assert!(matches!(
        epoch_to_timestamp("9999999999999999", None, Zone::Utc, &NoLocalOffsets),
        Err(TimestampError::OutOfRange(_))
    ));
    // The ambiguity reaches the editor as a diagnostic, never an edit.
    let error = run_snapshot(
        &snapshot("1700000000", None),
        TimestampOperation::EpochToTimestamp {
            unit: None,
            zone: Zone::Utc,
        },
        &NoLocalOffsets,
    )
    .unwrap_err();
    assert!(matches!(
        CommandError::from(error),
        CommandError::Diagnostic(d) if d.message.contains("ambiguous")
    ));
}

#[test]
fn t074_missing_offset_and_local_time() {
    let naive = "2024-06-01T12:00:00";
    let error = to_epoch(naive, None).unwrap_err();
    assert!(matches!(error, TimestampError::MissingOffset(_)));
    assert!(error
        .to_string()
        .contains("choose UTC, local time or an explicit offset"));
    let with = |assume| timestamp_to_epoch(naive, None, Some(assume), &synthetic_local);
    assert_eq!(with(Zone::Utc).unwrap(), "1717243200");
    assert_eq!(with(plus3()).unwrap(), "1717232400");
    assert_eq!(with(Zone::Local).unwrap(), "1717232400");
    // An explicit offset in the text wins over the assumed zone.
    assert_eq!(
        timestamp_to_epoch("2024-06-01T12:00:00Z", None, Some(plus3()), &NoLocalOffsets).unwrap(),
        "1717243200"
    );
    assert!(matches!(
        timestamp_to_epoch(naive, None, Some(Zone::Local), &NoLocalOffsets),
        Err(TimestampError::LocalOffsetUnavailable(_))
    ));

    // Local rendering uses the offset in effect at the instant.
    let local = |value| epoch_to_timestamp(value, Some(S), Zone::Local, &synthetic_local);
    assert_eq!(local("1717232400").unwrap(), "2024-06-01T12:00:00+03:00");
    assert_eq!(local("1704067200").unwrap(), "2024-01-01T02:00:00+02:00");
    assert!(matches!(
        epoch_to_timestamp("0", Some(S), Zone::Local, &NoLocalOffsets),
        Err(TimestampError::LocalOffsetUnavailable(_))
    ));
    let lmt = |_: i64| Some(5_648);
    assert!(matches!(
        epoch_to_timestamp("0", Some(S), Zone::Local, &lmt),
        Err(TimestampError::OutOfRange(_))
    ));

    // Skipped and repeated local wall times are refused.
    assert!(matches!(
        timestamp_to_epoch(
            "2024-03-31T03:30:00",
            None,
            Some(Zone::Local),
            &synthetic_local
        ),
        Err(TimestampError::NonexistentLocalTime(_))
    ));
    match timestamp_to_epoch(
        "2024-10-27T03:30:00",
        None,
        Some(Zone::Local),
        &synthetic_local,
    ) {
        Err(TimestampError::AmbiguousLocalTime { earlier, later, .. }) => {
            assert_eq!(earlier.to_string(), "+03:00");
            assert_eq!(later.to_string(), "+02:00");
        }
        other => panic!("expected an ambiguous local time, got {other:?}"),
    }
    // Either fold instant is reachable with an explicit offset.
    assert_eq!(
        to_epoch("2024-10-27T03:30:00+03:00", None).unwrap(),
        (AUTUMN - 1800).to_string()
    );
    assert_eq!(
        to_epoch("2024-10-27T03:30:00+02:00", None).unwrap(),
        (AUTUMN + 1800).to_string()
    );
}

#[test]
fn t074_snapshot_replaces_only_the_trimmed_value() {
    let text = "a\r\n  1700000000123 \r\nb";
    let result = run_snapshot(
        &snapshot(text, Some(3..21)),
        TimestampOperation::EpochToTimestamp {
            unit: Some(MS),
            zone: Zone::Utc,
        },
        &NoLocalOffsets,
    )
    .unwrap();
    let edit = result.into_edit(version(3)).unwrap().unwrap();
    assert_eq!(edit.range, 5..18);
    assert_eq!(apply(text, edit), "a\r\n  2023-11-14T22:13:20.123Z \r\nb");

    // Reverse conversion inside a CRLF document with an explicit offset.
    let text = "when: 2023-11-15T01:13:20.123+03:00\r\n";
    let result = run_snapshot(
        &snapshot(text, Some(6..35)),
        TimestampOperation::TimestampToEpoch {
            unit: None,
            assume: None,
        },
        &NoLocalOffsets,
    )
    .unwrap();
    assert_eq!(
        apply(text, result.into_edit(version(3)).unwrap().unwrap()),
        "when: 1700000000123\r\n"
    );

    // No selection or a collapsed cursor targets the whole document.
    for selection in [None, Some(4..4)] {
        let text = "1700000000\n";
        let result = run_snapshot(
            &snapshot(text, selection),
            TimestampOperation::EpochToTimestamp {
                unit: Some(S),
                zone: plus3(),
            },
            &NoLocalOffsets,
        )
        .unwrap();
        assert_eq!(
            apply(text, result.edit().cloned().unwrap()),
            "2023-11-15T01:13:20+03:00\n"
        );
    }
}

#[test]
fn t074_invalid_stale_and_foreign_targets_stay_unchanged() {
    let operation = TimestampOperation::EpochToTimestamp {
        unit: Some(S),
        zone: Zone::Utc,
    };
    // Errors in a selection are reported at document coordinates.
    let error = run_snapshot(
        &snapshot("x\n  17000x0", Some(2..11)),
        operation,
        &NoLocalOffsets,
    )
    .unwrap_err();
    assert!(matches!(error, TimestampError::InvalidInput(_)));
    assert_eq!(position(&error), (2, 8));

    for selection in [0..100, 1..3] {
        assert_eq!(
            run_snapshot(&snapshot("é1", Some(selection)), operation, &NoLocalOffsets),
            Err(TimestampError::InvalidSelection)
        );
    }
    assert_eq!(
        CommandError::from(TimestampError::InvalidSelection),
        CommandError::InvalidSelection
    );

    let result = run_snapshot(&snapshot("0", None), operation, &NoLocalOffsets).unwrap();
    assert_eq!(result.source(), version(3));
    assert_eq!(
        result.clone().into_edit(version(4)),
        Err(CommandError::StaleRevision)
    );
    let foreign = Version {
        document: DocumentId(75),
        revision: Revision(3),
    };
    assert_eq!(
        result.clone().into_edit(foreign),
        Err(CommandError::WrongDocument)
    );
    assert!(result.into_edit(version(3)).unwrap().is_some());

    // The wrong direction is invalid input and produces no edit.
    let unchanged = run_snapshot(
        &snapshot("0", None),
        TimestampOperation::TimestampToEpoch {
            unit: None,
            assume: None,
        },
        &NoLocalOffsets,
    );
    assert!(matches!(unchanged, Err(TimestampError::InvalidInput(_))));
}

#[test]
fn t074_calendar_conversion_is_consistent() {
    assert_eq!(days_from_civil(1970, 1, 1), 0);
    assert_eq!(civil_from_days(0), (1970, 1, 1));
    assert_eq!(civil_from_days(-1), (1969, 12, 31));
    assert_eq!(days_from_civil(1, 1, 1) * 86_400, MIN_EPOCH_SECONDS);
    assert_eq!(
        days_from_civil(9999, 12, 31) * 86_400 + 86_399,
        MAX_EPOCH_SECONDS
    );
    let mut day = days_from_civil(1, 1, 1);
    while day <= days_from_civil(9999, 12, 31) {
        let (y, m, d) = civil_from_days(day);
        assert!((1..=12).contains(&m) && d >= 1 && d <= days_in_month(y, m));
        assert_eq!(days_from_civil(y, m, d), day);
        day += 97;
    }
    assert_eq!(
        TimestampOperation::EpochToTimestamp {
            unit: None,
            zone: Zone::Utc
        }
        .label(),
        "Convert Unix Time to Timestamp"
    );
    assert_eq!(
        EpochUnit::ALL.map(EpochUnit::label),
        ["seconds", "milliseconds"]
    );
}
