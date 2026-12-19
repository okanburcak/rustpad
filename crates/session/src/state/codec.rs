//! Workspace snapshot encoding.
//!
//! # Format version 2
//!
//! ```text
//! RustPad-Workspace 2
//! layout<TAB>split=none|h|v<TAB>ratio=500<TAB>secondary=<key>|-<TAB>focus=0|1<TAB>win=<w>,<h>,<0|1>|-<TAB>root=<esc>|-
//! tab<TAB>key=<n><TAB>path=<esc><TAB>title=<esc><TAB>lang=auto|plain|id:<esc><TAB>view=<c>,<a|->,<line>,<px>[<TAB>view2=...][<TAB>split=h|v][<TAB>ratio=<permille>]<TAB>bm=<l>,<l><TAB>stamp=<dev>,<ino>,<len>,<sec>,<nsec>
//! parked<TAB>after=<key>|-<TAB>reason=<esc><TAB><tab fields>
//! active<TAB>key=<key>|-
//! end<TAB>records=<n><TAB>fnv=<hex fnv-1a 64 of every preceding byte>
//! ```
//!
//! Values are percent-escaped bytes, so every line is printable ASCII and
//! non-UTF-8 paths survive. Each record is parsed on its own: an invalid
//! optional field falls back to its default, and only a record whose path
//! cannot be read is left out. Every problem is reported in
//! [`Decoded::issues`]; [`Decoded::complete`] is true only for a snapshot that
//! was fully written and verified. Unknown record kinds and fields are
//! ignored so newer snapshots stay readable.
//!
//! The binary `RustPadSessionV1` format of v0.1 is read for upgrades. Its
//! drafts and original bytes are returned as [`LegacyDraft`]s for recovery.

use std::ffi::OsStr;
use std::fmt::{self, Write as _};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

use super::{
    file_title, FileStamp, LanguageChoice, ParkedTab, SplitOrientation, TabKey, TabState,
    ViewLayout, ViewState, WindowGeometry, WorkspaceState, FORMAT_VERSION, MAX_TABS,
};

pub const HEADER_PREFIX: &str = "RustPad-Workspace ";
pub const LEGACY_MAGIC: &[u8] = b"RustPadSessionV1\n";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecodeError {
    Empty,
    UnknownHeader,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecodeError::Empty => f.write_str("the snapshot is empty"),
            DecodeError::UnknownHeader => f.write_str("the snapshot header is not recognised"),
        }
    }
}

impl std::error::Error for DecodeError {}

/// Draft text carried by a v0.1 session, for the recovery module.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegacyDraft {
    pub key: TabKey,
    pub path: Option<PathBuf>,
    pub title: String,
    pub draft: Option<String>,
    pub original_bytes: Option<Vec<u8>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decoded {
    pub state: WorkspaceState,
    /// Format version found in the header (1 for v0.1 sessions).
    pub version: u32,
    /// Fully written, verified and free of damaged records.
    pub complete: bool,
    pub issues: Vec<String>,
    pub has_layout: bool,
    pub has_active: bool,
    pub legacy_drafts: Vec<LegacyDraft>,
}

// ---------------------------------------------------------------------------
// Encoding
// ---------------------------------------------------------------------------

pub fn encode(state: &WorkspaceState) -> Vec<u8> {
    let mut out = String::new();
    let _ = writeln!(out, "{HEADER_PREFIX}{FORMAT_VERSION}");
    let mut records = 0usize;

    let layout = &state.layout;
    out.push_str("layout");
    let split = match layout.split {
        SplitOrientation::None => "none",
        SplitOrientation::Horizontal => "h",
        SplitOrientation::Vertical => "v",
    };
    push_field(&mut out, "split", split);
    push_field(&mut out, "ratio", &layout.ratio_permille.to_string());
    push_field(&mut out, "secondary", &opt_key(layout.secondary));
    push_field(
        &mut out,
        "focus",
        if layout.focus_secondary { "1" } else { "0" },
    );
    let win = layout.window.map_or_else(
        || "-".to_owned(),
        |w| format!("{},{},{}", w.width, w.height, u8::from(w.maximized)),
    );
    push_field(&mut out, "win", &win);
    let root = state
        .workspace_root
        .as_ref()
        .map(|path| escape(path.as_os_str().as_bytes()))
        .unwrap_or_else(|| "-".to_owned());
    push_field(&mut out, "root", &root);
    if layout.folder_panel_hidden {
        push_field(&mut out, "folder_panel_hidden", "1");
    }
    out.push('\n');
    records += 1;

    for tab in &state.tabs {
        out.push_str("tab");
        write_tab(&mut out, tab);
        out.push('\n');
        records += 1;
    }
    for parked in &state.parked {
        out.push_str("parked");
        push_field(&mut out, "after", &opt_key(parked.after));
        push_field(&mut out, "reason", &escape(parked.reason.as_bytes()));
        write_tab(&mut out, &parked.tab);
        out.push('\n');
        records += 1;
    }
    out.push_str("active");
    push_field(&mut out, "key", &opt_key(state.active));
    out.push('\n');
    records += 1;

    let sum = fnv64(out.as_bytes());
    let _ = writeln!(out, "end\trecords={records}\tfnv={sum:016x}");
    out.into_bytes()
}

