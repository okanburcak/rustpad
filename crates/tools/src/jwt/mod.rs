//! Local, read-only inspection of JSON Web Tokens (T070).
//!
//! Inspection never leaves this process: it performs no network access, does
//! not run or evaluate token contents, writes no files and emits no log lines.
//! The compact token itself is discarded after decoding; the returned
//! [`JwtView`] owns only the decoded header/payload fields needed for display
//! and always carries the unverified label. Signatures are never trusted or
//! checked. Decoded contents stay in memory and are never persisted or sent
//! anywhere.
//!
//! All work is bounded by token and JSON nesting limits because the input is
//! driven by an editor snapshot. A snapshot is read through
//! [`inspect_snapshot`], which respects a non-empty selection and never
//! produces an edit.

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use rustpad_contracts::Snapshot;

/// Shown next to every decoded view: decoding is not verification.
pub const UNVERIFIED_LABEL: &str = "Unverified — decoded locally; signature not checked";

/// Largest compact token accepted, including leading/trailing whitespace.
pub const MAX_TOKEN_BYTES: usize = 64 * 1024;
/// Largest single compact segment accepted.
pub const MAX_SEGMENT_BYTES: usize = 48 * 1024;
/// Largest decoded segment accepted (header, payload or signature).
pub const MAX_DECODED_BYTES: usize = 48 * 1024;
/// Maximum JSON container nesting accepted in header or payload.
pub const MAX_JSON_DEPTH: usize = 32;

/// Which part of the compact serialization an error refers to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SegmentKind {
    Header,
    Payload,
    Signature,
}

impl SegmentKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Header => "header",
            Self::Payload => "payload",
            Self::Signature => "signature",
        }
    }
}

/// A local inspection failure. Messages never contain token text or decoded
/// bytes, so errors are safe to display or log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JwtError {
    Empty,
    TooLarge {
        bytes: usize,
    },
    WrongSegmentCount {
        count: usize,
    },
    SegmentTooLarge {
        segment: SegmentKind,
    },
    InvalidBase64 {
        segment: SegmentKind,
        reason: &'static str,
    },
    NonUtf8 {
        segment: SegmentKind,
    },
    InvalidJson {
        segment: SegmentKind,
        line: usize,
        column: usize,
        message: &'static str,
    },
    NestingLimit {
        segment: SegmentKind,
    },
    NotObject {
        segment: SegmentKind,
    },
    InvalidSelection,
}

impl fmt::Display for JwtError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => out.write_str("no token was supplied"),
            Self::TooLarge { bytes } => write!(out, "the token is too large ({bytes} bytes)"),
            Self::WrongSegmentCount { count } => write!(
                out,
                "a JWT compact token has 3 dot-separated segments, found {count}"
            ),
            Self::SegmentTooLarge { segment } => {
                write!(out, "the {} segment is too large", segment.as_str())
            }
            Self::InvalidBase64 { segment, reason } => {
                write!(
                    out,
                    "invalid base64url in the {} segment: {reason}",
                    segment.as_str()
                )
            }
            Self::NonUtf8 { segment } => write!(
                out,
                "the {} segment decodes to binary or non-UTF-8 data",
                segment.as_str()
            ),
            Self::InvalidJson {
                segment,
                line,
                column,
                message,
            } => write!(
                out,
                "the {} segment is not valid JSON at line {line}, column {column}: {message}",
                segment.as_str()
            ),
            Self::NestingLimit { segment } => write!(
                out,
                "the {} segment exceeds the JSON nesting limit",
                segment.as_str()
            ),
            Self::NotObject { segment } => write!(
                out,
                "the {} segment must decode to a JSON object",
                segment.as_str()
            ),
            Self::InvalidSelection => out.write_str("the selection is not valid"),
        }
    }
}

impl std::error::Error for JwtError {}

/// Signature state. The signature is only checked for base64url syntax; it is
/// never verified against a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SignatureInfo {
    pub present: bool,
    pub byte_len: usize,
}

/// The only verification state available locally: none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerificationStatus {
    Unverified,
}

/// A decoded JSON value. Debug output is intentionally redacted so decoded
/// token contents cannot leak through accidental logging.
#[derive(Clone, PartialEq, Eq)]
pub enum JwtValue {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<JwtValue>),
    Object(Vec<(String, JwtValue)>),
}

impl JwtValue {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(value) => Some(value),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        let Self::Number(raw) = self else {
            return None;
        };
        raw.parse::<i64>().ok().or_else(|| {
            let value = raw.parse::<f64>().ok()?;
            if value.is_finite() && value >= i64::MIN as f64 && value <= i64::MAX as f64 {
                Some(value.trunc() as i64)
            } else {
                None
            }
        })
    }

    pub fn as_array(&self) -> Option<&[JwtValue]> {
        match self {
            Self::Array(items) => Some(items),
            _ => None,
        }
    }

    pub fn as_object(&self) -> Option<&[(String, JwtValue)]> {
        match self {
            Self::Object(fields) => Some(fields),
            _ => None,
        }
    }
}

