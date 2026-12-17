//! Unix timestamp conversion between epoch values and RFC 3339 timestamps.
//!
//! * Epoch → timestamp: an integer (or decimal seconds with at most
//!   millisecond precision) is rendered as RFC 3339 with an explicit suffix:
//!   `Z` for UTC, or a numeric `±HH:MM` for a fixed or local offset.
//! * Timestamp → epoch: an RFC 3339 timestamp is converted back to seconds or
//!   milliseconds.
//!
//! Ambiguity is never guessed away. A bare integer that is a valid instant in
//! both seconds and milliseconds yields [`TimestampError::AmbiguousUnit`] with
//! both renderings so the UI can ask the user for the unit. A timestamp
//! without an offset yields [`TimestampError::MissingOffset`] unless the
//! caller supplies the zone the user chose. Local wall times that fall in a
//! DST gap or fold are rejected instead of being shifted silently.
//!
//! Precision is part of the value: whole seconds render without a fraction,
//! milliseconds always render with exactly three fractional digits, so a
//! round trip with the same selected unit reproduces the original epoch text.
//! Finer-than-millisecond precision is refused rather than truncated.
//!
//! The local offset is supplied through [`LocalOffsets`] (for example from
//! `glib::TimeZone::local()` on the GTK thread) so this module stays pure and
//! deterministic. Snapshot operations return an edit bound to the snapshot's
//! [`Version`]; [`TimestampResult::into_edit`] refuses stale or foreign
//! results so the live buffer stays unchanged. Only the trimmed value inside
//! the target range is replaced; surrounding whitespace and line endings are
//! preserved byte for byte.

use std::fmt;
use std::ops::Range;

use rustpad_contracts::{CommandError, Diagnostic, Edit, Snapshot, Version};

/// `0001-01-01T00:00:00Z`, the first instant RFC 3339 can express.
pub const MIN_EPOCH_SECONDS: i64 = -62_135_596_800;
/// `9999-12-31T23:59:59Z`, the last whole second RFC 3339 can express.
pub const MAX_EPOCH_SECONDS: i64 = 253_402_300_799;
const MIN_EPOCH_MILLIS: i64 = MIN_EPOCH_SECONDS * 1000;
const MAX_EPOCH_MILLIS: i64 = MAX_EPOCH_SECONDS * 1000 + 999;
/// Largest offset expressible as `±HH:MM` with HH ≤ 23.
const MAX_OFFSET_SECONDS: i32 = 23 * 3600 + 59 * 60;
/// Values longer than this cannot be an epoch value or timestamp, so the
/// conversion never scans document-sized input.
pub const MAX_INPUT_BYTES: usize = 64;

/// The unit of an epoch value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EpochUnit {
    Seconds,
    Milliseconds,
}

impl EpochUnit {
    pub const ALL: [EpochUnit; 2] = [EpochUnit::Seconds, EpochUnit::Milliseconds];

    pub fn label(self) -> &'static str {
        match self {
            EpochUnit::Seconds => "seconds",
            EpochUnit::Milliseconds => "milliseconds",
        }
    }
}

/// The precision carried by a value: whole seconds or milliseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Precision {
    Seconds,
    Milliseconds,
}

/// An instant within the RFC 3339 range together with its precision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct EpochInstant {
    millis: i64,
    precision: Precision,
}

impl EpochInstant {
    /// A whole-second instant, or None outside `0001`–`9999`.
    pub fn from_seconds(seconds: i64) -> Option<Self> {
        if !(MIN_EPOCH_SECONDS..=MAX_EPOCH_SECONDS).contains(&seconds) {
            return None;
        }
        Some(Self {
            millis: seconds * 1000,
            precision: Precision::Seconds,
        })
    }

    /// A millisecond-precision instant, or None outside `0001`–`9999`.
    pub fn from_millis(millis: i64) -> Option<Self> {
        if !(MIN_EPOCH_MILLIS..=MAX_EPOCH_MILLIS).contains(&millis) {
            return None;
        }
        Some(Self {
            millis,
            precision: Precision::Milliseconds,
        })
    }

    pub fn millis(self) -> i64 {
        self.millis
    }

    pub fn precision(self) -> Precision {
        self.precision
    }
}

/// A UTC offset with minute granularity, as RFC 3339 requires.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct UtcOffset {
    seconds: i32,
}