fn write_tab(out: &mut String, tab: &TabState) {
    push_field(out, "key", &tab.key.0.to_string());
    if let Some(path) = &tab.path {
        push_field(out, "path", &escape(path.as_os_str().as_bytes()));
    }
    if let Some(encoding) = &tab.encoding {
        push_field(out, "enc", &escape(encoding.as_bytes()));
    }
    push_field(out, "title", &escape(tab.title.as_bytes()));
    let lang = match &tab.language {
        LanguageChoice::Auto => "auto".to_owned(),
        LanguageChoice::Plain => "plain".to_owned(),
        LanguageChoice::Named(id) => format!("id:{}", escape(id.as_bytes())),
    };
    push_field(out, "lang", &lang);
    push_field(out, "view", &view_value(&tab.primary));
    if let Some(view) = &tab.secondary {
        push_field(out, "view2", &view_value(view));
    }
    match tab.split {
        SplitOrientation::None => {}
        SplitOrientation::Horizontal => push_field(out, "split", "h"),
        SplitOrientation::Vertical => push_field(out, "split", "v"),
    }
    if let Some(ratio) = tab.split_ratio {
        push_field(out, "ratio", &ratio.to_string());
    }
    let bookmarks: Vec<String> = tab.bookmarks.iter().map(u64::to_string).collect();
    push_field(out, "bm", &bookmarks.join(","));
    if let Some(s) = &tab.stamp {
        push_field(
            out,
            "stamp",
            &format!(
                "{},{},{},{},{}",
                s.dev, s.ino, s.len, s.mtime_sec, s.mtime_nsec
            ),
        );
    }
}

fn view_value(view: &ViewState) -> String {
    format!(
        "{},{},{},{}",
        view.cursor,
        view.anchor
            .map_or_else(|| "-".to_owned(), |a| a.to_string()),
        view.scroll_line,
        view.scroll_offset
    )
}

fn opt_key(key: Option<TabKey>) -> String {
    key.map_or_else(|| "-".to_owned(), |k| k.0.to_string())
}

fn push_field(out: &mut String, key: &str, value: &str) {
    out.push('\t');
    out.push_str(key);
    out.push('=');
    out.push_str(value);
}