impl fmt::Debug for JwtValue {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null => out.write_str("Null"),
            Self::Bool(value) => write!(out, "Bool({value})"),
            Self::Number(_) => out.write_str("Number(<redacted>)"),
            Self::String(_) => out.write_str("String(<redacted>)"),
            Self::Array(_) => out.write_str("Array(<redacted>)"),
            Self::Object(_) => out.write_str("Object(<redacted>)"),
        }
    }
}

fn field<'a>(fields: &'a [(String, JwtValue)], key: &str) -> Option<&'a JwtValue> {
    fields
        .iter()
        .rev()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value)
}

fn string_claim(
    fields: &[(String, JwtValue)],
    key: &str,
    part: &str,
    warnings: &mut Vec<String>,
) -> Option<String> {
    match field(fields, key) {
        None => None,
        Some(JwtValue::String(value)) => Some(value.clone()),
        Some(_) => {
            warnings.push(format!("{part} claim \"{key}\" is not a string"));
            None
        }
    }
}

fn numeric_date(
    fields: &[(String, JwtValue)],
    key: &str,
    warnings: &mut Vec<String>,
) -> Option<i64> {
    match field(fields, key) {
        None => None,
        Some(JwtValue::Number(_)) => {
            let value = field(fields, key).and_then(JwtValue::as_i64);
            if value.is_none() {
                warnings.push(format!(
                    "payload claim \"{key}\" is not a representative numeric date"
                ));
            }
            value
        }
        Some(_) => {
            warnings.push(format!("payload claim \"{key}\" is not a numeric date"));
            None
        }
    }
}

/// Decoded JOSE header plus its pretty-printed JSON for display.
#[derive(Clone, PartialEq, Eq)]
pub struct JwtHeader {
    pub alg: Option<String>,
    pub typ: Option<String>,
    pub kid: Option<String>,
    /// All header members in source order, including duplicate keys.
    pub fields: Vec<(String, JwtValue)>,
    /// Pretty-printed decoded header JSON; local view data only.
    pub json: String,
}

impl JwtHeader {
    pub fn get(&self, key: &str) -> Option<&JwtValue> {
        field(&self.fields, key)
    }
}

impl fmt::Debug for JwtHeader {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("JwtHeader")
            .field("fields", &self.fields.len())
            .field("json", &"<redacted>")
            .finish()
    }
}

/// Decoded claims plus the full payload for display.
#[derive(Clone, PartialEq, Eq)]
pub struct JwtPayload {
    pub iss: Option<String>,
    pub sub: Option<String>,
    /// `aud` as a list; a single string claim becomes one entry.
    pub aud: Vec<String>,
    pub exp: Option<i64>,
    pub nbf: Option<i64>,
    pub iat: Option<i64>,
    pub jti: Option<String>,
    /// All payload members in source order, including duplicate keys.
    pub fields: Vec<(String, JwtValue)>,
    /// Pretty-printed decoded payload JSON; local view data only.
    pub json: String,
}

impl JwtPayload {
    pub fn get(&self, key: &str) -> Option<&JwtValue> {
        field(&self.fields, key)
    }
}

impl fmt::Debug for JwtPayload {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("JwtPayload")
            .field("fields", &self.fields.len())
            .field("json", &"<redacted>")
            .finish()
    }
}

/// Time-claim evaluation against an explicit local clock. This is an advisory
/// date check, not cryptographic verification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimeStatus {
    pub now: i64,
    pub exp: Option<i64>,
    pub nbf: Option<i64>,
    pub iat: Option<i64>,
    pub expired: bool,
    pub not_yet_valid: bool,
}

/// The read-only local view of a decoded token.
#[derive(Clone, PartialEq, Eq)]
pub struct JwtView {
    pub verification: VerificationStatus,
    /// Always true: the signature and claims have not been verified.
    pub unverified: bool,
    pub label: &'static str,
    pub header: JwtHeader,
    pub payload: JwtPayload,
    pub signature: SignatureInfo,
    pub time: TimeStatus,
    /// Safe field-shape warnings; these never contain claim values.
    pub warnings: Vec<String>,
}

impl JwtView {
    pub fn is_expired(&self) -> bool {
        self.time.expired
    }

    pub fn is_not_yet_valid(&self) -> bool {
        self.time.not_yet_valid
    }

    /// True when `exp`/`nbf` do not rule the token out at the inspected clock.
    pub fn is_temporally_valid(&self) -> bool {
        !self.time.expired && !self.time.not_yet_valid
    }

    /// Render a local, explicitly unverified view for the user. This builds a
    /// string in memory only; it does not log, persist or transmit anything.
    pub fn render_unverified(&self) -> String {
        use std::fmt::Write as _;

        let mut out = String::new();
        let _ = writeln!(out, "{}", self.label);
        let _ = writeln!(out, "Verification: not performed");
        let _ = writeln!(
            out,
            "Signature: {} (not checked)",
            if self.signature.present {
                format!("{} bytes present", self.signature.byte_len)
            } else {
                "absent".to_owned()
            }
        );
        let _ = writeln!(out, "Time check (unverified clock {}):", self.time.now);
        if let Some(exp) = self.time.exp {
            let _ = writeln!(
                out,
                "  exp {} ({})",
                exp,
                if self.time.expired {
                    "expired at inspection time"
                } else {
                    "not expired at inspection time"
                }
            );
        } else {
            let _ = writeln!(out, "  exp absent");
        }
        if let Some(nbf) = self.time.nbf {
            let _ = writeln!(
                out,
                "  nbf {} ({})",
                nbf,
                if self.time.not_yet_valid {
                    "not yet valid at inspection time"
                } else {
                    "valid at inspection time"
                }
            );
        }
        let _ = writeln!(out, "Header (unverified):");
        let _ = writeln!(out, "{}", self.header.json);
        let _ = writeln!(out, "Payload (unverified):");
        let _ = writeln!(out, "{}", self.payload.json);
        if !self.warnings.is_empty() {
            let _ = writeln!(out, "Notes:");
            for warning in &self.warnings {
                let _ = writeln!(out, "  - {warning}");
            }
        }
        out
    }
}