impl UtcOffset {
    pub const ZERO: UtcOffset = UtcOffset { seconds: 0 };

    /// None unless the offset is a whole number of minutes within ±23:59.
    pub fn from_seconds(seconds: i32) -> Option<Self> {
        (seconds % 60 == 0 && seconds.unsigned_abs() <= MAX_OFFSET_SECONDS as u32)
            .then_some(Self { seconds })
    }

    /// `east` selects the sign; hours ≤ 23 and minutes ≤ 59.
    pub fn from_hours_minutes(east: bool, hours: u8, minutes: u8) -> Option<Self> {
        if hours > 23 || minutes > 59 {
            return None;
        }
        let magnitude = i32::from(hours) * 3600 + i32::from(minutes) * 60;
        Some(Self {
            seconds: if east { magnitude } else { -magnitude },
        })
    }

    /// Parse `Z`, `z` or `±HH:MM`.
    pub fn parse(text: &str) -> Option<Self> {
        match text.as_bytes() {
            [b'Z' | b'z'] => Some(Self::ZERO),
            [sign @ (b'+' | b'-'), h1, h2, b':', m1, m2]
                if [h1, h2, m1, m2].iter().all(|b| b.is_ascii_digit()) =>
            {
                Self::from_hours_minutes(
                    *sign == b'+',
                    (h1 - b'0') * 10 + (h2 - b'0'),
                    (m1 - b'0') * 10 + (m2 - b'0'),
                )
            }
            _ => None,
        }
    }

    pub fn seconds(self) -> i32 {
        self.seconds
    }
}

impl fmt::Display for UtcOffset {
    /// Always numeric, e.g. `+03:00`, `-05:30` or `+00:00`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sign = if self.seconds < 0 { '-' } else { '+' };
        let magnitude = self.seconds.unsigned_abs();
        write!(
            f,
            "{sign}{:02}:{:02}",
            magnitude / 3600,
            magnitude % 3600 / 60
        )
    }
}

/// The zone a timestamp is rendered in or a naive timestamp is read in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Zone {
    /// Rendered with a `Z` suffix.
    Utc,
    /// A fixed offset such as `+03:00`, rendered numerically.
    Fixed(UtcOffset),
    /// The system local zone resolved through [`LocalOffsets`], rendered with
    /// the numeric offset in effect at that instant.
    Local,
}

impl Zone {
    pub fn label(self) -> String {
        match self {
            Zone::Utc => "UTC".to_owned(),
            Zone::Fixed(offset) => format!("UTC{offset}"),
            Zone::Local => "Local time".to_owned(),
        }
    }
}

/// Supplies the local offset, in seconds east of UTC, at a UTC instant given
/// in epoch seconds. None means the local zone is unavailable.
pub trait LocalOffsets {
    fn offset_at(&self, epoch_seconds: i64) -> Option<i32>;
}

impl<F: Fn(i64) -> Option<i32>> LocalOffsets for F {
    fn offset_at(&self, epoch_seconds: i64) -> Option<i32> {
        self(epoch_seconds)
    }
}

/// A resolver for callers that do not offer local time.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoLocalOffsets;

impl LocalOffsets for NoLocalOffsets {
    fn offset_at(&self, _: i64) -> Option<i32> {
        None
    }
}

/// The two explicit conversion directions offered to the editor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TimestampOperation {
    /// `unit: None` infers the unit and asks when both units are plausible.
    EpochToTimestamp { unit: Option<EpochUnit>, zone: Zone },
    /// `unit: None` uses the timestamp's precision (fraction → milliseconds).
    /// `assume` is the zone for timestamps without an offset; None asks.
    TimestampToEpoch {
        unit: Option<EpochUnit>,
        assume: Option<Zone>,
    },
}

impl TimestampOperation {
    pub fn label(self) -> &'static str {
        match self {
            TimestampOperation::EpochToTimestamp { .. } => "Convert Unix Time to Timestamp",
            TimestampOperation::TimestampToEpoch { .. } => "Convert Timestamp to Unix Time",
        }
    }
}