fn escape(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if b.is_ascii_graphic() && !matches!(b, b'%' | b'=' | b',') {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn unescape(value: &str) -> Option<Vec<u8>> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = bytes.get(i + 1..i + 3)?;
            if !hex.iter().all(u8::is_ascii_hexdigit) {
                return None;
            }
            let text = std::str::from_utf8(hex).ok()?;
            out.push(u8::from_str_radix(text, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Some(out)
}

pub(crate) fn fnv64(data: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in data {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

// ---------------------------------------------------------------------------
// Decoding
// ---------------------------------------------------------------------------

/// Decode a version 2 snapshot or a v0.1 session. `Err` only when the bytes
/// are not recognisable as either; damaged records are reported in `issues`.
pub fn decode(bytes: &[u8]) -> Result<Decoded, DecodeError> {
    if bytes.is_empty() {
        return Err(DecodeError::Empty);
    }
    if bytes.starts_with(LEGACY_MAGIC) {
        return Ok(decode_legacy(bytes));
    }
    let header_end = bytes
        .iter()
        .position(|b| *b == b'\n')
        .ok_or(DecodeError::UnknownHeader)?;
    let header =
        std::str::from_utf8(&bytes[..header_end]).map_err(|_| DecodeError::UnknownHeader)?;
    let version: u32 = header
        .strip_prefix(HEADER_PREFIX)
        .and_then(|v| v.trim().parse().ok())
        .filter(|v| *v >= 2)
        .ok_or(DecodeError::UnknownHeader)?;

    let mut issues = Vec::new();
    let mut damaged = false;
    if version > FORMAT_VERSION {
        issues.push(format!(
            "The snapshot was written by a newer RustPad (format {version}); unknown details were ignored."
        ));
    }

    let mut state = WorkspaceState::default();
    let mut keyless: Vec<(bool, usize)> = Vec::new();
    let mut has_layout = false;
    let mut has_active = false;
    let mut end_seen = false;
    let mut records = 0usize;
    let mut pos = header_end + 1;
    let mut line_no = 1usize;

    while pos < bytes.len() {
        line_no += 1;
        let line_start = pos;
        let (line, terminated) = match bytes[pos..].iter().position(|b| *b == b'\n') {
            Some(i) => {
                pos += i + 1;
                (&bytes[line_start..line_start + i], true)
            }
            None => {
                pos = bytes.len();
                (&bytes[line_start..], false)
            }
        };
        if end_seen {
            issues.push(format!(
                "Line {line_no}: unexpected data after the end marker was ignored."
            ));
            damaged = true;
            break;
        }
        if !terminated {
            issues.push(format!(
                "Line {line_no}: the last record was cut short and could not be trusted."
            ));
            damaged = true;
            continue;
        }
        let Ok(text) = std::str::from_utf8(line) else {
            issues.push(format!("Line {line_no}: unreadable bytes; record skipped."));
            damaged = true;
            continue;
        };
        if text.is_empty() {
            continue;
        }
        let mut parts = text.split('\t');
        let kind = parts.next().unwrap_or("");
        let fields: Vec<(&str, &str)> = parts.filter_map(|part| part.split_once('=')).collect();
        let get = |name: &str| fields.iter().find(|(k, _)| *k == name).map(|(_, v)| *v);
        let mut problems = Vec::new();

        match kind {
            "layout" => {
                records += 1;
                has_layout = true;
                let (layout, workspace_root) = parse_layout(&get, &mut problems);
                state.layout = layout;
                state.workspace_root = workspace_root;
            }
            "tab" | "parked" => {
                records += 1;
                if state.tabs.len() + state.parked.len() >= MAX_TABS {
                    problems.push(format!(
                        "more than {MAX_TABS} tabs; this one was not loaded"
                    ));
                } else if let Some((key, tab)) = parse_tab(&get, &mut problems) {
                    if kind == "tab" {
                        if key.is_none() {
                            keyless.push((false, state.tabs.len()));
                        }
                        state.tabs.push(tab);
                    } else {
                        let after = parse_opt_key(get("after"), "after", &mut problems);
                        let reason = get("reason")
                            .and_then(unescape)
                            .and_then(|b| String::from_utf8(b).ok())
                            .unwrap_or_else(|| "unavailable".to_owned());
                        if key.is_none() {
                            keyless.push((true, state.parked.len()));
                        }
                        state.parked.push(ParkedTab { tab, after, reason });
                    }
                }
            }
            "active" => {
                records += 1;
                has_active = true;
                state.active = parse_opt_key(get("key"), "active key", &mut problems);
            }
            "end" => {
                end_seen = true;
                let expected = get("records").and_then(|v| v.parse::<usize>().ok());
                if expected != Some(records) {
                    problems.push(format!(
                        "the end marker expects {} records but {records} were found",
                        expected.map_or_else(|| "?".to_owned(), |n| n.to_string())
                    ));
                }
                let sum = get("fnv").and_then(|v| u64::from_str_radix(v, 16).ok());
                if sum != Some(fnv64(&bytes[..line_start])) {
                    problems.push("the checksum does not match the contents".to_owned());
                }
            }
            other => {
                // Counted so that end markers written by newer builds match.
                records += 1;
                if version <= FORMAT_VERSION {
                    problems.push(format!(
                        "unknown record \"{}\" ignored",
                        other.escape_debug()
                    ));
                }
            }
        }
        if !problems.is_empty() {
            damaged = true;
            for problem in problems {
                issues.push(format!("Line {line_no}: {problem}."));
            }
        }
    }
    if !end_seen {
        damaged = true;
        issues.push("The snapshot has no end marker; it was not completely written.".to_owned());
    }

    let mut next = state.fresh_key().0;
    for (parked, index) in keyless {
        let tab = if parked {
            &mut state.parked[index].tab
        } else {
            &mut state.tabs[index]
        };
        tab.key = TabKey(next);
        next = next.saturating_add(1);
    }
    let notes = state.normalize();
    if !notes.is_empty() {
        damaged = true;
        issues.extend(notes);
    }

    Ok(Decoded {
        state,
        version,
        complete: !damaged,
        issues,
        has_layout,
        has_active,
        legacy_drafts: Vec::new(),
    })
}

fn parse_opt_key(value: Option<&str>, what: &str, problems: &mut Vec<String>) -> Option<TabKey> {
    match value {
        None | Some("-") => None,
        Some(v) => match v.parse::<u64>() {
            Ok(k) => Some(TabKey(k)),
            Err(_) => {
                problems.push(format!("invalid {what} \"{}\"", v.escape_debug()));
                None
            }
        },
    }
}

fn parse_layout<'a>(
    get: &dyn Fn(&str) -> Option<&'a str>,
    problems: &mut Vec<String>,
) -> (ViewLayout, Option<PathBuf>) {
    let workspace_root = match get("root") {
        None | Some("-") => None,
        Some(value) => match unescape(value) {
            Some(bytes) if !bytes.is_empty() => Some(PathBuf::from(OsStr::from_bytes(&bytes))),
            _ => {
                problems.push("the folder workspace path is unreadable and was ignored".to_owned());
                None
            }
        },
    };
    let split = match get("split") {
        None | Some("none") => SplitOrientation::None,
        Some("h") => SplitOrientation::Horizontal,
        Some("v") => SplitOrientation::Vertical,
        Some(other) => {
            problems.push(format!("invalid split \"{}\"", other.escape_debug()));
            SplitOrientation::None
        }
    };
    let ratio_permille = match get("ratio") {
        Some(v) => match v.parse::<u16>() {
            Ok(r) => r,
            Err(_) => {
                problems.push("invalid split ratio".to_owned());
                ViewLayout::default().ratio_permille
            }
        },
        None => ViewLayout::default().ratio_permille,
    };
    let secondary = parse_opt_key(get("secondary"), "secondary tab", problems);
    let focus_secondary = get("focus") == Some("1");
    let window = match get("win") {
        None | Some("-") => None,
        Some(v) => {
            let parts: Vec<&str> = v.split(',').collect();
            match parts.as_slice() {
                [w, h, m] => match (w.parse(), h.parse()) {
                    (Ok(width), Ok(height)) => Some(WindowGeometry {
                        width,
                        height,
                        maximized: *m == "1",
                    }),
                    _ => {
                        problems.push("invalid window size".to_owned());
                        None
                    }
                },
                _ => {
                    problems.push("invalid window size".to_owned());
                    None
                }
            }
        }
    };
    (
        ViewLayout {
            split,
            ratio_permille,
            secondary,
            focus_secondary,
            folder_panel_hidden: get("folder_panel_hidden") == Some("1"),
            window,
        },
        workspace_root,
    )
}

/// `None` only when the record's path is unreadable.
fn parse_tab<'a>(
    get: &dyn Fn(&str) -> Option<&'a str>,
    problems: &mut Vec<String>,
) -> Option<(Option<TabKey>, TabState)> {
    let path = match get("path") {
        None => None,
        Some(v) => match unescape(v) {
            Some(bytes) if !bytes.is_empty() => Some(PathBuf::from(OsStr::from_bytes(&bytes))),
            _ => {
                problems
                    .push("the tab's file path is unreadable; the tab was not loaded".to_owned());
                return None;
            }
        },
    };
    let key = match get("key").map(str::parse::<u64>) {
        Some(Ok(k)) => Some(TabKey(k)),
        _ => {
            problems.push("missing or invalid tab key; a new key was assigned".to_owned());
            None
        }
    };
    let encoding = match get("enc") {
        None => None,
        Some(v) => match unescape(v).and_then(|b| String::from_utf8(b).ok()) {
            Some(label) if !label.is_empty() => Some(label),
            _ => {
                problems.push("unreadable encoding label ignored".to_owned());
                None
            }
        },
    };
    let title = match get("title") {
        Some(v) => match unescape(v).and_then(|b| String::from_utf8(b).ok()) {
            Some(t) => Some(t),
            None => {
                problems.push("unreadable tab title replaced".to_owned());
                None
            }
        },
        None => None,
    }
    .unwrap_or_else(|| {
        path.as_deref()
            .map_or_else(|| "Untitled".to_owned(), file_title)
    });

    let language = match get("lang") {
        None | Some("auto") => LanguageChoice::Auto,
        Some("plain") => LanguageChoice::Plain,
        Some(v) => match v
            .strip_prefix("id:")
            .and_then(unescape)
            .and_then(|b| String::from_utf8(b).ok())
            .filter(|id| !id.is_empty())
        {
            Some(id) => LanguageChoice::Named(id),
            None => {
                problems.push("invalid language override; automatic detection used".to_owned());
                LanguageChoice::Auto
            }
        },
    };
    let primary = match get("view") {
        None => ViewState::default(),
        Some(v) => parse_view(v).unwrap_or_else(|| {
            problems.push("invalid cursor or scroll position reset".to_owned());
            ViewState::default()
        }),
    };
    let secondary = get("view2").map(|v| {
        parse_view(v).unwrap_or_else(|| {
            problems.push("invalid split view position reset".to_owned());
            ViewState::default()
        })
    });
    // Per-tab split layout; absent in snapshots written before it existed,
    // in which case the restore falls back to the layout record.
    let split = match get("split") {
        None | Some("none") => SplitOrientation::None,
        Some("h") => SplitOrientation::Horizontal,
        Some("v") => SplitOrientation::Vertical,
        Some(other) => {
            problems.push(format!(
                "invalid tab split \"{}\" ignored",
                other.escape_debug()
            ));
            SplitOrientation::None
        }
    };
    let split_ratio = match get("ratio") {
        None => None,
        Some(v) => match v.parse::<u16>() {
            Ok(ratio) => Some(ratio),
            Err(_) => {
                problems.push("invalid tab split ratio ignored".to_owned());
                None
            }
        },
    };
    let mut bookmarks = Vec::new();
    if let Some(v) = get("bm") {
        for item in v.split(',').filter(|s| !s.is_empty()) {
            match item.parse::<u64>() {
                Ok(line) => bookmarks.push(line),
                Err(_) => problems.push(format!(
                    "invalid bookmark \"{}\" skipped",
                    item.escape_debug()
                )),
            }
        }
    }
    let stamp = get("stamp").and_then(|v| {
        let parsed = parse_stamp(v);
        if parsed.is_none() {
            problems.push("invalid file identity ignored".to_owned());
        }
        parsed
    });
    Some((
        key,
        TabState {
            key: key.unwrap_or(TabKey(0)),
            path,
            encoding,
            title,
            language,
            primary,
            secondary,
            split,
            split_ratio,
            bookmarks,
            stamp,
        },
    ))
}

fn parse_view(value: &str) -> Option<ViewState> {
    let parts: Vec<&str> = value.split(',').collect();
    let [cursor, anchor, line, offset] = parts.as_slice() else {
        return None;
    };
    Some(ViewState {
        cursor: cursor.parse().ok()?,
        anchor: match *anchor {
            "-" => None,
            a => Some(a.parse().ok()?),
        },
        scroll_line: line.parse().ok()?,
        scroll_offset: offset.parse().ok()?,
    })
}

fn parse_stamp(value: &str) -> Option<FileStamp> {
    let parts: Vec<&str> = value.split(',').collect();
    let [dev, ino, len, sec, nsec] = parts.as_slice() else {
        return None;
    };
    Some(FileStamp {
        dev: dev.parse().ok()?,
        ino: ino.parse().ok()?,
        len: len.parse().ok()?,
        mtime_sec: sec.parse().ok()?,
        mtime_nsec: nsec.parse().ok()?,
    })
}

// ---------------------------------------------------------------------------
// v0.1 binary sessions
// ---------------------------------------------------------------------------

struct LegacyTab {
    path: Option<PathBuf>,
    title: String,
    cursor_byte: usize,
    language: Option<String>,
    draft: Option<String>,
    original_bytes: Option<Vec<u8>>,
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn read_u8(r: &mut impl Read) -> io::Result<u8> {
    let mut buf = [0u8; 1];
    r.read_exact(&mut buf)?;
    Ok(buf[0])
}

fn read_u32(r: &mut impl Read) -> io::Result<u32> {
    let mut buf = [0u8; 4];
    r.read_exact(&mut buf)?;
    Ok(u32::from_le_bytes(buf))
}

fn read_u64(r: &mut impl Read) -> io::Result<u64> {
    let mut buf = [0u8; 8];
    r.read_exact(&mut buf)?;
    Ok(u64::from_le_bytes(buf))
}

fn read_bytes(r: &mut io::Cursor<&[u8]>) -> io::Result<Vec<u8>> {
    let len = read_u32(r)? as usize;
    let start = r.position() as usize;
    let end = start
        .checked_add(len)
        .filter(|end| *end <= r.get_ref().len())
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "truncated session field"))?;
    let value = r.get_ref()[start..end].to_vec();
    r.set_position(end as u64);
    Ok(value)
}

fn read_opt(r: &mut io::Cursor<&[u8]>, what: &str) -> io::Result<Option<Vec<u8>>> {
    match read_u8(r)? {
        0 => Ok(None),
        1 => Ok(Some(read_bytes(r)?)),
        kind => Err(invalid(format!("invalid {what} tag {kind}"))),
    }
}

fn read_opt_utf8(r: &mut io::Cursor<&[u8]>, what: &str) -> io::Result<Option<String>> {
    read_opt(r, what)?
        .map(|b| String::from_utf8(b).map_err(|_| invalid(format!("non-UTF-8 {what}"))))
        .transpose()
}

fn read_legacy_tab(r: &mut io::Cursor<&[u8]>) -> io::Result<LegacyTab> {
    let path = read_opt(r, "path")?.map(|b| PathBuf::from(OsStr::from_bytes(&b)));
    let title = String::from_utf8(read_bytes(r)?).map_err(|_| invalid("non-UTF-8 title"))?;
    let cursor_byte = usize::try_from(read_u64(r)?).map_err(|_| invalid("cursor out of range"))?;
    let language = read_opt_utf8(r, "language")?;
    let draft = read_opt_utf8(r, "draft")?;
    let original_bytes = read_opt(r, "original bytes")?;
    Ok(LegacyTab {
        path,
        title,
        cursor_byte,
        language,
        draft,
        original_bytes,
    })
}

fn read_legacy_body(r: &mut io::Cursor<&[u8]>, tabs: &mut Vec<LegacyTab>) -> io::Result<u64> {
    let count = read_u32(r)?;
    for _ in 0..count {
        if tabs.len() >= MAX_TABS {
            return Err(invalid(format!("more than {MAX_TABS} tabs")));
        }
        tabs.push(read_legacy_tab(r)?);
    }
    read_u64(r)
}

/// Read a v0.1 session, keeping every tab that precedes any damage.
fn decode_legacy(bytes: &[u8]) -> Decoded {
    let body = &bytes[LEGACY_MAGIC.len()..];
    let mut r = io::Cursor::new(body);
    let mut legacy = Vec::new();
    let mut issues = Vec::new();
    let active = match read_legacy_body(&mut r, &mut legacy) {
        Ok(active) => {
            let remaining = body.len() - r.position() as usize;
            if remaining > 0 {
                issues.push(format!(
                    "The old session has {remaining} unexpected trailing bytes."
                ));
            }
            Some(active)
        }
        Err(error) => {
            issues.push(format!(
                "The old session is damaged after {} tab(s): {error}.",
                legacy.len()
            ));
            None
        }
    };

    let mut state = WorkspaceState::default();
    let mut drafts = Vec::new();
    for (index, tab) in legacy.into_iter().enumerate() {
        let key = TabKey(index as u64 + 1);
        if tab.draft.is_some() || tab.original_bytes.is_some() {
            drafts.push(LegacyDraft {
                key,
                path: tab.path.clone(),
                title: tab.title.clone(),
                draft: tab.draft,
                original_bytes: tab.original_bytes,
            });
        }
        state.tabs.push(TabState {
            key,
            path: tab.path,
            encoding: None,
            title: tab.title,
            language: tab
                .language
                .as_deref()
                .map_or(LanguageChoice::Auto, LanguageChoice::from_legacy),
            primary: ViewState::at(tab.cursor_byte),
            secondary: None,
            split: SplitOrientation::None,
            split_ratio: None,
            bookmarks: Vec::new(),
            stamp: None,
        });
    }
    let has_active = match active {
        Some(index) => match usize::try_from(index).ok().and_then(|i| state.tabs.get(i)) {
            Some(tab) => {
                state.active = Some(tab.key);
                true
            }
            None => {
                if !state.tabs.is_empty() {
                    issues.push(format!(
                        "The old session's active tab {index} is out of range."
                    ));
                }
                false
            }
        },
        None => false,
    };
    state.normalize();
    Decoded {
        state,
        version: 1,
        complete: issues.is_empty(),
        issues,
        has_layout: false,
        has_active,
        legacy_drafts: drafts,
    }
}

#[cfg(test)]
pub(crate) mod legacy_writer {
    //! Test-only writer for the v0.1 format, mirroring the reference encoder.
    use super::LEGACY_MAGIC;
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;

    pub(crate) struct OldTab {
        pub path: Option<PathBuf>,
        pub title: &'static str,
        pub cursor: u64,
        pub language: Option<&'static str>,
        pub draft: Option<&'static str>,
        pub original: Option<&'static [u8]>,
    }

    fn bytes(buf: &mut Vec<u8>, data: &[u8]) {
        buf.extend_from_slice(&(data.len() as u32).to_le_bytes());
        buf.extend_from_slice(data);
    }

    fn opt(buf: &mut Vec<u8>, data: Option<&[u8]>) {
        match data {
            Some(d) => {
                buf.push(1);
                bytes(buf, d);
            }
            None => buf.push(0),
        }
    }

    pub(crate) fn write(tabs: &[OldTab], active: u64) -> Vec<u8> {
        let mut buf = LEGACY_MAGIC.to_vec();
        buf.extend_from_slice(&(tabs.len() as u32).to_le_bytes());
        for tab in tabs {
            opt(
                &mut buf,
                tab.path.as_ref().map(|p| p.as_os_str().as_bytes()),
            );
            bytes(&mut buf, tab.title.as_bytes());
            buf.extend_from_slice(&tab.cursor.to_le_bytes());
            opt(&mut buf, tab.language.map(str::as_bytes));
            opt(&mut buf, tab.draft.map(str::as_bytes));
            opt(&mut buf, tab.original);
        }
        buf.extend_from_slice(&active.to_le_bytes());
        buf
    }
}

#[cfg(test)]
mod tests {
    use super::legacy_writer::{self, OldTab};
    use super::*;

    fn sample() -> WorkspaceState {
        let weird = PathBuf::from(OsStr::from_bytes(b"/tmp/\xFFodd, name=%\t.txt"));
        let mut a = TabState::file(TabKey(7), "/home/user/notes.txt");
        a.primary = ViewState {
            cursor: 12,
            anchor: Some(4),
            scroll_line: 30,
            scroll_offset: -3,
        };
        a.bookmarks = vec![1, 9, 40];
        a.stamp = Some(FileStamp {
            dev: 2049,
            ino: 99,
            len: 1234,
            mtime_sec: 1_700_000_000,
            mtime_nsec: 5,
        });
        let mut b = TabState::untitled(TabKey(3), "Untitled 2\tdraft\n%");
        b.language = LanguageChoice::Named("json".into());
        let mut c = TabState::file(TabKey(11), weird);
        c.language = LanguageChoice::Plain;
        c.secondary = Some(ViewState {
            cursor: 1,
            anchor: None,
            scroll_line: 2,
            scroll_offset: 0,
        });
        WorkspaceState {
            tabs: vec![a, b, c],
            active: Some(TabKey(3)),
            layout: ViewLayout {
                split: SplitOrientation::Vertical,
                ratio_permille: 620,
                secondary: Some(TabKey(11)),
                focus_secondary: true,
                folder_panel_hidden: true,
                window: Some(WindowGeometry {
                    width: 1280,
                    height: 800,
                    maximized: false,
                }),
            },
            parked: vec![ParkedTab {
                tab: TabState::file(TabKey(20), "/mnt/usb/gone.xml"),
                after: Some(TabKey(7)),
                reason: "file not found".into(),
            }],
            workspace_root: Some(PathBuf::from("/home/user/project")),
        }
    }

    #[test]
    fn t052_round_trip_preserves_order_views_language_bookmarks_and_layout() {
        let state = sample();
        let bytes = encode(&state);
        assert!(bytes.is_ascii());
        let decoded = decode(&bytes).unwrap();
        assert!(decoded.complete, "{:?}", decoded.issues);
        assert!(decoded.issues.is_empty());
        assert_eq!(decoded.version, FORMAT_VERSION);
        assert_eq!(decoded.state, state);
        assert_eq!(encode(&decoded.state), bytes);
    }

    #[test]
    fn t052_truncated_snapshot_keeps_complete_records_and_reports() {
        let bytes = encode(&sample());
        // Cut inside the third tab record.
        let third = bytes
            .windows(7)
            .position(|w| w == b"\ntab\tke")
            .and_then(|first| {
                bytes[first + 1..]
                    .windows(5)
                    .position(|w| w == b"\ntab\t")
                    .map(|second| first + 1 + second + 1)
            })
            .and_then(|second| {
                bytes[second..]
                    .windows(5)
                    .position(|w| w == b"\ntab\t")
                    .map(|third| second + third + 1)
            })
            .unwrap();
        let decoded = decode(&bytes[..third + 20]).unwrap();
        assert!(!decoded.complete);
        let keys: Vec<u64> = decoded.state.tabs.iter().map(|t| t.key.0).collect();
        assert_eq!(keys, vec![7, 3]);
        assert!(decoded.has_layout);
        assert!(!decoded.has_active);
        assert!(decoded.issues.iter().any(|i| i.contains("cut short")));
        assert!(decoded.issues.iter().any(|i| i.contains("end marker")));
    }

    #[test]
    fn t052_damaged_fields_fall_back_per_field_and_checksum_detects_edits() {
        let text = String::from_utf8(encode(&sample())).unwrap();
        let edited = text
            .replace("view=12,4,30,-3", "view=12,x,30")
            .replace("bm=1,9,40", "bm=1,zz,40")
            .replace("lang=plain", "lang=id:%G1");
        let decoded = decode(edited.as_bytes()).unwrap();
        assert!(!decoded.complete);
        let tabs = &decoded.state.tabs;
        assert_eq!(tabs.len(), 3);
        assert_eq!(tabs[0].primary, ViewState::default());
        assert_eq!(tabs[0].bookmarks, vec![1, 40]);
        assert_eq!(tabs[0].stamp, sample().tabs[0].stamp);
        assert_eq!(tabs[2].language, LanguageChoice::Auto);
        assert!(decoded.issues.iter().any(|i| i.contains("checksum")));
        assert!(decoded.issues.iter().any(|i| i.contains("bookmark")));
    }

    #[test]
    fn t052_unreadable_path_and_missing_key_are_reported_not_silent() {
        let text = String::from_utf8(encode(&sample())).unwrap();
        let edited = text
            .replace("path=/home/user/notes.txt", "path=%Z")
            .replace("tab\tkey=3\t", "tab\t");
        let decoded = decode(edited.as_bytes()).unwrap();
        assert_eq!(decoded.state.tabs.len(), 2);
        assert!(decoded
            .issues
            .iter()
            .any(|i| i.contains("path is unreadable")));
        let untitled = &decoded.state.tabs[0];
        assert!(untitled.is_untitled());
        assert!(untitled.key.0 > 20, "fresh key must not collide");
        // The active key no longer exists; normalisation picks a tab and says so.
        assert!(decoded.issues.iter().any(|i| i.contains("active tab")));
    }

    #[test]
    fn t066_tab_encoding_round_trips_and_invalid_labels_are_reported() {
        let mut state = WorkspaceState::default();
        let mut tab = TabState::file(TabKey(4), "/tmp/turkce.txt");
        tab.encoding = Some("windows-1254".into());
        state.tabs.push(tab);
        state.active = Some(TabKey(4));
        let bytes = encode(&state);
        let text = String::from_utf8(bytes.clone()).unwrap();
        assert!(text.contains("enc=windows-1254"), "{text}");
        let decoded = decode(&bytes).unwrap();
        assert!(decoded.complete, "{:?}", decoded.issues);
        assert_eq!(
            decoded.state.tabs[0].encoding.as_deref(),
            Some("windows-1254")
        );

        let damaged = text.replace("enc=windows-1254", "enc=%Z");
        let decoded = decode(damaged.as_bytes()).unwrap();
        assert_eq!(decoded.state.tabs[0].encoding, None);
        assert!(decoded
            .issues
            .iter()
            .any(|issue| issue.contains("encoding label")));
    }

    #[test]
    fn t066_per_tab_split_layout_round_trips_and_old_snapshots_default() {
        let mut state = WorkspaceState::default();
        let mut a = TabState::file(TabKey(1), "/tmp/a.txt");
        a.secondary = Some(ViewState::at(3));
        a.split = SplitOrientation::Vertical;
        a.split_ratio = Some(200);
        let mut b = TabState::file(TabKey(2), "/tmp/b.txt");
        b.secondary = Some(ViewState::at(1));
        b.split = SplitOrientation::Horizontal;
        b.split_ratio = Some(730);
        let c = TabState::file(TabKey(3), "/tmp/c.txt");
        state.tabs = vec![a, b, c];
        state.active = Some(TabKey(2));
        state.layout.split = SplitOrientation::Horizontal;
        // Deliberately different from tab b's own ratio so the text edits
        // below only touch the tab records.
        state.layout.ratio_permille = 600;
        state.layout.secondary = Some(TabKey(2));

        let bytes = encode(&state);
        let decoded = decode(&bytes).unwrap();
        assert!(decoded.complete, "{:?}", decoded.issues);
        assert_eq!(decoded.state, state);
        let tabs = &decoded.state.tabs;
        assert_eq!(tabs[0].split, SplitOrientation::Vertical);
        assert_eq!(tabs[0].split_ratio, Some(200));
        assert_eq!(tabs[1].split, SplitOrientation::Horizontal);
        assert_eq!(tabs[1].split_ratio, Some(730));
        assert_eq!(tabs[2].split, SplitOrientation::None);
        assert_eq!(tabs[2].split_ratio, None);

        // A snapshot written before per-tab layout has neither field: the
        // tabs decode as "not recorded" so restore falls back to the layout.
        let text = String::from_utf8(bytes).unwrap();
        let old = text
            .replace("\tsplit=v\tratio=200", "")
            .replace("\tsplit=h\tratio=730", "");
        assert!(!old.contains("ratio=200"), "{old}");
        assert!(old.contains("layout\tsplit=h\tratio=600"), "{old}");
        let decoded = decode(old.as_bytes()).unwrap();
        assert!(decoded
            .state
            .tabs
            .iter()
            .all(|t| t.split == SplitOrientation::None && t.split_ratio.is_none()));
        assert!(decoded.state.tabs[0].secondary.is_some());
        assert_eq!(decoded.state.layout.split, SplitOrientation::Horizontal);

        // Damaged per-tab values fall back and are reported; out-of-range
        // ratios are clamped like the layout ratio.
        let damaged = text
            .replace("\tsplit=v\tratio=200", "\tsplit=diagonal\tratio=x")
            .replace("ratio=730\tbm", "ratio=5000\tbm");
        let decoded = decode(damaged.as_bytes()).unwrap();
        assert!(!decoded.complete);
        assert_eq!(decoded.state.tabs[0].split, SplitOrientation::None);
        assert_eq!(decoded.state.tabs[0].split_ratio, None);
        assert_eq!(decoded.state.tabs[1].split_ratio, Some(950));
        assert!(decoded
            .issues
            .iter()
            .any(|i| i.contains("tab split \"diagonal\"")));
        assert!(decoded.issues.iter().any(|i| i.contains("tab split ratio")));
    }

    #[test]
    fn t052_newer_format_ignores_unknown_records_and_fields() {
        let mut state = WorkspaceState::default();
        state.tabs.push(TabState::file(TabKey(1), "/a"));
        let mut text = String::from_utf8(encode(&state)).unwrap();
        text = text.replacen("RustPad-Workspace 2", "RustPad-Workspace 3", 1);
        text = text.replace("tab\tkey=1", "tab\tfuture=yes\tkey=1");
        text = text.replace("active\t", "minimap\ton=1\nactive\t");
        let decoded = decode(text.as_bytes()).unwrap();
        assert_eq!(decoded.version, 3);
        assert_eq!(decoded.state.tabs[0].path, Some(PathBuf::from("/a")));
        assert_eq!(decoded.issues.len(), 3, "{:?}", decoded.issues);
        assert!(decoded.issues[0].contains("newer RustPad"));
    }

    #[test]
    fn t052_unrecognised_bytes_are_an_error() {
        assert_eq!(decode(b""), Err(DecodeError::Empty));
        assert_eq!(decode(b"garbage\n"), Err(DecodeError::UnknownHeader));
        assert_eq!(
            decode(b"RustPad-Workspace 1\n"),
            Err(DecodeError::UnknownHeader)
        );
        assert_eq!(
            decode(b"RustPad-Workspace 2"),
            Err(DecodeError::UnknownHeader)
        );
    }

    #[test]
    fn t052_reads_v01_session_and_hands_drafts_to_recovery() {
        let bytes = legacy_writer::write(
            &[
                OldTab {
                    path: Some(PathBuf::from("/home/user/test.txt")),
                    title: "test.txt",
                    cursor: 42,
                    language: Some("Plain Text"),
                    draft: None,
                    original: None,
                },
                OldTab {
                    path: None,
                    title: "Untitled",
                    cursor: 3,
                    language: None,
                    draft: Some("hello world"),
                    original: None,
                },
                OldTab {
                    path: Some(PathBuf::from("/tmp/örnek.json")),
                    title: "örnek.json",
                    cursor: 5,
                    language: Some("JSON"),
                    draft: Some("{\"a\": 2}"),
                    original: Some(b"{\"a\": 1}"),
                },
            ],
            2,
        );
        let decoded = decode(&bytes).unwrap();
        assert!(decoded.complete, "{:?}", decoded.issues);
        assert_eq!(decoded.version, 1);
        let s = &decoded.state;
        assert_eq!(s.tabs.len(), 3);
        assert_eq!(s.tabs[0].language, LanguageChoice::Plain);
        assert_eq!(s.tabs[0].primary.cursor, 42);
        assert_eq!(s.tabs[2].language, LanguageChoice::Named("json".into()));
        assert_eq!(s.active, Some(s.tabs[2].key));
        assert_eq!(decoded.legacy_drafts.len(), 2);
        assert_eq!(decoded.legacy_drafts[0].key, s.tabs[1].key);
        assert_eq!(
            decoded.legacy_drafts[0].draft.as_deref(),
            Some("hello world")
        );
        assert_eq!(
            decoded.legacy_drafts[1].original_bytes.as_deref(),
            Some(&b"{\"a\": 1}"[..])
        );
    }

    #[test]
    fn t052_damaged_v01_session_keeps_tabs_before_damage() {
        let full = legacy_writer::write(
            &[
                OldTab {
                    path: Some(PathBuf::from("/a.txt")),
                    title: "a.txt",
                    cursor: 1,
                    language: None,
                    draft: Some("keep me"),
                    original: None,
                },
                OldTab {
                    path: Some(PathBuf::from("/b.txt")),
                    title: "b.txt",
                    cursor: 2,
                    language: None,
                    draft: None,
                    original: None,
                },
            ],
            1,
        );
        let decoded = decode(&full[..full.len() - 12]).unwrap();
        assert!(!decoded.complete);
        assert_eq!(decoded.state.tabs.len(), 1);
        assert_eq!(decoded.legacy_drafts[0].draft.as_deref(), Some("keep me"));
        assert!(decoded.issues[0].contains("after 1 tab"));
    }
}