impl fmt::Debug for JwtView {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Deliberately omits token text and decoded contents.
        out.debug_struct("JwtView")
            .field("verification", &self.verification)
            .field("signature_present", &self.signature.present)
            .field("header_fields", &self.header.fields.len())
            .field("payload_fields", &self.payload.fields.len())
            .field("expired", &self.time.expired)
            .field("not_yet_valid", &self.time.not_yet_valid)
            .finish()
    }
}

fn unix_now() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),
        Err(_) => 0,
    }
}

/// Inspect a compact JWT at the current local clock. Purely local and
/// read-only; never returns an edit.
pub fn inspect(token: &str) -> Result<JwtView, JwtError> {
    inspect_at(token, unix_now())
}

/// Inspect a compact JWT at an explicit Unix time, for deterministic tests.
pub fn inspect_at(token: &str, now_unix_secs: i64) -> Result<JwtView, JwtError> {
    // Surrounding whitespace from a copied token or selection is ignored;
    // whitespace inside the token still fails base64url validation.
    let token = token.trim_matches(|ch: char| ch.is_ascii_whitespace());
    if token.is_empty() {
        return Err(JwtError::Empty);
    }
    if token.len() > MAX_TOKEN_BYTES {
        return Err(JwtError::TooLarge { bytes: token.len() });
    }

    let segments: Vec<&str> = token.split('.').collect();
    if segments.len() != 3 {
        return Err(JwtError::WrongSegmentCount {
            count: segments.len(),
        });
    }

    let header_text = decode_text_segment(segments[0], SegmentKind::Header)?;
    let payload_text = decode_text_segment(segments[1], SegmentKind::Payload)?;
    let signature = inspect_signature(segments[2])?;

    let (header_fields, header_json) = parse_object(&header_text, SegmentKind::Header)?;
    let (payload_fields, payload_json) = parse_object(&payload_text, SegmentKind::Payload)?;

    let mut warnings = Vec::new();
    let header = JwtHeader {
        alg: string_claim(&header_fields, "alg", "header", &mut warnings),
        typ: string_claim(&header_fields, "typ", "header", &mut warnings),
        kid: string_claim(&header_fields, "kid", "header", &mut warnings),
        fields: header_fields,
        json: header_json,
    };

    let iss = string_claim(&payload_fields, "iss", "payload", &mut warnings);
    let sub = string_claim(&payload_fields, "sub", "payload", &mut warnings);
    let jti = string_claim(&payload_fields, "jti", "payload", &mut warnings);
    let mut aud = Vec::new();
    match field(&payload_fields, "aud") {
        None => {}
        Some(JwtValue::String(value)) => aud.push(value.clone()),
        Some(JwtValue::Array(items)) => {
            let mut non_string = false;
            for item in items {
                match item {
                    JwtValue::String(value) => aud.push(value.clone()),
                    _ => non_string = true,
                }
            }
            if non_string {
                warnings.push("payload claim \"aud\" contains a non-string entry".to_owned());
            }
        }
        Some(_) => {
            warnings.push("payload claim \"aud\" is not a string or string array".to_owned());
        }
    }
    let exp = numeric_date(&payload_fields, "exp", &mut warnings);
    let nbf = numeric_date(&payload_fields, "nbf", &mut warnings);
    let iat = numeric_date(&payload_fields, "iat", &mut warnings);

    let payload = JwtPayload {
        iss,
        sub,
        aud,
        exp,
        nbf,
        iat,
        jti,
        fields: payload_fields,
        json: payload_json,
    };

    let time = TimeStatus {
        now: now_unix_secs,
        exp,
        nbf,
        iat,
        expired: exp.is_some_and(|exp| now_unix_secs >= exp),
        not_yet_valid: nbf.is_some_and(|nbf| now_unix_secs < nbf),
    };

    Ok(JwtView {
        verification: VerificationStatus::Unverified,
        unverified: true,
        label: UNVERIFIED_LABEL,
        header,
        payload,
        signature,
        time,
        warnings,
    })
}

/// Inspect the selected text of an editor snapshot, or the whole document when
/// there is no selection or only a collapsed cursor. No edit is produced.
pub fn inspect_snapshot(snapshot: &Snapshot<'_>) -> Result<JwtView, JwtError> {
    let range = match &snapshot.selection {
        Some(range) if snapshot.text.get(range.clone()).is_none() => {
            return Err(JwtError::InvalidSelection);
        }
        Some(range) if !range.is_empty() => range.clone(),
        _ => 0..snapshot.text.len(),
    };
    inspect(&snapshot.text[range])
}