/// Why a conversion could not produce a replacement. Diagnostics use the
/// coordinates of the supplied input (document coordinates for snapshots).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TimestampError {
    InvalidSelection,
    InvalidInput(Diagnostic),
    OutOfRange(Diagnostic),
    /// The value is a valid instant in both units; ask the user which.
    AmbiguousUnit {
        diagnostic: Diagnostic,
        as_seconds: String,
        as_milliseconds: String,
    },
    /// The timestamp has no offset; ask for UTC, local or an explicit offset.
    MissingOffset(Diagnostic),
    LocalOffsetUnavailable(Diagnostic),
    /// A local wall time skipped by a forward offset change.
    NonexistentLocalTime(Diagnostic),
    /// A local wall time that occurs twice; ask for an explicit offset.
    AmbiguousLocalTime {
        diagnostic: Diagnostic,
        earlier: UtcOffset,
        later: UtcOffset,
    },
}

impl TimestampError {
    pub fn diagnostic(&self) -> Option<&Diagnostic> {
        match self {
            TimestampError::InvalidSelection => None,
            TimestampError::InvalidInput(d)
            | TimestampError::OutOfRange(d)
            | TimestampError::MissingOffset(d)
            | TimestampError::LocalOffsetUnavailable(d)
            | TimestampError::NonexistentLocalTime(d)
            | TimestampError::AmbiguousUnit { diagnostic: d, .. }
            | TimestampError::AmbiguousLocalTime { diagnostic: d, .. } => Some(d),
        }
    }

    fn map_diagnostic(self, f: impl FnOnce(Diagnostic) -> Diagnostic) -> Self {
        match self {
            TimestampError::InvalidSelection => TimestampError::InvalidSelection,
            TimestampError::InvalidInput(d) => TimestampError::InvalidInput(f(d)),
            TimestampError::OutOfRange(d) => TimestampError::OutOfRange(f(d)),
            TimestampError::MissingOffset(d) => TimestampError::MissingOffset(f(d)),
            TimestampError::LocalOffsetUnavailable(d) => {
                TimestampError::LocalOffsetUnavailable(f(d))
            }
            TimestampError::NonexistentLocalTime(d) => TimestampError::NonexistentLocalTime(f(d)),
            TimestampError::AmbiguousUnit {
                diagnostic,
                as_seconds,
                as_milliseconds,
            } => TimestampError::AmbiguousUnit {
                diagnostic: f(diagnostic),
                as_seconds,
                as_milliseconds,
            },
            TimestampError::AmbiguousLocalTime {
                diagnostic,
                earlier,
                later,
            } => TimestampError::AmbiguousLocalTime {
                diagnostic: f(diagnostic),
                earlier,
                later,
            },
        }
    }
}

impl fmt::Display for TimestampError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.diagnostic() {
            Some(diagnostic) => fmt::Display::fmt(diagnostic, f),
            None => f.write_str("the selection is not valid"),
        }
    }
}

impl std::error::Error for TimestampError {}

impl From<TimestampError> for CommandError {
    fn from(error: TimestampError) -> Self {
        match error.diagnostic() {
            Some(diagnostic) => CommandError::Diagnostic(diagnostic.clone()),
            None => CommandError::InvalidSelection,
        }
    }
}

/// An approved replacement bound to the snapshot revision it came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimestampResult {
    source: Version,
    edit: Option<Edit>,
}

impl TimestampResult {
    pub fn source(&self) -> Version {
        self.source
    }

    pub fn edit(&self) -> Option<&Edit> {
        self.edit.as_ref()
    }

    /// Refuse results for another document or an older revision.
    pub fn into_edit(self, current: Version) -> Result<Option<Edit>, CommandError> {
        if self.source.document != current.document {
            return Err(CommandError::WrongDocument);
        }
        if self.source.revision != current.revision {
            return Err(CommandError::StaleRevision);
        }
        Ok(self.edit)
    }
}

// ---------------------------------------------------------------------------
// Public text conversions
// ---------------------------------------------------------------------------

/// Parse an epoch value in the given unit. Seconds accept up to three
/// fractional digits (further digits must be zero); milliseconds must be
/// whole. Surrounding whitespace is ignored.
pub fn parse_epoch(input: &str, unit: EpochUnit) -> Result<EpochInstant, TimestampError> {
    let (start, core) = split_trimmed(input);
    let number = parse_epoch_number(input, start, core)?;
    number_to_instant(input, start, &number, unit)
}

/// Render an epoch value in the selected unit, keeping its precision.
/// Millisecond precision in seconds is written as `S.fff`.
pub fn format_epoch(instant: EpochInstant, unit: EpochUnit) -> String {
    match (unit, instant.precision) {
        (EpochUnit::Milliseconds, _) => instant.millis.to_string(),
        (EpochUnit::Seconds, Precision::Seconds) => instant.millis.div_euclid(1000).to_string(),
        (EpochUnit::Seconds, Precision::Milliseconds) => {
            let sign = if instant.millis < 0 { "-" } else { "" };
            let magnitude = instant.millis.unsigned_abs();
            format!("{sign}{}.{:03}", magnitude / 1000, magnitude % 1000)
        }
    }
}

/// Render an instant as RFC 3339 in the given zone.
pub fn format_timestamp(
    instant: EpochInstant,
    zone: Zone,
    local: &dyn LocalOffsets,
) -> Result<String, TimestampError> {
    render(instant, zone, local).map_err(|problem| problem.at("", 0))
}

/// Parse an RFC 3339 timestamp (`T`, `t` or a space between date and time).
/// A missing offset uses `assume`, or is reported as missing when None.
pub fn parse_timestamp(
    input: &str,
    assume: Option<Zone>,
    local: &dyn LocalOffsets,
) -> Result<EpochInstant, TimestampError> {
    let (start, core) = split_trimmed(input);
    let parsed = parse_timestamp_fields(input, start, core)?;
    let offset =
        match parsed.offset {
            Some(offset) => offset,
            None => match assume {
                None => return Err(TimestampError::MissingOffset(diagnostic_at(
                    input,
                    start + core.len(),
                    "the timestamp has no UTC offset; choose UTC, local time or an explicit offset",
                ))),
                Some(Zone::Utc) => 0,
                Some(Zone::Fixed(offset)) => offset.seconds,
                Some(Zone::Local) => resolve_local_wall_time(parsed.wall_seconds, local)
                    .map_err(|p| p.at(input, start))?,
            },
        };
    let utc_seconds = parsed.wall_seconds - i64::from(offset);
    let millis = utc_seconds * 1000 + i64::from(parsed.millis);
    let instant = match parsed.precision {
        Precision::Seconds => EpochInstant::from_seconds(utc_seconds),
        Precision::Milliseconds => EpochInstant::from_millis(millis),
    };
    instant.ok_or_else(|| {
        TimestampError::OutOfRange(diagnostic_at(
            input,
            start,
            "the timestamp is outside the supported range 0001-01-01T00:00:00Z to 9999-12-31T23:59:59.999Z",
        ))
    })
}

/// Convert an epoch value to an RFC 3339 timestamp.
///
/// With `unit: None`, a decimal value is read as seconds; an integer that is
/// representable in only one unit uses that unit; otherwise the result is
/// [`TimestampError::AmbiguousUnit`] carrying both renderings.
pub fn epoch_to_timestamp(
    input: &str,
    unit: Option<EpochUnit>,
    zone: Zone,
    local: &dyn LocalOffsets,
) -> Result<String, TimestampError> {
    let (start, core) = split_trimmed(input);
    let number = parse_epoch_number(input, start, core)?;
    let convert = |unit: EpochUnit| -> Result<String, TimestampError> {
        let instant = number_to_instant(input, start, &number, unit)?;
        render(instant, zone, local).map_err(|problem| problem.at(input, start))
    };
    match unit {
        Some(unit) => convert(unit),
        None if number.dot.is_some() => convert(EpochUnit::Seconds),
        None => match (
            convert(EpochUnit::Seconds),
            convert(EpochUnit::Milliseconds),
        ) {
            (Ok(as_seconds), Ok(as_milliseconds)) => Err(TimestampError::AmbiguousUnit {
                diagnostic: diagnostic_at(
                    input,
                    start,
                    format!(
                        "{core} is ambiguous: as seconds it is {as_seconds}, \
                         as milliseconds it is {as_milliseconds}; choose the unit"
                    ),
                ),
                as_seconds,
                as_milliseconds,
            }),
            (Ok(text), Err(_)) | (Err(_), Ok(text)) => Ok(text),
            (Err(error), Err(_)) => Err(error),
        },
    }
}