/// Convenience alias for [`inspect`].
pub fn inspect_jwt(token: &str) -> Result<JwtView, JwtError> {
    inspect(token)
}

/// Convenience alias for [`inspect_at`].
pub fn inspect_jwt_at(token: &str, now_unix_secs: i64) -> Result<JwtView, JwtError> {
    inspect_at(token, now_unix_secs)
}

fn validate_base64url(segment: &str, kind: SegmentKind) -> Result<(), JwtError> {
    if segment.bytes().any(|byte| byte == b'=') {
        return Err(JwtError::InvalidBase64 {
            segment: kind,
            reason: "padding '=' is not allowed in base64url",
        });
    }
    if !segment
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Err(JwtError::InvalidBase64 {
            segment: kind,
            reason: "contains a character outside the base64url alphabet",
        });
    }
    if segment.len() % 4 == 1 {
        return Err(JwtError::InvalidBase64 {
            segment: kind,
            reason: "invalid base64url length",
        });
    }
    Ok(())
}

fn decode_segment(segment: &str, kind: SegmentKind) -> Result<Vec<u8>, JwtError> {
    if segment.len() > MAX_SEGMENT_BYTES {
        return Err(JwtError::SegmentTooLarge { segment: kind });
    }
    validate_base64url(segment, kind)?;
    let decoded =
        URL_SAFE_NO_PAD
            .decode(segment.as_bytes())
            .map_err(|_| JwtError::InvalidBase64 {
                segment: kind,
                reason: "invalid base64url encoding",
            })?;
    if decoded.len() > MAX_DECODED_BYTES {
        return Err(JwtError::SegmentTooLarge { segment: kind });
    }
    Ok(decoded)
}

fn decode_text_segment(segment: &str, kind: SegmentKind) -> Result<String, JwtError> {
    let decoded = decode_segment(segment, kind)?;
    String::from_utf8(decoded).map_err(|_| JwtError::NonUtf8 { segment: kind })
}

fn inspect_signature(segment: &str) -> Result<SignatureInfo, JwtError> {
    let decoded = decode_segment(segment, SegmentKind::Signature)?;
    Ok(SignatureInfo {
        present: !segment.is_empty(),
        byte_len: decoded.len(),
    })
}

fn parse_object(
    text: &str,
    segment: SegmentKind,
) -> Result<(Vec<(String, JwtValue)>, String), JwtError> {
    let value = parse_json(text).map_err(|error| {
        if error.limit {
            JwtError::NestingLimit { segment }
        } else {
            JwtError::InvalidJson {
                segment,
                line: error.line,
                column: error.column,
                message: error.message,
            }
        }
    })?;
    let fields = match value {
        JwtValue::Object(fields) => fields,
        _ => return Err(JwtError::NotObject { segment }),
    };
    let pretty = rustpad_format_json::pretty_print(text).unwrap_or_else(|_| text.to_owned());
    Ok((fields, pretty))
}

#[derive(Clone, Copy)]
struct JsonError {
    line: usize,
    column: usize,
    message: &'static str,
    limit: bool,
}

fn parse_json(input: &str) -> Result<JwtValue, JsonError> {
    let mut parser = JsonParser::new(input);
    parser.skip_whitespace();
    let value = parser.value(0)?;
    parser.skip_whitespace();
    if parser.pos != input.len() {
        return Err(parser.error("unexpected text after JSON value"));
    }
    Ok(value)
}