/// Convert an RFC 3339 timestamp to an epoch value. With `unit: None` the
/// unit follows the timestamp's precision: a fraction gives milliseconds.
pub fn timestamp_to_epoch(
    input: &str,
    unit: Option<EpochUnit>,
    assume: Option<Zone>,
    local: &dyn LocalOffsets,
) -> Result<String, TimestampError> {
    let instant = parse_timestamp(input, assume, local)?;
    let unit = unit.unwrap_or(match instant.precision {
        Precision::Seconds => EpochUnit::Seconds,
        Precision::Milliseconds => EpochUnit::Milliseconds,
    });
    Ok(format_epoch(instant, unit))
}

/// Run a conversion on the snapshot's selection, or the whole buffer when no
/// non-empty selection is present. Only the trimmed value is replaced.
pub fn run_snapshot(
    snapshot: &Snapshot<'_>,
    operation: TimestampOperation,
    local: &dyn LocalOffsets,
) -> Result<TimestampResult, TimestampError> {
    let range = target_range(snapshot)?;
    let input = &snapshot.text[range.clone()];
    let shift = |error: TimestampError| {
        error.map_diagnostic(|d| d.shifted(snapshot.text, range.start).unwrap_or(d))
    };
    let replacement = match operation {
        TimestampOperation::EpochToTimestamp { unit, zone } => {
            epoch_to_timestamp(input, unit, zone, local)
        }
        TimestampOperation::TimestampToEpoch { unit, assume } => {
            timestamp_to_epoch(input, unit, assume, local)
        }
    }
    .map_err(shift)?;
    let (lead, core) = split_trimmed(input);
    let start = range.start + lead;
    let edit = (replacement != core).then(|| Edit {
        range: start..start + core.len(),
        replacement,
    });
    Ok(TimestampResult {
        source: snapshot.version,
        edit,
    })
}

// ---------------------------------------------------------------------------
// Internals
// ---------------------------------------------------------------------------

fn target_range(snapshot: &Snapshot<'_>) -> Result<Range<usize>, TimestampError> {
    match &snapshot.selection {
        Some(range) if snapshot.text.get(range.clone()).is_none() => {
            Err(TimestampError::InvalidSelection)
        }
        Some(range) if !range.is_empty() => Ok(range.clone()),
        _ => Ok(0..snapshot.text.len()),
    }
}

fn split_trimmed(input: &str) -> (usize, &str) {
    let start = input.len() - input.trim_start().len();
    (start, input[start..].trim_end())
}

fn diagnostic_at(text: &str, byte: usize, message: impl Into<String>) -> Diagnostic {
    let mut offset = byte.min(text.len());
    while offset > 0 && !text.is_char_boundary(offset) {
        offset -= 1;
    }
    let message = message.into();
    Diagnostic::at(text, offset, message.clone()).unwrap_or(Diagnostic {
        line: 1,
        column: 1,
        message,
    })
}

fn invalid(input: &str, byte: usize, message: impl Into<String>) -> TimestampError {
    TimestampError::InvalidInput(diagnostic_at(input, byte, message))
}

fn out_of_range(input: &str, byte: usize, message: impl Into<String>) -> TimestampError {
    TimestampError::OutOfRange(diagnostic_at(input, byte, message))
}

fn unexpected(input: &str, byte: usize, expected: &str) -> TimestampError {
    match input[byte..].chars().next() {
        Some(found) => invalid(input, byte, format!("expected {expected}, found {found:?}")),
        None => invalid(
            input,
            byte,
            format!("expected {expected}, found end of input"),
        ),
    }
}

fn check_length(input: &str, start: usize, core: &str, what: &str) -> Result<(), TimestampError> {
    if core.is_empty() {
        return Err(invalid(input, start, format!("expected {what}")));
    }
    if core.len() > MAX_INPUT_BYTES {
        return Err(invalid(
            input,
            start,
            format!("the input is too long to be {what}; select only the value"),
        ));
    }
    Ok(())
}

struct EpochNumber {
    negative: bool,
    integer: i128,
    /// Byte offset of the decimal point within the whole input.
    dot: Option<usize>,
    fraction_millis: i64,
}

fn parse_epoch_number(
    input: &str,
    start: usize,
    core: &str,
) -> Result<EpochNumber, TimestampError> {
    check_length(input, start, core, "a Unix time in seconds or milliseconds")?;
    let bytes = core.as_bytes();
    let mut i = 0;
    let mut negative = false;
    if let Some(sign @ (b'+' | b'-')) = bytes.first() {
        negative = *sign == b'-';
        i = 1;
    }
    let digits_start = i;
    let mut integer: i128 = 0;
    while let Some(byte) = bytes.get(i).filter(|b| b.is_ascii_digit()) {
        integer = integer
            .checked_mul(10)
            .and_then(|v| v.checked_add(i128::from(byte - b'0')))
            .ok_or_else(|| out_of_range(input, start, "the Unix time is out of range"))?;
        i += 1;
    }
    if i == digits_start {
        return Err(unexpected(input, start + i, "a digit"));
    }
    let mut dot = None;
    let mut fraction_millis = 0;
    if bytes.get(i) == Some(&b'.') {
        dot = Some(start + i);
        i += 1;
        let mut digits = 0;
        while let Some(byte) = bytes.get(i).filter(|b| b.is_ascii_digit()) {
            let digit = i64::from(byte - b'0');
            if digits < 3 {
                fraction_millis = fraction_millis * 10 + digit;
            } else if digit != 0 {
                return Err(invalid(
                    input,
                    start + i,
                    "precision finer than milliseconds is not supported",
                ));
            }
            digits += 1;
            i += 1;
        }
        if digits == 0 {
            return Err(unexpected(
                input,
                start + i,
                "a digit after the decimal point",
            ));
        }
        for _ in digits.min(3)..3 {
            fraction_millis *= 10;
        }
    }
    if i < bytes.len() {
        return Err(unexpected(input, start + i, "a digit"));
    }
    Ok(EpochNumber {
        negative,
        integer,
        dot,
        fraction_millis,
    })
}

fn number_to_instant(
    input: &str,
    start: usize,
    number: &EpochNumber,
    unit: EpochUnit,
) -> Result<EpochInstant, TimestampError> {
    let (magnitude, precision) = match unit {
        EpochUnit::Seconds => (
            number
                .integer
                .checked_mul(1000)
                .map(|v| v + i128::from(number.fraction_millis)),
            if number.dot.is_some() {
                Precision::Milliseconds
            } else {
                Precision::Seconds
            },
        ),
        EpochUnit::Milliseconds => {
            if let Some(dot) = number.dot {
                return Err(invalid(
                    input,
                    dot,
                    "a Unix time in milliseconds must be a whole number",
                ));
            }
            (Some(number.integer), Precision::Milliseconds)
        }
    };
    let millis = magnitude
        .map(|m| if number.negative { -m } else { m })
        .filter(|m| (i128::from(MIN_EPOCH_MILLIS)..=i128::from(MAX_EPOCH_MILLIS)).contains(m))
        .ok_or_else(|| {
            out_of_range(
                input,
                start,
                format!(
                    "the Unix time in {} is outside the supported range \
                     0001-01-01T00:00:00Z to 9999-12-31T23:59:59.999Z",
                    unit.label()
                ),
            )
        })? as i64;
    Ok(EpochInstant { millis, precision })
}

/// A failure without input coordinates, positioned later by the caller.
enum Problem {
    OutOfRange(String),
    LocalUnavailable(String),
    Nonexistent(String),
    AmbiguousLocal {
        message: String,
        earlier: UtcOffset,
        later: UtcOffset,
    },
}

impl Problem {
    fn at(self, input: &str, byte: usize) -> TimestampError {
        match self {
            Problem::OutOfRange(m) => TimestampError::OutOfRange(diagnostic_at(input, byte, m)),
            Problem::LocalUnavailable(m) => {
                TimestampError::LocalOffsetUnavailable(diagnostic_at(input, byte, m))
            }
            Problem::Nonexistent(m) => {
                TimestampError::NonexistentLocalTime(diagnostic_at(input, byte, m))
            }
            Problem::AmbiguousLocal {
                message,
                earlier,
                later,
            } => TimestampError::AmbiguousLocalTime {
                diagnostic: diagnostic_at(input, byte, message),
                earlier,
                later,
            },
        }
    }
}

fn local_offset(local: &dyn LocalOffsets, epoch_seconds: i64) -> Result<i32, Problem> {
    let seconds = local.offset_at(epoch_seconds).ok_or_else(|| {
        Problem::LocalUnavailable("the local time zone is unavailable".to_owned())
    })?;
    if UtcOffset::from_seconds(seconds).is_none() {
        return Err(Problem::OutOfRange(format!(
            "the local offset of {seconds} seconds cannot be written as ±HH:MM; choose UTC or an explicit offset"
        )));
    }
    Ok(seconds)
}