struct JsonParser<'a> {
    input: &'a str,
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(input: &'a str) -> Self {
        Self { input, pos: 0 }
    }

    fn peek(&self) -> Option<u8> {
        self.input.as_bytes().get(self.pos).copied()
    }

    fn take(&mut self, byte: u8) -> bool {
        if self.peek() == Some(byte) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn error(&self, message: &'static str) -> JsonError {
        // Same rules as `Diagnostic::at`: CRLF is one line break.
        let mut line = 1;
        let mut column = 1;
        let mut after_cr = false;
        for ch in self.input[..self.pos].chars() {
            match ch {
                '\n' if after_cr => {}
                '\r' | '\n' => {
                    line += 1;
                    column = 1;
                }
                _ => column += 1,
            }
            after_cr = ch == '\r';
        }
        JsonError {
            line,
            column,
            message,
            limit: false,
        }
    }

    fn limit_error(&self) -> JsonError {
        JsonError {
            line: 1,
            column: 1,
            message: "JSON nesting limit exceeded",
            limit: true,
        }
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn value(&mut self, depth: usize) -> Result<JwtValue, JsonError> {
        if depth > MAX_JSON_DEPTH {
            return Err(self.limit_error());
        }
        match self.peek() {
            Some(b'"') => self.string().map(JwtValue::String),
            Some(b'{') => {
                self.pos += 1;
                self.object(depth)
            }
            Some(b'[') => {
                self.pos += 1;
                self.array(depth)
            }
            Some(b't') => {
                self.literal("true")?;
                Ok(JwtValue::Bool(true))
            }
            Some(b'f') => {
                self.literal("false")?;
                Ok(JwtValue::Bool(false))
            }
            Some(b'n') => {
                self.literal("null")?;
                Ok(JwtValue::Null)
            }
            Some(b'-' | b'0'..=b'9') => self.number(),
            _ => Err(self.error("expected a JSON value")),
        }
    }

    fn literal(&mut self, literal: &str) -> Result<(), JsonError> {
        for expected in literal.bytes() {
            if !self.take(expected) {
                return Err(self.error("invalid JSON literal"));
            }
        }
        Ok(())
    }

    fn object(&mut self, depth: usize) -> Result<JwtValue, JsonError> {
        let mut fields = Vec::new();
        self.skip_whitespace();
        if self.take(b'}') {
            return Ok(JwtValue::Object(fields));
        }
        loop {
            self.skip_whitespace();
            if self.peek() != Some(b'"') {
                return Err(self.error("expected a quoted object key"));
            }
            let key = self.string()?;
            self.skip_whitespace();
            if !self.take(b':') {
                return Err(self.error("expected ':' after object key"));
            }
            self.skip_whitespace();
            let value = self.value(depth + 1)?;
            fields.push((key, value));
            self.skip_whitespace();
            if self.take(b',') {
                continue;
            }
            if self.take(b'}') {
                return Ok(JwtValue::Object(fields));
            }
            return Err(self.error("expected ',' or '}'"));
        }
    }

    fn array(&mut self, depth: usize) -> Result<JwtValue, JsonError> {
        let mut items = Vec::new();
        self.skip_whitespace();
        if self.take(b']') {
            return Ok(JwtValue::Array(items));
        }
        loop {
            self.skip_whitespace();
            items.push(self.value(depth + 1)?);
            self.skip_whitespace();
            if self.take(b',') {
                continue;
            }
            if self.take(b']') {
                return Ok(JwtValue::Array(items));
            }
            return Err(self.error("expected ',' or ']'"));
        }
    }

    fn number(&mut self) -> Result<JwtValue, JsonError> {
        let start = self.pos;
        self.take(b'-');
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(self.error("invalid JSON number")),
        }
        if self.take(b'.') {
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.error("expected a digit after the decimal point"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.error("expected exponent digits"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        Ok(JwtValue::Number(self.input[start..self.pos].to_owned()))
    }

    fn string(&mut self) -> Result<String, JsonError> {
        // Caller checked the opening quote.
        self.pos += 1;
        let mut output = String::new();
        let mut chunk_start = self.pos;
        loop {
            match self.peek() {
                None => return Err(self.error("unterminated JSON string")),
                Some(b'"') => {
                    output.push_str(&self.input[chunk_start..self.pos]);
                    self.pos += 1;
                    return Ok(output);
                }
                Some(b'\\') => {
                    output.push_str(&self.input[chunk_start..self.pos]);
                    self.pos += 1;
                    let escape = self
                        .peek()
                        .ok_or_else(|| self.error("unterminated JSON escape"))?;
                    match escape {
                        b'"' => {
                            output.push('"');
                            self.pos += 1;
                        }
                        b'\\' => {
                            output.push('\\');
                            self.pos += 1;
                        }
                        b'/' => {
                            output.push('/');
                            self.pos += 1;
                        }
                        b'b' => {
                            output.push('\u{0008}');
                            self.pos += 1;
                        }
                        b'f' => {
                            output.push('\u{000c}');
                            self.pos += 1;
                        }
                        b'n' => {
                            output.push('\n');
                            self.pos += 1;
                        }
                        b'r' => {
                            output.push('\r');
                            self.pos += 1;
                        }
                        b't' => {
                            output.push('\t');
                            self.pos += 1;
                        }
                        b'u' => {
                            self.pos += 1;
                            let first = self.hex4()?;
                            let scalar = if (0xd800..=0xdbff).contains(&first) {
                                if !self.take(b'\\') || !self.take(b'u') {
                                    return Err(self.error("lone high surrogate in JSON string"));
                                }
                                let second = self.hex4()?;
                                if !(0xdc00..=0xdfff).contains(&second) {
                                    return Err(self.error("invalid low surrogate in JSON string"));
                                }
                                0x10000
                                    + (((first as u32) - 0xd800) << 10)
                                    + ((second as u32) - 0xdc00)
                            } else if (0xdc00..=0xdfff).contains(&first) {
                                return Err(self.error("unexpected low surrogate in JSON string"));
                            } else {
                                first as u32
                            };
                            let ch = char::from_u32(scalar)
                                .ok_or_else(|| self.error("invalid unicode escape"))?;
                            output.push(ch);
                        }
                        _ => return Err(self.error("invalid JSON string escape")),
                    }
                    chunk_start = self.pos;
                }
                Some(byte) if byte < 0x20 => {
                    return Err(self.error("unescaped control character in JSON string"));
                }
                Some(_) => {
                    let ch = self.input[self.pos..]
                        .chars()
                        .next()
                        .ok_or_else(|| self.error("invalid JSON string"))?;
                    self.pos += ch.len_utf8();
                }
            }
        }
    }

    fn hex4(&mut self) -> Result<u16, JsonError> {
        let mut value = 0u16;
        for _ in 0..4 {
            let byte = self
                .peek()
                .ok_or_else(|| self.error("expected hexadecimal digit"))?;
            let digit = match byte {
                b'0'..=b'9' => byte - b'0',
                b'a'..=b'f' => byte - b'a' + 10,
                b'A'..=b'F' => byte - b'A' + 10,
                _ => return Err(self.error("expected hexadecimal digit")),
            };
            value = value * 16 + digit as u16;
            self.pos += 1;
        }
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    use rustpad_contracts::{DocumentId, Revision, Snapshot, Version};

    fn b64(bytes: &[u8]) -> String {
        URL_SAFE_NO_PAD.encode(bytes)
    }

    fn token(header: &str, payload: &str, signature: &[u8]) -> String {
        format!(
            "{}.{}.{}",
            b64(header.as_bytes()),
            b64(payload.as_bytes()),
            b64(signature)
        )
    }

    #[test]
    fn t070_valid_synthetic_token_decodes_header_and_payload_unverified() {
        let header = r#"{"alg":"HS256","typ":"JWT","kid":"synthetic-key-1","extra":{"v":1}}"#;
        let payload = r#"{"iss":"issuer.example","sub":"user-42","aud":["app-a","app-b"],"exp":4102444800,"nbf":1700000000,"iat":1700000000,"jti":"id-1","roles":["admin",{"scope":"read"}],"unicode":"İzmir 😀"}"#;
        let compact = token(header, payload, &[1, 2, 3, 4, 5]);
        let original = compact.clone();

        let view = inspect_at(&compact, 1_700_000_100).expect("valid synthetic token");
        assert_eq!(view.verification, VerificationStatus::Unverified);
        assert!(view.unverified);
        assert!(view.label.to_ascii_lowercase().contains("unverified"));
        assert!(view.label.contains("signature not checked"));
        assert_eq!(view.header.alg.as_deref(), Some("HS256"));
        assert_eq!(view.header.typ.as_deref(), Some("JWT"));
        assert_eq!(view.header.kid.as_deref(), Some("synthetic-key-1"));
        assert_eq!(view.payload.iss.as_deref(), Some("issuer.example"));
        assert_eq!(view.payload.sub.as_deref(), Some("user-42"));
        assert_eq!(view.payload.aud, vec!["app-a", "app-b"]);
        assert_eq!(view.payload.exp, Some(4_102_444_800));
        assert_eq!(view.payload.nbf, Some(1_700_000_000));
        assert_eq!(view.payload.iat, Some(1_700_000_000));
        assert_eq!(view.payload.jti.as_deref(), Some("id-1"));
        assert_eq!(
            view.payload.get("unicode").and_then(JwtValue::as_str),
            Some("İzmir 😀")
        );
        assert!(view
            .payload
            .get("roles")
            .and_then(JwtValue::as_array)
            .is_some());
        assert_eq!(
            view.signature,
            SignatureInfo {
                present: true,
                byte_len: 5
            }
        );
        assert!(!view.is_expired());
        assert!(!view.is_not_yet_valid());
        assert!(view.is_temporally_valid());
        assert!(view.warnings.is_empty(), "{:?}", view.warnings);
        assert_eq!(
            view.header.get("alg").and_then(JwtValue::as_str),
            Some("HS256")
        );
        assert!(view.header.json.contains("\"HS256\""));
        assert!(view.payload.json.contains("\"user-42\""));

        let rendered = view.render_unverified();
        assert!(rendered.starts_with(UNVERIFIED_LABEL));
        assert!(rendered.contains("Verification: not performed"));
        assert!(rendered.contains("not checked"));
        assert!(rendered.contains("Header (unverified):"));
        assert!(rendered.contains("Payload (unverified):"));

        // Debug output is redacted and never contains the token or decoded data.
        let debug = format!("{:?}", view);
        assert!(!debug.contains(&original));
        assert!(!debug.contains("HS256"));
        assert!(!debug.contains("user-42"));
        assert!(!debug.contains("issuer.example"));
        for segment in original.split('.') {
            assert!(!debug.contains(segment));
        }
        assert!(!format!("{:?}", view.payload).contains("user-42"));
        assert!(!format!("{:?}", view.header).contains("HS256"));
        assert!(!format!("{:?}", view.payload.get("sub")).contains("user-42"));
        assert_eq!(compact, original, "inspection does not modify its input");
    }

    #[test]
    fn t070_expired_and_not_yet_valid_examples_use_clock_boundaries() {
        let header = r#"{"alg":"none","typ":"JWT"}"#;
        let expired_token = token(header, r#"{"sub":"expired","exp":1000}"#, b"");
        let view = inspect_at(&expired_token, 1000).unwrap();
        assert!(view.is_expired());
        assert!(!view.is_not_yet_valid());
        assert!(!view.is_temporally_valid());
        assert_eq!(
            view.signature,
            SignatureInfo {
                present: false,
                byte_len: 0
            }
        );
        let view = inspect_at(&expired_token, 999).unwrap();
        assert!(!view.is_expired());
        assert!(view.is_temporally_valid());
        assert_eq!(inspect_at(&expired_token, 1001).unwrap().time.expired, true);

        let future_token = token(header, r#"{"sub":"future","nbf":2000}"#, b"link");
        let view = inspect_at(&future_token, 1999).unwrap();
        assert!(view.is_not_yet_valid());
        assert!(!view.is_temporally_valid());
        assert!(!inspect_at(&future_token, 2000).unwrap().is_not_yet_valid());

        let both_token = token(header, r#"{"exp":1000,"nbf":2000}"#, b"sig");
        let view = inspect_at(&both_token, 1500).unwrap();
        assert!(view.is_expired() && view.is_not_yet_valid());
        assert!(!view.is_temporally_valid());

        // Default entry point uses the local system clock for synthetic dates.
        assert!(inspect(&token(header, r#"{"exp":1}"#, b"sig"))
            .unwrap()
            .is_expired());
        assert!(!inspect(&token(header, r#"{"exp":4102444800}"#, b"sig"))
            .unwrap()
            .is_expired());
    }

    #[test]
    fn t070_malformed_examples_distinguish_syntax_binary_json_and_segments() {
        assert_eq!(inspect_at("   ", 0), Err(JwtError::Empty));
        assert_eq!(
            inspect_at("only-one-segment", 0),
            Err(JwtError::WrongSegmentCount { count: 1 })
        );
        assert_eq!(
            inspect_at("a.b", 0),
            Err(JwtError::WrongSegmentCount { count: 2 })
        );
        assert_eq!(
            inspect_at("a.b.c.d", 0),
            Err(JwtError::WrongSegmentCount { count: 4 })
        );

        let valid_header = b64(br#"{"alg":"HS256"}"#);
        let valid_payload = b64(br#"{"sub":"secret-value"}"#);
        let bad_base64 = format!("{valid_header}.not+base64!.sig");
        let err = inspect_at(&bad_base64, 0).unwrap_err();
        assert!(matches!(
            err,
            JwtError::InvalidBase64 {
                segment: SegmentKind::Payload,
                ..
            }
        ));
        assert!(!err.to_string().contains("not+base64"));
        assert!(!format!("{err:?}").contains("not+base64"));

        let padded = format!("{valid_header}.{valid_payload}.c2ln=");
        assert!(matches!(
            inspect_at(&padded, 0),
            Err(JwtError::InvalidBase64 {
                segment: SegmentKind::Signature,
                ..
            })
        ));

        let bad_length = format!("{valid_header}.{valid_payload}.abcde");
        assert!(matches!(
            inspect_at(&bad_length, 0),
            Err(JwtError::InvalidBase64 {
                segment: SegmentKind::Signature,
                ..
            })
        ));

        let binary_payload = format!("{valid_header}.{}.c2ln", b64(&[0xff, 0xfe, 0xfd]));
        assert_eq!(
            inspect_at(&binary_payload, 0),
            Err(JwtError::NonUtf8 {
                segment: SegmentKind::Payload
            })
        );
        let binary_header = format!("{}.{valid_payload}.c2ln", b64(&[0x80, 0x81]));
        assert_eq!(
            inspect_at(&binary_header, 0),
            Err(JwtError::NonUtf8 {
                segment: SegmentKind::Header
            })
        );
        // Binary signatures are legal and are not required to be UTF-8.
        let binary_signature = format!("{valid_header}.{valid_payload}.{}", b64(&[0, 255, 128]));
        assert_eq!(
            inspect_at(&binary_signature, 0).unwrap().signature,
            SignatureInfo {
                present: true,
                byte_len: 3
            }
        );

        let invalid_json = format!("{valid_header}.{}.c2ln", b64(b"{\"sub\":"));
        match inspect_at(&invalid_json, 0).unwrap_err() {
            JwtError::InvalidJson {
                segment: SegmentKind::Payload,
                line,
                column,
                message,
            } => {
                assert_eq!((line, column), (1, 8));
                assert!(!message.is_empty());
            }
            other => panic!("expected invalid JSON, got {other:?}"),
        }

        let bad_escape = format!("{}.{valid_payload}.c2ln", b64(br#"{"alg":"\uD800"}"#));
        assert!(matches!(
            inspect_at(&bad_escape, 0),
            Err(JwtError::InvalidJson {
                segment: SegmentKind::Header,
                ..
            })
        ));

        let header_array = format!("{}.{valid_payload}.c2ln", b64(b"[]"));
        assert_eq!(
            inspect_at(&header_array, 0),
            Err(JwtError::NotObject {
                segment: SegmentKind::Header
            })
        );
        let payload_scalar = format!("{valid_header}.{}.c2ln", b64(b"\"text\""));
        assert_eq!(
            inspect_at(&payload_scalar, 0),
            Err(JwtError::NotObject {
                segment: SegmentKind::Payload
            })
        );
    }

    #[test]
    fn t070_field_shape_warnings_and_duplicate_keys_are_local() {
        let header = r#"{"alg":7,"typ":"JWT"}"#;
        let payload = r#"{"sub":"synthetic","exp":"soon","nbf":10,"aud":["app",3],"sub":"last"}"#;
        let compact = token(header, payload, b"sig");
        let view = inspect_at(&compact, 5).unwrap();
        assert_eq!(view.header.alg, None);
        assert_eq!(view.payload.sub.as_deref(), Some("last"));
        assert_eq!(view.payload.aud, vec!["app"]);
        assert_eq!(view.payload.exp, None);
        assert_eq!(view.payload.nbf, Some(10));
        assert!(view.warnings.iter().any(|w| w.contains("alg")));
        assert!(view.warnings.iter().any(|w| w.contains("exp")));
        assert!(view.warnings.iter().any(|w| w.contains("aud")));
        assert!(!view.warnings.iter().any(|w| w.contains("soon")));
        assert!(!view.warnings.iter().any(|w| w.contains("last")));
        assert_eq!(
            view.payload
                .fields
                .iter()
                .filter(|(key, _)| key == "sub")
                .count(),
            2
        );
        // Duplicate keys are preserved in the display JSON as well.
        assert_eq!(view.payload.json.matches("\"sub\"").count(), 2);
    }

    /// Regression: decoded segments with CRLF line breaks must report the same
    /// line and column as every other diagnostic (CRLF is one break).
    #[test]
    fn t070_invalid_json_diagnostics_count_crlf_as_one_line_break() {
        let valid_header = b64(br#"{"alg":"none"}"#);
        let crlf = format!("{valid_header}.{}.", b64(b"{\r\n\"sub\": \r\n}"));
        match inspect_at(&crlf, 0).unwrap_err() {
            JwtError::InvalidJson {
                segment: SegmentKind::Payload,
                line,
                column,
                ..
            } => assert_eq!((line, column), (3, 1)),
            other => panic!("expected invalid JSON, got {other:?}"),
        }
        let lone_cr = format!("{valid_header}.{}.", b64(b"{\r\r  ]"));
        match inspect_at(&lone_cr, 0).unwrap_err() {
            JwtError::InvalidJson { line, column, .. } => assert_eq!((line, column), (3, 3)),
            other => panic!("expected invalid JSON, got {other:?}"),
        }
        // A valid CRLF-formatted payload decodes through the same path.
        let ok = format!("{valid_header}.{}.", b64(b"{\r\n  \"sub\": \"crlf\"\r\n}"));
        assert_eq!(
            inspect_at(&ok, 0).unwrap().payload.sub.as_deref(),
            Some("crlf")
        );
    }

    #[test]
    fn t070_size_and_depth_limits_bound_work() {
        let oversized = "a".repeat(MAX_TOKEN_BYTES + 1);
        assert_eq!(
            inspect_at(&oversized, 0),
            Err(JwtError::TooLarge {
                bytes: MAX_TOKEN_BYTES + 1
            })
        );

        let huge_segment = "a".repeat(MAX_SEGMENT_BYTES + 1);
        let huge = format!("{huge_segment}.e30.");
        assert!(matches!(
            inspect_at(&huge, 0),
            Err(JwtError::SegmentTooLarge {
                segment: SegmentKind::Header
            })
        ));

        let deep = format!(
            "{}{}",
            "[".repeat(MAX_JSON_DEPTH + 4),
            "]".repeat(MAX_JSON_DEPTH + 4)
        );
        let deep_token = token("{}", &deep, b"sig");
        assert_eq!(
            inspect_at(&deep_token, 0),
            Err(JwtError::NestingLimit {
                segment: SegmentKind::Payload
            })
        );
    }

    #[test]
    fn t070_snapshot_selection_is_read_only_and_respected() {
        let compact = token(
            r#"{"alg":"HS256","typ":"JWT"}"#,
            r#"{"sub":"selected-user","exp":4102444800}"#,
            b"sig",
        );
        let text = format!("before\n{compact}\nafter");
        let start = text.find(&compact).unwrap();
        let end = start + compact.len();
        let version = Version {
            document: DocumentId(9),
            revision: Revision(4),
        };
        let snapshot = Snapshot {
            version,
            text: &text,
            selection: Some(start..end),
        };
        let before = text.clone();
        let view = inspect_snapshot(&snapshot).unwrap();
        assert_eq!(view.payload.sub.as_deref(), Some("selected-user"));
        assert_eq!(text, before);
        assert_eq!(snapshot.version, version);

        // Trailing newline inside a selection is tolerated as outer whitespace.
        let padded = Snapshot {
            version,
            text: &text,
            selection: Some(start..end + 1),
        };
        assert_eq!(
            inspect_snapshot(&padded).unwrap().payload.sub.as_deref(),
            Some("selected-user")
        );

        // Collapsed cursor targets the whole document, which here is a token.
        let only_token = Snapshot {
            version,
            text: &compact,
            selection: Some(3..3),
        };
        assert_eq!(
            inspect_snapshot(&only_token)
                .unwrap()
                .payload
                .sub
                .as_deref(),
            Some("selected-user")
        );

        // Invalid selection boundaries never inspect or alter anything.
        let invalid = Snapshot {
            version,
            text: &text,
            selection: Some(start..text.len() + 2),
        };
        assert_eq!(inspect_snapshot(&invalid), Err(JwtError::InvalidSelection));
        let split_scalar = Snapshot {
            version,
            text: "é synthetic",
            selection: Some(1..3),
        };
        assert_eq!(
            inspect_snapshot(&split_scalar),
            Err(JwtError::InvalidSelection)
        );
    }
}