fn render(instant: EpochInstant, zone: Zone, local: &dyn LocalOffsets) -> Result<String, Problem> {
    let offset = match zone {
        Zone::Utc => 0,
        Zone::Fixed(offset) => offset.seconds,
        Zone::Local => local_offset(local, instant.millis.div_euclid(1000))?,
    };
    let wall = instant.millis + i64::from(offset) * 1000;
    let seconds = wall.div_euclid(1000);
    let millis = wall.rem_euclid(1000);
    let (year, month, day) = civil_from_days(seconds.div_euclid(86_400));
    if !(1..=9999).contains(&year) {
        return Err(Problem::OutOfRange(
            "the date in the selected zone is outside years 0001 to 9999".to_owned(),
        ));
    }
    let of_day = seconds.rem_euclid(86_400);
    let fraction = match instant.precision {
        Precision::Seconds => String::new(),
        Precision::Milliseconds => format!(".{millis:03}"),
    };
    let suffix = match zone {
        Zone::Utc => "Z".to_owned(),
        Zone::Fixed(_) | Zone::Local => UtcOffset { seconds: offset }.to_string(),
    };
    Ok(format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}{fraction}{suffix}",
        of_day / 3600,
        of_day % 3600 / 60,
        of_day % 60
    ))
}

/// Find the single offset under which a local wall time exists. Gaps and
/// folds are reported instead of guessed.
fn resolve_local_wall_time(wall_seconds: i64, local: &dyn LocalOffsets) -> Result<i32, Problem> {
    let mut candidates: Vec<i32> = Vec::with_capacity(3);
    for probe in [wall_seconds - 86_400, wall_seconds, wall_seconds + 86_400] {
        let offset = local_offset(local, probe)?;
        if !candidates.contains(&offset) {
            candidates.push(offset);
        }
    }
    let mut valid: Vec<i32> = Vec::with_capacity(2);
    for offset in candidates {
        if local_offset(local, wall_seconds - i64::from(offset))? == offset {
            valid.push(offset);
        }
    }
    // A larger offset east of UTC means an earlier instant for the same wall time.
    valid.sort_unstable_by(|a, b| b.cmp(a));
    match valid.as_slice() {
        [] => Err(Problem::Nonexistent(
            "this local time does not exist because the clock skipped it; choose an explicit offset"
                .to_owned(),
        )),
        [offset] => Ok(*offset),
        [earlier, later, ..] => {
            let earlier = UtcOffset { seconds: *earlier };
            let later = UtcOffset { seconds: *later };
            Err(Problem::AmbiguousLocal {
                message: format!(
                    "this local time occurs twice (at {earlier} and at {later}); choose an explicit offset"
                ),
                earlier,
                later,
            })
        }
    }
}

struct TimestampFields {
    /// Wall-clock seconds since 1970-01-01T00:00:00 in the timestamp's zone.
    wall_seconds: i64,
    millis: u32,
    precision: Precision,
    offset: Option<i32>,
}

fn parse_timestamp_fields(
    input: &str,
    start: usize,
    core: &str,
) -> Result<TimestampFields, TimestampError> {
    check_length(input, start, core, "an RFC 3339 timestamp")?;
    let bytes = core.as_bytes();
    let mut i = 0;
    let number = |i: &mut usize, width: usize, what: &str| -> Result<u32, TimestampError> {
        let mut value = 0;
        for _ in 0..width {
            match bytes.get(*i).filter(|b| b.is_ascii_digit()) {
                Some(byte) => value = value * 10 + u32::from(byte - b'0'),
                None => return Err(unexpected(input, start + *i, what)),
            }
            *i += 1;
        }
        Ok(value)
    };
    let expect = |i: &mut usize, accepted: &[u8], what: &str| -> Result<(), TimestampError> {
        match bytes.get(*i) {
            Some(byte) if accepted.contains(byte) => {
                *i += 1;
                Ok(())
            }
            _ => Err(unexpected(input, start + *i, what)),
        }
    };

    let year_at = i;
    let year = number(&mut i, 4, "a four-digit year")?;
    if year == 0 {
        return Err(out_of_range(
            input,
            start + year_at,
            "year 0000 is outside the supported range",
        ));
    }
    expect(&mut i, b"-", "'-'")?;
    let month_at = i;
    let month = number(&mut i, 2, "a two-digit month")?;
    if !(1..=12).contains(&month) {
        return Err(invalid(
            input,
            start + month_at,
            format!("month {month:02} does not exist"),
        ));
    }
    expect(&mut i, b"-", "'-'")?;
    let day_at = i;
    let day = number(&mut i, 2, "a two-digit day")?;
    if day == 0 || day > days_in_month(i64::from(year), month) {
        return Err(invalid(
            input,
            start + day_at,
            format!("{year:04}-{month:02}-{day:02} does not exist"),
        ));
    }
    expect(&mut i, b"Tt ", "'T' between the date and the time")?;
    let hour_at = i;
    let hour = number(&mut i, 2, "a two-digit hour")?;
    if hour > 23 {
        return Err(invalid(
            input,
            start + hour_at,
            format!("hour {hour:02} does not exist"),
        ));
    }
    expect(&mut i, b":", "':'")?;
    let minute_at = i;
    let minute = number(&mut i, 2, "two-digit minutes")?;
    if minute > 59 {
        return Err(invalid(
            input,
            start + minute_at,
            format!("minute {minute:02} does not exist"),
        ));
    }
    expect(&mut i, b":", "':'")?;
    let second_at = i;
    let second = number(&mut i, 2, "two-digit seconds")?;
    if second == 60 {
        return Err(invalid(
            input,
            start + second_at,
            "leap seconds are not supported",
        ));
    }
    if second > 59 {
        return Err(invalid(
            input,
            start + second_at,
            format!("second {second:02} does not exist"),
        ));
    }

    let mut millis = 0;
    let mut precision = Precision::Seconds;
    if bytes.get(i) == Some(&b'.') {
        i += 1;
        precision = Precision::Milliseconds;
        let mut digits = 0;
        while let Some(byte) = bytes.get(i).filter(|b| b.is_ascii_digit()) {
            let digit = u32::from(byte - b'0');
            if digits < 3 {
                millis = millis * 10 + digit;
            } else if digit != 0 {
                return Err(invalid(
                    input,
                    start + i,
                    "precision finer than milliseconds is not supported",
                ));
            }
            digits += 1;
            i += 1;
        }
        if digits == 0 {
            return Err(unexpected(
                input,
                start + i,
                "a digit after the decimal point",
            ));
        }
        for _ in digits.min(3)..3 {
            millis *= 10;
        }
    }

    let offset = match bytes.get(i) {
        None => None,
        Some(b'Z' | b'z') => {
            i += 1;
            Some(0)
        }
        Some(sign @ (b'+' | b'-')) => {
            let east = *sign == b'+';
            let offset_at = i;
            i += 1;
            let hours = number(&mut i, 2, "a two-digit offset hour")?;
            expect(&mut i, b":", "':' in the UTC offset")?;
            let minutes = number(&mut i, 2, "two-digit offset minutes")?;
            let offset = UtcOffset::from_hours_minutes(east, hours as u8, minutes as u8)
                .ok_or_else(|| {
                    invalid(
                        input,
                        start + offset_at,
                        "the UTC offset must be between -23:59 and +23:59",
                    )
                })?;
            Some(offset.seconds)
        }
        Some(_) => return Err(unexpected(input, start + i, "'Z', '+HH:MM' or '-HH:MM'")),
    };
    if i < bytes.len() {
        return Err(unexpected(input, start + i, "the end of the timestamp"));
    }

    let days = days_from_civil(i64::from(year), month, day);
    Ok(TimestampFields {
        wall_seconds: days * 86_400
            + i64::from(hour) * 3600
            + i64::from(minute) * 60
            + i64::from(second),
        millis,
        precision,
        offset,
    })
}

fn is_leap_year(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        2 if is_leap_year(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days since 1970-01-01 in the proleptic Gregorian calendar.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let month_index = i64::from((month + 9) % 12);
    let day_of_year = (153 * month_index + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Inverse of [`days_from_civil`].
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_index + 2) / 5 + 1) as u32;
    let month = (if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    }) as u32;
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests;
