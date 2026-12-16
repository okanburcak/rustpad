//! T050 – check the search backends, scopes and UI models against the
//! checked-in reference corpus without modifying `fixtures/search/`.
//!
//! Small corpus cases are read directly from `fixtures/search/reference.json`.
//! Directory and stress trees are materialized only in fresh temporary
//! directories and removed when the test finishes. Every test that writes
//! temporary files also snapshots `fixtures/search/` before and after to prove
//! the original corpus stayed untouched.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustpad_app::find_dialog::{
    FindAction, FindContext, FindDialogModel, FindOutcome, FindRequest, ScopeKind, SearchService,
    StatusKind,
};
use rustpad_app::replace_preview::{
    build_preview, ExclusionReason, PreviewRequest, TargetFingerprint,
};
use rustpad_app::results::{
    ActivationError, BatchError, LiveTarget, Progress as PanelProgress, ResultActivator,
    ResultsModel, RowState, RunState, StaleReason,
};
use rustpad_contracts::{CommandError, DocumentId, Edit, Revision, Version};
use rustpad_search::in_files::{
    self, InFilesOptions, InFilesRequest, InFilesService, SearchEvent, SearchPhase, SearchProgress,
    UnsupportedReason,
};
use rustpad_search::open_tabs::{
    self, HitResolution, TabApplyStatus, TabApproval, TabSnapshot, TabTransactions,
};
use rustpad_search::replace_document::{
    self, plan_replace_all, DocumentSnapshot, ReplaceError, ReplaceScope,
};
use rustpad_search::walk::{self, SkipReason, WalkOptions};
use rustpad_search::{
    literal, regex, Cancellation, CapturedMatch, SearchError, SearchHit, SearchQuery, SearchScope,
    SearchTarget,
};
use rustpad_storage::files::LocalFiles;
use rustpad_storage::{Encoding, FileStore, LoadedText};

type ExpectedCapture = (
    Range<usize>,
    Vec<Option<Range<usize>>>,
    BTreeMap<String, usize>,
);

// ── Minimal JSON parser (no external crates in the workspace) ─────────────

#[derive(Clone, Debug, PartialEq, Eq)]
enum Json {
    Null,
    Bool(bool),
    Number(i64),
    String(String),
    Array(Vec<Json>),
    Object(BTreeMap<String, Json>),
}

impl Json {
    fn get(&self, key: &str) -> &Json {
        match self {
            Json::Object(map) => map
                .get(key)
                .unwrap_or_else(|| panic!("missing JSON key {key}")),
            other => panic!("expected JSON object, got {other:?}"),
        }
    }

    fn maybe(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Object(map) => map.get(key),
            other => panic!("expected JSON object, got {other:?}"),
        }
    }

    fn as_str(&self) -> &str {
        match self {
            Json::String(value) => value,
            other => panic!("expected JSON string, got {other:?}"),
        }
    }

    fn as_bool(&self) -> bool {
        match self {
            Json::Bool(value) => *value,
            other => panic!("expected JSON bool, got {other:?}"),
        }
    }

    fn as_i64(&self) -> i64 {
        match self {
            Json::Number(value) => *value,
            other => panic!("expected JSON number, got {other:?}"),
        }
    }

    fn as_usize(&self) -> usize {
        usize::try_from(self.as_i64()).expect("non-negative JSON integer")
    }

    fn as_array(&self) -> &[Json] {
        match self {
            Json::Array(items) => items,
            other => panic!("expected JSON array, got {other:?}"),
        }
    }
}

struct JsonParser {
    chars: Vec<char>,
    pos: usize,
}

impl JsonParser {
    fn new(text: &str) -> Self {
        Self {
            chars: text.chars().collect(),
            pos: 0,
        }
    }

    fn parse(mut self) -> Json {
        self.skip_ws();
        let value = self.value();
        self.skip_ws();
        assert_eq!(self.pos, self.chars.len(), "trailing data in JSON");
        value
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += 1;
        Some(ch)
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(' ' | '\n' | '\r' | '\t')) {
            self.pos += 1;
        }
    }

    fn value(&mut self) -> Json {
        self.skip_ws();
        match self.peek().expect("unexpected end of JSON") {
            '{' => self.object(),
            '[' => self.array(),
            '"' => Json::String(self.string()),
            't' => {
                self.literal("true");
                Json::Bool(true)
            }
            'f' => {
                self.literal("false");
                Json::Bool(false)
            }
            'n' => {
                self.literal("null");
                Json::Null
            }
            '-' | '0'..='9' => Json::Number(self.number()),
            other => panic!("unexpected JSON character {other:?} at {}", self.pos),
        }
    }

    fn literal(&mut self, word: &str) {
        for expected in word.chars() {
            assert_eq!(self.bump(), Some(expected), "bad JSON literal {word}");
        }
    }

    fn number(&mut self) -> i64 {
        let start = self.pos;
        if self.peek() == Some('-') {
            self.pos += 1;
        }
        while matches!(self.peek(), Some('0'..='9')) {
            self.pos += 1;
        }
        let text: String = self.chars[start..self.pos].iter().collect();
        text.parse()
            .unwrap_or_else(|_| panic!("bad JSON number {text}"))
    }

    fn string(&mut self) -> String {
        assert_eq!(self.bump(), Some('"'), "expected JSON string");
        let mut out = String::new();
        loop {
            let ch = self.bump().expect("unterminated JSON string");
            match ch {
                '"' => return out,
                '\\' => match self.bump().expect("unterminated JSON escape") {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    '/' => out.push('/'),
                    'b' => out.push('\u{0008}'),
                    'f' => out.push('\u{000C}'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'u' => {
                        let first = self.hex4();
                        if (0xD800..=0xDBFF).contains(&first) {
                            assert_eq!(self.bump(), Some('\\'), "short surrogate escape");
                            assert_eq!(self.bump(), Some('u'), "short surrogate escape");
                            let second = self.hex4();
                            assert!(
                                (0xDC00..=0xDFFF).contains(&second),
                                "invalid surrogate pair"
                            );
                            let code = 0x10000 + ((first - 0xD800) << 10) + (second - 0xDC00);
                            out.push(char::from_u32(code).expect("valid surrogate pair"));
                        } else {
                            out.push(char::from_u32(first).expect("valid unicode escape"));
                        }
                    }
                    other => panic!("invalid JSON escape \\{other}"),
                },
                _ => out.push(ch),
            }
        }
    }

    fn hex4(&mut self) -> u32 {
        let mut value = 0u32;
        for _ in 0..4 {
            let ch = self.bump().expect("short unicode escape");
            let digit = ch
                .to_digit(16)
                .unwrap_or_else(|| panic!("invalid hex digit {ch}"));
            value = value * 16 + digit;
        }
        value
    }

    fn array(&mut self) -> Json {
        assert_eq!(self.bump(), Some('['), "expected JSON array");
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(']') {
            self.pos += 1;
            return Json::Array(items);
        }
        loop {
            items.push(self.value());
            self.skip_ws();
            match self.bump() {
                Some(',') => self.skip_ws(),
                Some(']') => break,
                other => panic!("bad JSON array separator {other:?}"),
            }
        }
        Json::Array(items)
    }

    fn object(&mut self) -> Json {
        assert_eq!(self.bump(), Some('{'), "expected JSON object");
        let mut map = BTreeMap::new();
        self.skip_ws();
        if self.peek() == Some('}') {
            self.pos += 1;
            return Json::Object(map);
        }
        loop {
            self.skip_ws();
            let key = self.string();
            self.skip_ws();
            assert_eq!(self.bump(), Some(':'), "expected JSON colon");
            let value = self.value();
            map.insert(key, value);
            self.skip_ws();
            match self.bump() {
                Some(',') => {}
                Some('}') => break,
                other => panic!("bad JSON object separator {other:?}"),
            }
        }
        Json::Object(map)
    }
}

fn workspace_root() -> PathBuf {
    let mut dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    loop {
        let manifest = dir.join("Cargo.toml");
        if fs::read_to_string(&manifest).is_ok_and(|text| text.contains("[workspace]")) {
            return dir;
        }
        assert!(dir.pop(), "workspace root not found");
    }
}

fn search_fixtures_root() -> PathBuf {
    workspace_root().join("fixtures").join("search")
}

fn manifest() -> Json {
    let path = search_fixtures_root().join("reference.json");
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    JsonParser::new(&text).parse()
}

// ── Fixture and temporary-tree helpers ───────────────────────────────────

fn snapshot_tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn visit(base: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        let mut entries = fs::read_dir(dir)
            .unwrap_or_else(|e| panic!("list {}: {e}", dir.display()))
            .map(|entry| entry.expect("directory entry"))
            .collect::<Vec<_>>();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let relative = path
                .strip_prefix(base)
                .expect("path under snapshot root")
                .to_string_lossy()
                .replace('\\', "/");
            let meta = fs::symlink_metadata(&path).expect("snapshot metadata");
            if meta.file_type().is_symlink() {
                let target = fs::read_link(&path).expect("read link");
                out.insert(
                    format!("link:{relative}"),
                    target.to_string_lossy().as_bytes().to_vec(),
                );
            } else if meta.is_dir() {
                out.insert(format!("dir:{relative}"), Vec::new());
                visit(base, &path, out);
            } else {
                let bytes =
                    fs::read(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
                out.insert(format!("file:{relative}"), bytes);
            }
        }
    }

    let mut out = BTreeMap::new();
    visit(root, root, &mut out);
    out
}

struct FixturesSnapshot(BTreeMap<String, Vec<u8>>);

impl FixturesSnapshot {
    fn take() -> Self {
        Self(snapshot_tree(&search_fixtures_root()))
    }

    fn assert_unchanged(&self) {
        assert_eq!(
            self.0,
            snapshot_tree(&search_fixtures_root()),
            "checked-in fixtures/search must never be modified by tests"
        );
    }
}

struct TempTree(PathBuf);

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

impl TempTree {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "rustpad-t050-{tag}-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("create {}: {e}", dir.display()));
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn join(&self, relative: &str) -> PathBuf {
        self.0.join(relative)
    }

    fn write(&self, relative: &str, bytes: &[u8]) -> PathBuf {
        let path = self.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .unwrap_or_else(|e| panic!("create {}: {e}", parent.display()));
        }
        fs::write(&path, bytes).unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
        path
    }
}

impl Drop for TempTree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// ── Corpus parsing / independent expectations ─────────────────────────────

fn query_from_json(value: &Json) -> SearchQuery {
    SearchQuery {
        text: value.get("text").as_str().to_owned(),
        case_sensitive: value.get("case_sensitive").as_bool(),
        whole_word: value.get("whole_word").as_bool(),
        regex: value.get("regex").as_bool(),
        multiline: value.get("multiline").as_bool(),
    }
}

fn literal_query(text: &str) -> SearchQuery {
    SearchQuery {
        text: text.to_owned(),
        case_sensitive: true,
        whole_word: false,
        regex: false,
        multiline: false,
    }
}

fn version(document: u64, revision: u64) -> Version {
    Version {
        document: DocumentId(document),
        revision: Revision(revision),
    }
}

fn range_from_json(value: &Json) -> Range<usize> {
    let pair = value.as_array();
    assert_eq!(pair.len(), 2, "range must have two endpoints");
    pair[0].as_usize()..pair[1].as_usize()
}

fn ranges_from_json(value: &Json) -> Vec<Range<usize>> {
    value.as_array().iter().map(range_from_json).collect()
}

fn optional_range_from_json(value: &Json) -> Option<Range<usize>> {
    match value {
        Json::Null => None,
        _ => Some(range_from_json(value)),
    }
}

fn names_from_json(value: &Json) -> BTreeMap<String, usize> {
    match value {
        Json::Object(map) => map
            .iter()
            .map(|(name, index)| (name.clone(), index.as_usize()))
            .collect(),
        other => panic!("expected names object, got {other:?}"),
    }
}

fn expected_captures(value: &Json) -> Vec<ExpectedCapture> {
    value
        .as_array()
        .iter()
        .map(|entry| {
            let range = range_from_json(entry.get("range"));
            let groups = entry
                .get("groups")
                .as_array()
                .iter()
                .map(optional_range_from_json)
                .collect();
            let names = names_from_json(entry.get("names"));
            (range, groups, names)
        })
        .collect()
}

fn assert_captures(id: &str, label: &str, actual: &[CapturedMatch], expected: &[ExpectedCapture]) {
    assert_eq!(actual.len(), expected.len(), "{id} {label} count");
    for (index, (matched, expected_item)) in actual.iter().zip(expected.iter()).enumerate() {
        assert_eq!(
            &matched.range, &expected_item.0,
            "{id} {label}[{index}] range"
        );
        assert_eq!(
            &matched.groups, &expected_item.1,
            "{id} {label}[{index}] groups"
        );
        assert_eq!(
            &matched.names, &expected_item.2,
            "{id} {label}[{index}] names"
        );
    }
    for pair in actual.windows(2) {
        assert!(
            pair[0].range.end <= pair[1].range.start,
            "{id} {label}: overlapping matches"
        );
    }
}

fn hex_digit(byte: u8) -> u8 {
    match byte {
        b'0'..=b'9' => byte - b'0',
        b'a'..=b'f' => byte - b'a' + 10,
        b'A'..=b'F' => byte - b'A' + 10,
        other => panic!("invalid hex byte {other}"),
    }
}

fn decode_hex(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    assert_eq!(bytes.len() % 2, 0, "hex text must have even length");
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| (hex_digit(pair[0]) << 4) | hex_digit(pair[1]))
        .collect()
}

fn encoding_from_name(name: &str) -> Encoding {
    match name {
        "utf-8" => Encoding::Utf8,
        "utf-8-bom" => Encoding::Utf8Bom,
        "utf-16le-bom" => Encoding::Utf16LeBom,
        "utf-16be-bom" => Encoding::Utf16BeBom,
        other => panic!("unknown encoding {other}"),
    }
}

/// Independent one-based line/column calculation (CRLF is one break).
fn expected_line_col(text: &str, byte: usize) -> (usize, usize) {
    assert!(text.is_char_boundary(byte));
    let mut line = 1usize;
    let mut column = 1usize;
    let mut after_cr = false;
    for ch in text[..byte].chars() {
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
    (line, column)
}

/// Full physical line containing `byte`, without CR/LF terminators.
fn expected_line_text(text: &str, byte: usize) -> String {
    let line_start = text[..byte]
        .rfind(['\n', '\r'])
        .map_or(0, |index| index + 1);
    let line_end = text[byte..]
        .find(['\n', '\r'])
        .map_or(text.len(), |offset| byte + offset);
    text[line_start..line_end].to_owned()
}

fn replace_ranges(text: &str, ranges: &[Range<usize>], replacement: &str) -> String {
    let mut out = text.to_owned();
    for range in ranges.iter().rev() {
        out.replace_range(range.clone(), replacement);
    }
    out
}

fn apply_expansions(text: &str, edits: &[(Range<usize>, String)]) -> String {
    let mut out = text.to_owned();
    for (range, replacement) in edits.iter().rev() {
        out.replace_range(range.clone(), replacement);
    }
    out
}

fn assert_make_file_hit(id: &str, text: &str, range: &Range<usize>) {
    let path = Path::new("/corpus/virtual.txt");
    let hit = in_files::make_file_hit(path, text, range.clone())
        .unwrap_or_else(|| panic!("{id}: make_file_hit rejected {range:?}"));
    let (line, column) = expected_line_col(text, range.start);
    assert_eq!(
        (hit.line, hit.column),
        (line, column),
        "{id} line/column for {range:?}"
    );
    assert_eq!(
        hit.preview,
        expected_line_text(text, range.start),
        "{id} preview for {range:?}"
    );
    assert_eq!(hit.range, *range, "{id} range");
    assert_eq!(
        hit.target,
        SearchTarget::File(path.to_path_buf()),
        "{id} target"
    );
}

fn hit_from_range(target: SearchTarget, text: &str, range: Range<usize>) -> SearchHit {
    let (line, column) = expected_line_col(text, range.start);
    let preview = expected_line_text(text, range.start);
    SearchHit {
        target,
        range,
        line,
        column,
        preview,
    }
}

fn walk_skip_reason(result: &walk::WalkResult, path: &Path) -> Option<SkipReason> {
    result
        .skipped
        .iter()
        .find(|skip| skip.path == path)
        .map(|skip| skip.reason.clone())
}

// ── Fake app hosts / activators ───────────────────────────────────────────

struct FakeDoc {
    version: Version,
    text: String,
    undo: Vec<String>,
}

#[derive(Default)]
struct FakeTabs {
    docs: RefCell<BTreeMap<u64, FakeDoc>>,
    replace_calls: RefCell<Vec<Version>>,
}

impl FakeTabs {
    fn open(&self, version: Version, text: &str) {
        self.docs.borrow_mut().insert(
            version.document.0,
            FakeDoc {
                version,
                text: text.to_owned(),
                undo: Vec::new(),
            },
        );
    }

    fn close(&self, document: DocumentId) {
        self.docs.borrow_mut().remove(&document.0);
    }

    fn text(&self, document: DocumentId) -> Option<String> {
        self.docs
            .borrow()
            .get(&document.0)
            .map(|doc| doc.text.clone())
    }

    fn undo_depth(&self, document: DocumentId) -> usize {
        self.docs
            .borrow()
            .get(&document.0)
            .map_or(0, |doc| doc.undo.len())
    }
}

impl TabTransactions for FakeTabs {
    fn live_version(&self, document: DocumentId) -> Option<Version> {
        self.docs.borrow().get(&document.0).map(|doc| doc.version)
    }

    fn replace(&self, expected: Version, edit: &Edit) -> Result<Version, CommandError> {
        self.replace_calls.borrow_mut().push(expected);
        let mut docs = self.docs.borrow_mut();
        let Some(doc) = docs.get_mut(&expected.document.0) else {
            return Err(CommandError::WrongDocument);
        };
        if doc.version != expected {
            return Err(CommandError::StaleRevision);
        }
        if doc.text.get(edit.range.clone()).is_none() {
            return Err(CommandError::InvalidSelection);
        }
        doc.undo.push(doc.text.clone());
        doc.text
            .replace_range(edit.range.clone(), &edit.replacement);
        doc.version = Version {
            document: expected.document,
            revision: Revision(expected.revision.0 + 1),
        };
        Ok(doc.version)
    }
}

#[derive(Default)]
struct FakeActivator {
    documents: RefCell<BTreeMap<u64, LiveTarget>>,
    files: RefCell<BTreeMap<PathBuf, LiveTarget>>,
    opened: RefCell<Vec<PathBuf>>,
    revealed: RefCell<Vec<(Version, Range<usize>)>>,
}

impl ResultActivator for FakeActivator {
    fn document(&self, id: DocumentId) -> Option<LiveTarget> {
        self.documents.borrow().get(&id.0).cloned()
    }

    fn open_file(&self, path: &Path) -> Result<LiveTarget, String> {
        self.opened.borrow_mut().push(path.to_path_buf());
        self.files
            .borrow()
            .get(path)
            .cloned()
            .ok_or_else(|| "No such file".to_owned())
    }

    fn reveal(&self, version: Version, range: Range<usize>) {
        self.revealed.borrow_mut().push((version, range));
    }
}

// ── Directory / stress fixtures (temporary only) ──────────────────────────

struct DirectoryEntry {
    relative: String,
    path: PathBuf,
    bytes: Vec<u8>,
    content: Option<String>,
    encoding: Option<Encoding>,
    status: String,
    expected_matches: Vec<Range<usize>>,
    expected_count: usize,
}

fn materialize_directory(tree: &TempTree, directory: &Json) -> Vec<DirectoryEntry> {
    let mut entries = Vec::new();
    for entry in directory.get("files").as_array() {
        let relative = entry.get("path").as_str().to_owned();
        let status = entry.get("status").as_str().to_owned();
        let expected_matches = ranges_from_json(entry.get("expected_matches"));
        let expected_count = entry.get("expected_count").as_usize();
        assert_eq!(
            expected_matches.len(),
            expected_count,
            "{relative} corpus count"
        );
        if let Some(hex) = entry.maybe("hex") {
            let bytes = decode_hex(hex.as_str());
            let path = tree.write(&relative, &bytes);
            entries.push(DirectoryEntry {
                relative,
                path,
                bytes,
                content: None,
                encoding: None,
                status,
                expected_matches,
                expected_count,
            });
        } else {
            let encoding = encoding_from_name(entry.get("encoding").as_str());
            let content = entry.get("content").as_str().to_owned();
            let bytes = encoding.encode(&content);
            let path = tree.write(&relative, &bytes);
            entries.push(DirectoryEntry {
                relative,
                path,
                bytes,
                content: Some(content),
                encoding: Some(encoding),
                status,
                expected_matches,
                expected_count,
            });
        }
    }
    entries
}

#[derive(Clone, Debug)]
struct StressSpec {
    seed: u64,
    folders: usize,
    files_per_folder: usize,
    lines_per_file: usize,
    binary_files_per_folder: usize,
    empty_files_per_folder: usize,
    symlink_loop: bool,
    query: SearchQuery,
    expected_text_files: usize,
    expected_matches: usize,
    expected_binary_files: usize,
    expected_empty_files: usize,
    expected_regular_files: usize,
    expected_first_match: Range<usize>,
    expected_last_match: Range<usize>,
    expected_file_length: usize,
}

fn stress_spec_from_json(value: &Json) -> StressSpec {
    StressSpec {
        seed: value.get("seed").as_usize() as u64,
        folders: value.get("folders").as_usize(),
        files_per_folder: value.get("files_per_folder").as_usize(),
        lines_per_file: value.get("lines_per_file").as_usize(),
        binary_files_per_folder: value.get("binary_files_per_folder").as_usize(),
        empty_files_per_folder: value.get("empty_files_per_folder").as_usize(),
        symlink_loop: value.get("symlink_loop").as_bool(),
        query: query_from_json(value.get("query")),
        expected_text_files: value.get("expected_text_files").as_usize(),
        expected_matches: value.get("expected_matches").as_usize(),
        expected_binary_files: value.get("expected_binary_files").as_usize(),
        expected_empty_files: value.get("expected_empty_files").as_usize(),
        expected_regular_files: value.get("expected_regular_files").as_usize(),
        expected_first_match: range_from_json(value.get("expected_first_match")),
        expected_last_match: range_from_json(value.get("expected_last_match")),
        expected_file_length: value.get("expected_file_length").as_usize(),
    }
}

fn generate_stress(root: &Path, spec: &StressSpec) -> io::Result<()> {
    fs::create_dir_all(root)?;
    let seed_bytes = spec.seed.to_le_bytes();
    for folder in 0..spec.folders {
        let dir = root.join(format!("dir_{folder:02}"));
        fs::create_dir_all(&dir)?;
        for file in 0..spec.files_per_folder {
            let mut content = format!("folder={folder:02} file={file:02}\n");
            for line in 0..spec.lines_per_file {
                content.push_str(&format!(
                    "row={line:02} folder={folder:02} file={file:02} token=needle\n"
                ));
            }
            fs::write(dir.join(format!("file_{file:02}.txt")), content.as_bytes())?;
        }
        for binary in 0..spec.binary_files_per_folder {
            let mut bytes = b"needle\x00".to_vec();
            bytes.extend_from_slice(&seed_bytes);
            bytes.extend_from_slice(&[0xff, 0xfe]);
            fs::write(dir.join(format!("binary_{binary:02}.bin")), bytes)?;
        }
        for empty in 0..spec.empty_files_per_folder {
            fs::write(dir.join(format!("empty_{empty:02}.txt")), b"")?;
        }
    }
    #[cfg(unix)]
    if spec.symlink_loop {
        use std::os::unix::fs::symlink;
        symlink(".", root.join("loop"))?;
    }
    Ok(())
}

fn wait_for_event<F>(receiver: &mpsc::Receiver<SearchEvent>, predicate: F) -> SearchEvent
where
    F: Fn(&SearchEvent) -> bool,
{
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .unwrap_or_default();
        match receiver.recv_timeout(remaining) {
            Ok(event) if predicate(&event) => return event,
            Ok(_) => {}
            Err(error) => panic!("timed out or disconnected waiting for event: {error:?}"),
        }
    }
}

// ── Corpus tests ──────────────────────────────────────────────────────────

#[test]
fn t050_corpus_literal_backend_scopes_and_hit_positions() {
    let fixtures = FixturesSnapshot::take();
    let manifest = manifest();
    let cancel = Cancellation::default();
    let mut cases = 0usize;

    for case in manifest.get("literal").as_array() {
        cases += 1;
        let id = case.get("id").as_str();
        let text = case.get("text").as_str();
        let query = query_from_json(case.get("query"));
        let scope = range_from_json(case.get("scope"));
        let expected = ranges_from_json(case.get("expected_matches"));
        let expected_count = case.get("expected_count").as_usize();
        assert_eq!(expected.len(), expected_count, "{id} fixture count");

        let actual = literal::find_all(text, &query, scope.clone(), &cancel)
            .unwrap_or_else(|e| panic!("{id}: {e}"));
        assert_eq!(actual, expected, "{id}");
        assert_eq!(actual.len(), expected_count, "{id}");
        for pair in actual.windows(2) {
            assert!(
                pair[0].end <= pair[1].start,
                "{id}: overlapping matches {actual:?}"
            );
        }
        for range in &actual {
            assert!(text.is_char_boundary(range.start), "{id}: {range:?}");
            assert!(text.is_char_boundary(range.end), "{id}: {range:?}");
            assert!(range.start >= scope.start && range.end <= scope.end, "{id}");
            assert_make_file_hit(id, text, range);
        }

        // The same corpus snapshot through the replace backend.
        let snapshot = DocumentSnapshot::new(version(1, 1), text);
        let via_replace =
            replace_document::find_matches(snapshot, &query, &ReplaceScope::Document, &cancel)
                .unwrap_or_else(|e| panic!("{id} replace backend: {e}"));
        let replace_ranges: Vec<Range<usize>> = via_replace
            .iter()
            .map(|matched| matched.range.clone())
            .collect();
        assert_eq!(replace_ranges, expected, "{id} replace backend ranges");
        for matched in &via_replace {
            assert_eq!(matched.groups, vec![Some(matched.range.clone())], "{id}");
            assert!(matched.names.is_empty(), "{id}");
        }
    }
    assert_eq!(cases, 11, "reference literal corpus changed unexpectedly");
    fixtures.assert_unchanged();
}

#[test]
fn t050_corpus_regex_captures_expansion_and_preview() {
    let fixtures = FixturesSnapshot::take();
    let manifest = manifest();
    let cancel = Cancellation::default();
    let mut valid_cases = 0usize;

    for case in manifest.get("regex").as_array() {
        let id = case.get("id").as_str();
        let text = case.get("text").as_str();
        let query = query_from_json(case.get("query"));
        let scope = range_from_json(case.get("scope"));
        if let Some(error) = case.maybe("expected_error") {
            assert_eq!(error.as_str(), "InvalidQuery", "{id}");
            match regex::find_all(text, &query, scope, &cancel) {
                Err(SearchError::InvalidQuery(_)) => {}
                other => panic!("{id}: expected InvalidQuery, got {other:?}"),
            }
            continue;
        }
        valid_cases += 1;
        let actual = regex::find_all(text, &query, scope.clone(), &cancel)
            .unwrap_or_else(|e| panic!("{id}: {e}"));
        let expected = expected_captures(case.get("expected_matches"));
        assert_eq!(actual.len(), case.get("expected_count").as_usize(), "{id}");
        assert_captures(id, "document", &actual, &expected);
        for matched in &actual {
            assert_eq!(
                matched.groups.first().cloned().flatten(),
                Some(matched.range.clone()),
                "{id}: group 0 must be the whole match"
            );
            for group in matched.groups.iter().flatten() {
                assert!(group.start <= group.end, "{id}: inverted group {group:?}");
                assert!(
                    text.is_char_boundary(group.start) && text.is_char_boundary(group.end),
                    "{id}: capture {group:?} splits a scalar"
                );
            }
            assert_make_file_hit(id, text, &matched.range);
        }

        if let Some(replacement) = case.maybe("replacement") {
            let replacement = replacement.as_str();
            let expanded = regex::expand_replacement(text, &actual[0], replacement)
                .unwrap_or_else(|e| panic!("{id} expand: {e}"));
            assert_eq!(expanded, case.get("expected_expansion").as_str(), "{id}");

            let snapshot = DocumentSnapshot::new(version(1, 1), text);
            let plan = plan_replace_all(
                snapshot,
                &query,
                replacement,
                &ReplaceScope::Document,
                &cancel,
            )
            .unwrap_or_else(|e| panic!("{id} plan: {e}"))
            .unwrap_or_else(|| panic!("{id}: replacement must change text"));
            assert_eq!(plan.match_count, actual.len(), "{id}");
            assert_eq!(plan.edits.len(), actual.len(), "{id}");
            let mut expansions = Vec::new();
            for (edit, matched) in plan.edits.iter().zip(actual.iter()) {
                let expected_edit = regex::expand_replacement(text, matched, replacement)
                    .unwrap_or_else(|e| panic!("{id} edit expansion: {e}"));
                assert_eq!(edit.range, matched.range, "{id}");
                assert_eq!(edit.original, &text[matched.range.clone()], "{id}");
                assert_eq!(edit.replacement, expected_edit, "{id}");
                expansions.push((edit.range.clone(), edit.replacement.clone()));
            }
            let expected_preview = apply_expansions(text, &expansions);
            let transaction = plan
                .commit(snapshot)
                .expect("plan commits against its snapshot");
            let mut local = text.to_owned();
            let inverse = transaction.apply(&mut local).expect("transaction applies");
            assert_eq!(local, expected_preview, "{id} replacement preview");
            if id == "regex_named_captures" {
                assert_eq!(local, "07/03/2024 and 31/12/2025", "{id}");
            }
            inverse.apply(&mut local).expect("inverse restores preview");
            assert_eq!(local, text, "{id}: undo restores original text");
        }
    }
    assert_eq!(
        valid_cases, 6,
        "reference regex corpus changed unexpectedly"
    );

    // Open-tab regex captures and per-match replacement preview.
    let named = manifest
        .get("regex")
        .as_array()
        .iter()
        .find(|case| case.get("id").as_str() == "regex_named_captures")
        .expect("regex_named_captures");
    let named_text = named.get("text").as_str();
    let named_query = query_from_json(named.get("query"));
    let named_replacement = named.get("replacement").as_str();
    let snapshot = TabSnapshot::new(version(42, 1), None, "positions", false, named_text);
    let results = open_tabs::search_open_tabs(&[snapshot], &named_query, &cancel).unwrap();
    assert_eq!(results.total_matches(), 2);
    let preview = open_tabs::preview_replacements(&results, named_replacement, &cancel).unwrap();
    let plan = preview.tab(DocumentId(42)).expect("replacement plan");
    assert_eq!(plan.edits.len(), 2);
    assert_eq!(plan.edits[0].range, 0..10);
    assert_eq!(plan.edits[0].original, "2024-03-07");
    assert_eq!(plan.edits[0].replacement, "07/03/2024");
    assert_eq!(plan.edits[1].replacement, "31/12/2025");
    assert_eq!(plan.preview_text(), "07/03/2024 and 31/12/2025");
    assert!(matches!(
        open_tabs::preview_replacements(&results, "$nope", &cancel),
        Err(SearchError::InvalidReplacement(_))
    ));
    fixtures.assert_unchanged();
}

#[test]
fn t050_corpus_selection_scopes_and_replacement_preserve_outside() {
    let fixtures = FixturesSnapshot::take();
    let manifest = manifest();
    let cancel = Cancellation::default();
    let mut cases = 0usize;

    for case in manifest.get("selection").as_array() {
        cases += 1;
        let id = case.get("id").as_str();
        let kind = case.get("kind").as_str();
        let text = case.get("text").as_str();
        let query = query_from_json(case.get("query"));
        let selection = range_from_json(case.get("selection"));
        let snapshot = DocumentSnapshot::new(version(7, 2), text);
        let invalid = case.maybe("expected_error").is_some();
        if invalid {
            assert_eq!(case.get("expected_error").as_str(), "InvalidScope", "{id}");
        }

        if kind == "literal" {
            let document = literal::find_all(text, &query, 0..text.len(), &cancel)
                .unwrap_or_else(|e| panic!("{id} document: {e}"));
            assert_eq!(
                document,
                ranges_from_json(case.get("expected_document_matches")),
                "{id} document"
            );
            assert_eq!(
                document.len(),
                case.get("expected_document_count").as_usize(),
                "{id} document count"
            );
            for range in &document {
                assert_make_file_hit(id, text, range);
            }
            let via_replace =
                replace_document::find_matches(snapshot, &query, &ReplaceScope::Document, &cancel)
                    .unwrap_or_else(|e| panic!("{id} replace document: {e}"));
            let document_replace_ranges: Vec<Range<usize>> = via_replace
                .iter()
                .map(|matched| matched.range.clone())
                .collect();
            assert_eq!(
                document_replace_ranges,
                ranges_from_json(case.get("expected_document_matches")),
                "{id} replace document ranges"
            );

            if invalid {
                assert_eq!(
                    literal::find_all(text, &query, selection.clone(), &cancel),
                    Err(SearchError::InvalidScope),
                    "{id}"
                );
                assert!(matches!(
                    replace_document::find_matches(
                        snapshot,
                        &query,
                        &ReplaceScope::Selection(selection.clone()),
                        &cancel,
                    ),
                    Err(ReplaceError::Search(SearchError::InvalidScope))
                ));
                continue;
            }

            let selected = literal::find_all(text, &query, selection.clone(), &cancel)
                .unwrap_or_else(|e| panic!("{id} selection: {e}"));
            let expected_selected = ranges_from_json(case.get("expected_selection_matches"));
            assert_eq!(selected, expected_selected, "{id} selection");
            assert_eq!(
                selected.len(),
                case.get("expected_selection_count").as_usize(),
                "{id} selection count"
            );
            for range in &selected {
                assert!(range.start >= selection.start && range.end <= selection.end);
                assert_make_file_hit(id, text, range);
            }
            if selection.is_empty() {
                assert!(selected.is_empty(), "{id}: empty selection has no hits");
                assert!(matches!(
                    replace_document::find_matches(
                        snapshot,
                        &query,
                        &ReplaceScope::Selection(selection.clone()),
                        &cancel,
                    ),
                    Err(ReplaceError::Search(SearchError::InvalidScope))
                ));
                continue;
            }
            let scope = ReplaceScope::Selection(selection.clone());
            let via_selection = replace_document::find_matches(snapshot, &query, &scope, &cancel)
                .unwrap_or_else(|e| panic!("{id} replace selection: {e}"));
            let selected_replace: Vec<Range<usize>> = via_selection
                .iter()
                .map(|matched| matched.range.clone())
                .collect();
            assert_eq!(
                selected_replace, expected_selected,
                "{id} replace selection"
            );
            if !selected.is_empty() {
                let plan = plan_replace_all(snapshot, &query, "ZZ", &scope, &cancel)
                    .unwrap_or_else(|e| panic!("{id} plan: {e}"))
                    .unwrap_or_else(|| panic!("{id}: selection replacement changes text"));
                assert_eq!(plan.match_count, selected.len(), "{id}");
                let scope_after = plan.scope_after();
                let transaction = plan.commit(snapshot).expect("selection plan commits");
                let mut local = text.to_owned();
                transaction
                    .apply(&mut local)
                    .expect("selection edit applies");
                assert_eq!(
                    local,
                    replace_ranges(text, &selected, "ZZ"),
                    "{id} changed only selected hits"
                );
                assert_eq!(
                    &local[..scope_after.start],
                    &text[..selection.start],
                    "{id} prefix outside selection preserved"
                );
                assert_eq!(
                    &local[scope_after.end..],
                    &text[selection.end..],
                    "{id} suffix outside selection preserved"
                );
            }
        } else {
            let document = regex::find_all(text, &query, 0..text.len(), &cancel)
                .unwrap_or_else(|e| panic!("{id} regex document: {e}"));
            let expected_document = expected_captures(case.get("expected_document_matches"));
            assert_eq!(
                document.len(),
                case.get("expected_document_count").as_usize(),
                "{id} document count"
            );
            assert_captures(id, "document", &document, &expected_document);
            for matched in &document {
                assert_make_file_hit(id, text, &matched.range);
            }
            if invalid {
                assert_eq!(
                    regex::find_all(text, &query, selection.clone(), &cancel),
                    Err(SearchError::InvalidScope),
                    "{id}"
                );
                assert!(matches!(
                    replace_document::find_matches(
                        snapshot,
                        &query,
                        &ReplaceScope::Selection(selection.clone()),
                        &cancel,
                    ),
                    Err(ReplaceError::Search(SearchError::InvalidScope))
                ));
                continue;
            }
            let selected = regex::find_all(text, &query, selection.clone(), &cancel)
                .unwrap_or_else(|e| panic!("{id} regex selection: {e}"));
            let expected_selection = expected_captures(case.get("expected_selection_matches"));
            assert_eq!(
                selected.len(),
                case.get("expected_selection_count").as_usize(),
                "{id} selection count"
            );
            assert_captures(id, "selection", &selected, &expected_selection);
            let scope = ReplaceScope::Selection(selection.clone());
            let via_selection = replace_document::find_matches(snapshot, &query, &scope, &cancel)
                .unwrap_or_else(|e| panic!("{id} replace regex selection: {e}"));
            let selected_ranges: Vec<Range<usize>> =
                selected.iter().map(|m| m.range.clone()).collect();
            let replace_ranges_out: Vec<Range<usize>> = via_selection
                .iter()
                .map(|matched| matched.range.clone())
                .collect();
            assert_eq!(replace_ranges_out, selected_ranges, "{id}");
            for matched in &selected {
                assert_make_file_hit(id, text, &matched.range);
            }
            if !selected_ranges.is_empty() {
                let plan = plan_replace_all(snapshot, &query, "ZZ", &scope, &cancel)
                    .unwrap_or_else(|e| panic!("{id} regex plan: {e}"))
                    .unwrap_or_else(|| panic!("{id}: regex selection replacement changes text"));
                assert_eq!(plan.match_count, selected_ranges.len(), "{id}");
                let scope_after = plan.scope_after();
                let transaction = plan.commit(snapshot).expect("regex selection plan commits");
                let mut local = text.to_owned();
                transaction.apply(&mut local).expect("regex edit applies");
                assert_eq!(
                    local,
                    replace_ranges(text, &selected_ranges, "ZZ"),
                    "{id} changed only selected regex hits"
                );
                assert_eq!(
                    &local[..scope_after.start],
                    &text[..selection.start],
                    "{id} regex prefix outside selection preserved"
                );
                assert_eq!(
                    &local[scope_after.end..],
                    &text[selection.end..],
                    "{id} regex suffix outside selection preserved"
                );
            }
        }
    }
    assert_eq!(cases, 5, "reference selection corpus changed unexpectedly");
    fixtures.assert_unchanged();
}

#[test]
fn t050_corpus_directory_walk_search_progress_and_preview() {
    let fixtures = FixturesSnapshot::take();
    let manifest = manifest();
    let directory = manifest.get("directory");
    let query = query_from_json(directory.get("query"));
    let tree = TempTree::new("directory");
    let entries = materialize_directory(&tree, directory);
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        for link in directory.get("symlinks").as_array() {
            let path = tree.join(link.get("path").as_str());
            let target = link.get("target").as_str();
            symlink(target, &path).unwrap_or_else(|e| panic!("symlink {}: {e}", path.display()));
            assert!(fs::symlink_metadata(&path)
                .expect("symlink metadata")
                .file_type()
                .is_symlink());
        }
    }
    let temp_before = snapshot_tree(tree.path());
    let cancel = Cancellation::default();

    // Walker: exact candidate set, duplicate-free, plus typed skips.
    let walked = walk::walk([tree.path()], &WalkOptions::default(), &cancel).unwrap();
    let expected_candidates: BTreeSet<PathBuf> = entries
        .iter()
        .filter(|entry| entry.content.is_some())
        .map(|entry| entry.path.clone())
        .collect();
    let actual_candidates: BTreeSet<PathBuf> = walked
        .candidates
        .iter()
        .map(|candidate| candidate.to_path_buf())
        .collect();
    assert_eq!(actual_candidates, expected_candidates);
    assert_eq!(
        actual_candidates.len(),
        directory.get("expected_searched_files").as_usize()
    );
    assert!(walked.errors.is_empty(), "{:?}", walked.errors);
    assert_eq!(
        walk_skip_reason(&walked, &tree.join("binary.bin")),
        Some(SkipReason::Binary)
    );
    let invalid_skip = walk_skip_reason(&walked, &tree.join("invalid_utf16.bin"))
        .expect("invalid UTF-16 file must be skipped");
    assert!(matches!(
        invalid_skip,
        SkipReason::UnsupportedEncoding {
            encoding: Encoding::Utf16LeBom,
            ..
        }
    ));
    #[cfg(unix)]
    {
        assert_eq!(
            walk_skip_reason(&walked, &tree.join("loop")),
            Some(SkipReason::SymlinkDirectory)
        );
    }

    // Folder search: typed unsupported diagnostics, bounded batches, progress.
    let options = InFilesOptions::default().with_batch_size(2);
    let request =
        InFilesRequest::new(tree.path().to_path_buf(), query.clone()).with_options(options);
    let mut events = Vec::new();
    let summary = in_files::search_folder(&request, &cancel, |event| events.push(event)).unwrap();
    assert_eq!(
        summary.files_scanned,
        directory.get("expected_searched_files").as_usize()
    );
    assert_eq!(
        summary.files_matched,
        directory.get("expected_files_with_matches").as_usize()
    );
    assert_eq!(
        summary.matches,
        directory.get("expected_total_matches").as_usize()
    );
    assert!(summary.errors.is_empty(), "{:?}", summary.errors);
    assert_eq!(summary.duplicates_removed, 0);
    assert_eq!(
        summary.unsupported.len(),
        directory.get("expected_skipped_binary").as_usize()
            + directory
                .get("expected_skipped_invalid_encoding")
                .as_usize()
    );
    assert!(summary.unsupported.iter().any(|file| {
        file.path == tree.join("binary.bin") && file.reason == UnsupportedReason::Binary
    }));
    assert!(summary.unsupported.iter().any(|file| {
        file.path == tree.join("invalid_utf16.bin")
            && matches!(
                &file.reason,
                UnsupportedReason::UnsupportedEncoding { encoding, .. }
                    if *encoding == Encoding::Utf16LeBom
            )
    }));
    assert_eq!(
        walk_skip_reason(&walked, &tree.join("binary.bin")),
        Some(SkipReason::Binary)
    );

    let progress: Vec<SearchProgress> = events
        .iter()
        .filter_map(|event| match event {
            SearchEvent::Progress { progress, .. } => Some(*progress),
            _ => None,
        })
        .collect();
    assert_eq!(progress.first().unwrap().phase, SearchPhase::Walking);
    assert_eq!(progress.first().unwrap().total, None);
    let searching: Vec<SearchProgress> = progress
        .iter()
        .copied()
        .filter(|progress| progress.phase == SearchPhase::Searching)
        .collect();
    let expected_total = directory.get("expected_searched_files").as_usize();
    assert!(searching
        .iter()
        .all(|progress| progress.total == Some(expected_total)));
    assert!(searching
        .windows(2)
        .all(|pair| pair[0].searched <= pair[1].searched));
    let last = searching.last().expect("final progress");
    assert_eq!(last.searched, expected_total);
    assert_eq!(
        last.matches,
        directory.get("expected_total_matches").as_usize()
    );
    assert_eq!(
        last.files_with_matches,
        directory.get("expected_files_with_matches").as_usize()
    );
    assert_eq!(
        last.unsupported,
        directory.get("expected_skipped_binary").as_usize()
            + directory
                .get("expected_skipped_invalid_encoding")
                .as_usize()
    );
    assert_eq!(last.fraction(), Some(1.0));

    let mut batches = 0usize;
    let mut all_hits = Vec::new();
    let mut unsupported_events = Vec::new();
    for event in &events {
        match event {
            SearchEvent::Batch { run, hits } => {
                assert_eq!(*run, in_files::RunId::LOCAL);
                assert!(!hits.is_empty(), "empty batches must not be emitted");
                assert!(
                    hits.len() <= 2,
                    "batch of {} exceeds requested size",
                    hits.len()
                );
                batches += 1;
                all_hits.extend(hits.clone());
            }
            SearchEvent::Unsupported { run, file } => {
                assert_eq!(*run, in_files::RunId::LOCAL);
                unsupported_events.push((file.path.clone(), file.reason.clone()));
            }
            _ => {}
        }
    }
    assert_eq!(batches, 5, "10 hits in batches of 2");
    assert_eq!(all_hits.len(), expected_total_matches(directory));
    assert_eq!(unsupported_events.len(), 2);

    let mut hits_by_path: BTreeMap<PathBuf, Vec<SearchHit>> = BTreeMap::new();
    for hit in &all_hits {
        match &hit.target {
            SearchTarget::File(path) => hits_by_path
                .entry(path.clone())
                .or_default()
                .push(hit.clone()),
            other => panic!("directory hits must target files, got {other:?}"),
        }
    }
    let mut files_with_hits = 0usize;
    for entry in &entries {
        let file_hits = hits_by_path.get(&entry.path).cloned().unwrap_or_default();
        if let Some(content) = &entry.content {
            assert_eq!(entry.status, "text", "{}", entry.relative);
            let encoding = entry.encoding.expect("text entry encoding");
            let loaded = LoadedText::from_bytes(&entry.bytes)
                .unwrap_or_else(|e| panic!("{}: {e}", entry.relative));
            assert_eq!(&loaded.text, content, "{}", entry.relative);
            assert_eq!(loaded.format.encoding, encoding, "{}", entry.relative);
            let found: Vec<Range<usize>> = file_hits.iter().map(|hit| hit.range.clone()).collect();
            assert_eq!(found, entry.expected_matches, "{}", entry.relative);
            assert_eq!(file_hits.len(), entry.expected_count, "{}", entry.relative);
            if !file_hits.is_empty() {
                files_with_hits += 1;
            }
            for hit in &file_hits {
                assert_eq!(
                    &content[hit.range.clone()],
                    query.text.as_str(),
                    "{}",
                    entry.relative
                );
                let (line, column) = expected_line_col(content, hit.range.start);
                assert_eq!(
                    (hit.line, hit.column),
                    (line, column),
                    "{} range {:?}",
                    entry.relative,
                    hit.range
                );
                assert_eq!(
                    hit.preview,
                    expected_line_text(content, hit.range.start),
                    "{} range {:?}",
                    entry.relative,
                    hit.range
                );
                assert_eq!(hit.target, SearchTarget::File(entry.path.clone()));
            }
        } else {
            assert!(file_hits.is_empty(), "{}", entry.relative);
            assert_eq!(entry.expected_count, 0, "{}", entry.relative);
            assert!(
                LoadedText::from_bytes(&entry.bytes).is_err(),
                "{} must not decode as text",
                entry.relative
            );
        }
    }
    assert_eq!(
        files_with_hits,
        directory.get("expected_files_with_matches").as_usize()
    );

    // Read-only folder replacement preview agrees with the same corpus,
    // including typed exclusions for the binary and invalid-encoding files.
    let candidate_paths: Vec<PathBuf> = entries.iter().map(|entry| entry.path.clone()).collect();
    let preview_request =
        PreviewRequest::new(query.clone(), "NEEDLE", candidate_paths).with_root(tree.path());
    let preview = build_preview(&preview_request, &[], &cancel).unwrap();
    let included: BTreeSet<PathBuf> = preview
        .files()
        .iter()
        .map(|file| file.path().to_path_buf())
        .collect();
    let expected_included: BTreeSet<PathBuf> = entries
        .iter()
        .filter(|entry| entry.expected_count > 0)
        .map(|entry| entry.path.clone())
        .collect();
    assert_eq!(included, expected_included);
    let expected_unchanged = vec![tree.join("empty.txt")];
    assert_eq!(
        preview.unchanged(),
        expected_unchanged.as_slice(),
        "empty file has no effective edit"
    );
    assert_eq!(preview.excluded().len(), 2);
    let excluded: BTreeMap<PathBuf, ExclusionReason> = preview
        .excluded()
        .iter()
        .map(|file| (file.path.clone(), file.reason.clone()))
        .collect();
    assert!(excluded
        .get(&tree.join("invalid_utf16.bin"))
        .is_some_and(|reason| matches!(reason, ExclusionReason::UnsupportedEncoding(_))));
    assert!(excluded
        .get(&tree.join("binary.bin"))
        .is_some_and(|reason| {
            matches!(
                reason,
                ExclusionReason::UnsupportedEncoding(_) | ExclusionReason::Binary
            )
        }));
    assert_eq!(preview.available_totals().files, 5);
    assert_eq!(preview.available_totals().replacements, 10);
    assert_eq!(
        preview.available_totals().replacements,
        directory.get("expected_total_matches").as_usize()
    );
    assert_eq!(preview.totals(), preview.available_totals());
    let total_hunks: usize = preview.files().iter().map(|file| file.hunks().len()).sum();
    assert_eq!(total_hunks, 7);
    assert_eq!(preview.available_totals().hunks, total_hunks);
    for entry in &entries {
        let Some(content) = &entry.content else {
            continue;
        };
        if entry.expected_count == 0 {
            continue;
        }
        let file = preview
            .file(&entry.path)
            .unwrap_or_else(|| panic!("{} missing from preview", entry.relative));
        assert_eq!(
            file.label(),
            Path::new(&entry.relative).display().to_string()
        );
        assert_eq!(
            file.edits().len(),
            entry.expected_count,
            "{}",
            entry.relative
        );
        for (edit, expected_range) in file.edits().iter().zip(entry.expected_matches.iter()) {
            assert_eq!(&edit.range, expected_range, "{}", entry.relative);
            assert_eq!(edit.replacement, "NEEDLE", "{}", entry.relative);
            assert_eq!(&content[edit.range.clone()], query.text.as_str());
        }
        let bytes = fs::read(&entry.path).expect("read temporary file");
        assert_eq!(bytes, entry.bytes, "{}", entry.relative);
        assert_eq!(
            file.proposed_text(&bytes),
            Some(replace_ranges(content, &entry.expected_matches, "NEEDLE")),
            "{}",
            entry.relative
        );
        assert_eq!(
            file.format().encoding,
            entry.encoding.expect("text encoding"),
            "{}",
            entry.relative
        );
        assert_eq!(
            file.fingerprint(),
            TargetFingerprint::read(&entry.path).unwrap()
        );
        assert!(file.is_current().unwrap());
    }
    preview.cancel();
    assert_eq!(
        snapshot_tree(tree.path()),
        temp_before,
        "search and preview must not alter temporary corpus files"
    );
    fixtures.assert_unchanged();
}

fn expected_total_matches(directory: &Json) -> usize {
    directory.get("expected_total_matches").as_usize()
}

#[test]
fn t050_corpus_open_tabs_identity_progress_and_preview() {
    let fixtures = FixturesSnapshot::take();
    let manifest = manifest();
    let section = manifest.get("open_tabs");
    let query = query_from_json(section.get("query"));
    let cancel = Cancellation::default();
    let mut snapshots = Vec::new();
    let mut labels = Vec::new();

    for tab in section.get("tabs").as_array() {
        let document = tab.get("document").as_usize() as u64;
        let revision = tab.get("revision").as_usize() as u64;
        let label = tab.get("label").as_str();
        labels.push(label.to_owned());
        let path = match tab.maybe("path") {
            Some(Json::Null) | None => None,
            Some(value) => Some(PathBuf::from(value.as_str())),
        };
        snapshots.push(TabSnapshot::new(
            version(document, revision),
            path,
            label,
            false,
            tab.get("text").as_str(),
        ));
    }
    let unique_labels: BTreeSet<&str> = labels.iter().map(String::as_str).collect();
    assert!(
        labels.len() > unique_labels.len(),
        "corpus labels intentionally repeat"
    );

    let mut progress_events = Vec::new();
    let results =
        open_tabs::search_open_tabs_batched(&snapshots, &query, &cancel, 2, &mut |progress| {
            progress_events.push(progress);
        })
        .unwrap();
    assert_eq!(results.query, query);
    assert_eq!(results.searched_tabs, section.get("tabs").as_array().len());
    assert!(results.duplicates_skipped.is_empty());
    assert_eq!(
        results.total_matches(),
        section.get("expected_total_matches").as_usize()
    );
    assert_eq!(
        results.tabs.len(),
        section.get("expected_documents_with_hits").as_usize()
    );

    for tab in section.get("tabs").as_array() {
        let document = DocumentId(tab.get("document").as_usize() as u64);
        let revision = Revision(tab.get("revision").as_usize() as u64);
        let expected_version = Version { document, revision };
        let text = tab.get("text").as_str();
        let expected_ranges = ranges_from_json(tab.get("expected_matches"));
        let expected_count = tab.get("expected_count").as_usize();
        assert_eq!(expected_ranges.len(), expected_count);
        if expected_count == 0 {
            assert!(
                results.tab(document).is_none(),
                "tabs without matches are omitted from results"
            );
            continue;
        }
        let found = results
            .tab(document)
            .unwrap_or_else(|| panic!("missing results for document {}", document.0));
        assert_eq!(found.version(), expected_version);
        assert_eq!(found.snapshot.label, tab.get("label").as_str());
        assert_eq!(&*found.snapshot.text, text);
        let ranges: Vec<Range<usize>> = found
            .matches
            .iter()
            .map(|matched| matched.range.clone())
            .collect();
        assert_eq!(ranges, expected_ranges, "document {}", document.0);
        assert_eq!(found.matches.len(), expected_count);
        for (matched, range) in found.matches.iter().zip(expected_ranges.iter()) {
            assert!(
                matched.captures.is_none(),
                "literal tab search has no captures"
            );
            let (line, column) = expected_line_col(text, range.start);
            assert_eq!(
                (matched.line, matched.column),
                (line, column),
                "document {} range {range:?}",
                document.0
            );
            assert_eq!(
                matched.preview,
                expected_line_text(text, range.start).trim_end(),
                "document {} range {range:?}",
                document.0
            );
            assert_make_file_hit("open_tabs", text, range);
        }
        for (hit, matched) in found.hits().iter().zip(found.matches.iter()) {
            assert_eq!(hit.target, SearchTarget::Document(expected_version));
            assert_eq!(hit.range, matched.range);
            assert_eq!((hit.line, hit.column), (matched.line, matched.column));
            assert_eq!(hit.preview, matched.preview);
        }
    }

    // Progress batches are bounded, ordered and cover every hit exactly once.
    let mut emitted_hits = Vec::new();
    let mut saw_empty_progress = false;
    for progress in &progress_events {
        assert_eq!(progress.total_tabs, 4);
        assert!((1..=4).contains(&progress.searched_tabs));
        assert!(progress.hits.len() <= 2, "batch exceeds requested size");
        if progress.hits.is_empty() {
            saw_empty_progress = true;
        }
        for hit in &progress.hits {
            assert!(matches!(hit.target, SearchTarget::Document(_)));
            emitted_hits.push(hit.clone());
        }
    }
    assert!(
        saw_empty_progress,
        "tabs without hits still report progress"
    );
    assert!(progress_events
        .windows(2)
        .all(|pair| pair[0].searched_tabs <= pair[1].searched_tabs));
    assert_eq!(progress_events.last().unwrap().searched_tabs, 4);
    assert_eq!(emitted_hits, results.hits());

    // Cancellation before and during a batched tab search.
    let pre_cancelled = Cancellation::default();
    pre_cancelled.cancel();
    let mut called = false;
    let pre_result =
        open_tabs::search_open_tabs_batched(&snapshots, &query, &pre_cancelled, 2, &mut |_| {
            called = true
        });
    assert_eq!(pre_result, Err(SearchError::Cancelled));
    assert!(!called);

    let mid_cancel = Cancellation::default();
    let cancel_from_callback = mid_cancel.clone();
    let mut progress_calls = 0usize;
    let mid_result =
        open_tabs::search_open_tabs_batched(&snapshots, &query, &mid_cancel, 2, &mut |_progress| {
            progress_calls += 1;
            cancel_from_callback.cancel();
        });
    assert_eq!(mid_result, Err(SearchError::Cancelled));
    assert_eq!(progress_calls, 1, "no progress after cancellation");

    // Replacement preview lists every planned edit against snapshot offsets.
    let preview = open_tabs::preview_replacements(&results, "X", &cancel).unwrap();
    assert_eq!(preview.tabs.len(), 3);
    assert_eq!(preview.total_edits(), 7);
    for tab in section.get("tabs").as_array() {
        let document = DocumentId(tab.get("document").as_usize() as u64);
        let expected_version = version(document.0, tab.get("revision").as_usize() as u64);
        let text = tab.get("text").as_str();
        let expected_ranges = ranges_from_json(tab.get("expected_matches"));
        if expected_ranges.is_empty() {
            assert!(preview.tab(document).is_none());
            continue;
        }
        let plan = preview
            .tab(document)
            .unwrap_or_else(|| panic!("missing preview for document {}", document.0));
        assert_eq!(plan.version(), expected_version);
        assert_eq!(plan.edits.len(), expected_ranges.len());
        for (edit, range) in plan.edits.iter().zip(expected_ranges.iter()) {
            assert_eq!(&edit.range, range);
            assert_eq!(edit.original, &text[range.clone()]);
            assert_eq!(edit.replacement, "X");
            let (line, column) = expected_line_col(text, range.start);
            assert_eq!((edit.line, edit.column), (line, column));
        }
        assert_eq!(
            plan.preview_text(),
            replace_ranges(text, &expected_ranges, "X")
        );
    }

    // Stale/closed tabs are rejected and fresh tabs apply one undo unit.
    let host = FakeTabs::default();
    let stale_text = "needle in tab one\nsecond needle\nchanged";
    host.open(version(1, 4), stale_text);
    let doc2_text = "needle in tab one\nsecond needle\n";
    host.open(version(2, 9), doc2_text);
    let tab1_hit = results.tab(DocumentId(1)).unwrap().hits()[0].clone();
    let tab2_hit = results.tab(DocumentId(2)).unwrap().hits()[0].clone();
    assert_eq!(
        open_tabs::resolve_hit(&tab1_hit, &host),
        HitResolution::Stale {
            current: version(1, 4)
        }
    );
    assert_eq!(
        open_tabs::resolve_hit(&tab2_hit, &host),
        HitResolution::Current {
            version: version(2, 9),
            range: 0..6,
        }
    );
    let closed_hit = SearchHit {
        target: SearchTarget::Document(version(3, 1)),
        range: 0..0,
        line: 1,
        column: 1,
        preview: String::new(),
    };
    assert_eq!(
        open_tabs::resolve_hit(&closed_hit, &host),
        HitResolution::Closed
    );
    let approvals = [
        TabApproval::all(version(1, 3)),
        TabApproval::all(version(2, 9)),
    ];
    let reports = open_tabs::apply_approved(&preview, &approvals, &host);
    assert_eq!(reports.len(), 2);
    assert_eq!(reports[0].document, DocumentId(1));
    assert_eq!(reports[0].label, "scratch.txt");
    assert_eq!(
        reports[0].status,
        TabApplyStatus::Stale {
            current: version(1, 4)
        }
    );
    assert_eq!(reports[1].document, DocumentId(2));
    assert_eq!(
        reports[1].status,
        TabApplyStatus::Applied {
            version: version(2, 10),
            replacements: 2,
        }
    );
    assert_eq!(host.text(DocumentId(1)).as_deref(), Some(stale_text));
    assert_eq!(
        host.text(DocumentId(2)).as_deref(),
        Some("X in tab one\nsecond X\n")
    );
    assert_eq!(host.undo_depth(DocumentId(2)), 1);
    assert_eq!(host.replace_calls.borrow().len(), 1);
    assert_eq!(host.replace_calls.borrow()[0], version(2, 9));
    assert_eq!(
        open_tabs::resolve_hit(&tab2_hit, &host),
        HitResolution::Stale {
            current: version(2, 10)
        }
    );
    host.close(DocumentId(2));
    let closed_report =
        open_tabs::apply_approved(&preview, &[TabApproval::all(version(2, 9))], &host);
    assert_eq!(closed_report[0].status, TabApplyStatus::Closed);
    assert_eq!(host.replace_calls.borrow().len(), 1);
    fixtures.assert_unchanged();
}

#[test]
fn t050_corpus_changed_targets_stale_plans_and_result_marks() {
    let fixtures = FixturesSnapshot::take();
    let manifest = manifest();
    let section = manifest.get("changed_file");
    let query = query_from_json(section.get("query"));
    let tree = TempTree::new("changed");
    let file_case = section.get("file");
    let relative = file_case.get("path").as_str();
    let before_text = file_case.get("before").get("content").as_str();
    let after_text = file_case.get("after").get("content").as_str();
    let sibling = file_case.get("unchanged_sibling");
    let sibling_path = sibling.get("path").as_str();
    let sibling_content = sibling.get("content").as_str();
    let notes_path = tree.write(relative, before_text.as_bytes());
    let sibling_abs = tree.write(sibling_path, sibling_content.as_bytes());
    let sibling_before = fs::read(&sibling_abs).expect("read sibling");
    assert_eq!(sibling_before, sibling_content.as_bytes());
    let cancel = Cancellation::default();

    let loaded_before = LocalFiles.load(&notes_path).expect("load before file");
    assert_eq!(loaded_before.text, before_text);
    let before_ranges = ranges_from_json(file_case.get("before").get("expected_matches"));
    let found_before = literal::find_all(before_text, &query, 0..before_text.len(), &cancel)
        .unwrap_or_else(|e| panic!("changed before: {e}"));
    assert_eq!(found_before, before_ranges);
    assert_eq!(
        found_before.len(),
        file_case.get("before").get("expected_count").as_usize()
    );

    let doc_id = DocumentId(99);
    let revision_before = Revision(file_case.get("before").get("revision").as_usize() as u64);
    let version_before = Version {
        document: doc_id,
        revision: revision_before,
    };
    let snapshot_before = DocumentSnapshot::new(version_before, before_text);
    let plan_before = plan_replace_all(
        snapshot_before,
        &query,
        "done",
        &ReplaceScope::Document,
        &cancel,
    )
    .unwrap_or_else(|e| panic!("changed plan: {e}"))
    .expect("before file has edits");
    assert_eq!(plan_before.match_count, 2);
    assert_eq!(plan_before.edits.len(), 2);
    assert_eq!(fs::read(&notes_path).unwrap(), before_text.as_bytes());

    // Preview built before the change does not write anything.
    let preview_request =
        PreviewRequest::new(query.clone(), "done", vec![notes_path.clone()]).with_root(tree.path());
    let preview_before = build_preview(&preview_request, &[], &cancel).unwrap();
    let preview_file = preview_before
        .file(&notes_path)
        .expect("before preview file");
    assert_eq!(preview_file.edits().len(), 2);
    assert_eq!(
        preview_file.proposed_text(&fs::read(&notes_path).unwrap()),
        Some(replace_ranges(before_text, &before_ranges, "done"))
    );
    assert_eq!(fs::read(&notes_path).unwrap(), before_text.as_bytes());
    assert_eq!(fs::read(&sibling_abs).unwrap(), sibling_before);

    // Simulate a disk edit between search/preview and replacement.
    tree.write(relative, after_text.as_bytes());
    let changed = LocalFiles.load(&notes_path).expect("load after file");
    assert_eq!(changed.text, after_text);
    let after_ranges = ranges_from_json(file_case.get("after").get("expected_matches"));
    let found_after = literal::find_all(&changed.text, &query, 0..changed.text.len(), &cancel)
        .unwrap_or_else(|e| panic!("changed after: {e}"));
    assert_eq!(found_after, after_ranges);
    assert_eq!(
        found_after.len(),
        file_case.get("after").get("expected_count").as_usize()
    );
    assert_ne!(found_before, found_after);
    assert_eq!(
        &after_text[found_before[1].clone()],
        file_case.get("old_second_range_now").as_str()
    );
    assert!(file_case.get("stale_plan_rejected").as_bool());

    let revision_after = Revision(file_case.get("after").get("revision").as_usize() as u64);
    let version_after = Version {
        document: doc_id,
        revision: revision_after,
    };
    let snapshot_after = DocumentSnapshot::new(version_after, &changed.text);
    assert_eq!(
        plan_before.validate(snapshot_after),
        Err(ReplaceError::StaleRevision)
    );
    assert_eq!(
        plan_before.clone().commit(snapshot_after),
        Err(ReplaceError::StaleRevision)
    );
    assert_eq!(
        plan_before.validate(DocumentSnapshot::new(version_before, &changed.text)),
        Err(ReplaceError::ChangedText)
    );
    assert_eq!(
        plan_before.validate(DocumentSnapshot::new(
            Version {
                document: DocumentId(100),
                revision: revision_before,
            },
            &changed.text,
        )),
        Err(ReplaceError::WrongDocument)
    );
    assert_eq!(fs::read(&notes_path).unwrap(), after_text.as_bytes());
    assert_eq!(fs::read(&sibling_abs).unwrap(), sibling_before);

    // A new plan on the changed snapshot is built before any write and undoes
    // as one transaction when applied to a local copy.
    let plan_after = plan_replace_all(
        snapshot_after,
        &query,
        "done",
        &ReplaceScope::Document,
        &cancel,
    )
    .unwrap_or_else(|e| panic!("changed after plan: {e}"))
    .expect("after file has edits");
    assert_eq!(plan_after.edits.len(), 3);
    let transaction = plan_after.commit(snapshot_after).unwrap();
    let mut local = changed.text.clone();
    let inverse = transaction.apply(&mut local).unwrap();
    assert_eq!(local, "done changed done done");
    assert_eq!(local, replace_ranges(&changed.text, &after_ranges, "done"));
    inverse.apply(&mut local).unwrap();
    assert_eq!(local, changed.text);
    assert_eq!(fs::read(&notes_path).unwrap(), after_text.as_bytes());

    // Open-tab snapshot identity and stale preview apply.
    let tab_case = section.get("open_tab");
    let tab_doc = DocumentId(tab_case.get("document").as_usize() as u64);
    let tab_before = tab_case.get("before");
    let tab_after = tab_case.get("after");
    let tab_before_text = tab_before.get("text").as_str();
    let tab_after_text = tab_after.get("text").as_str();
    let tab_version_before = Version {
        document: tab_doc,
        revision: Revision(tab_before.get("revision").as_usize() as u64),
    };
    let tab_version_after = Version {
        document: tab_doc,
        revision: Revision(tab_after.get("revision").as_usize() as u64),
    };
    let tab_path = Some(PathBuf::from(tab_case.get("path").as_str()));
    let tab_snapshot = TabSnapshot::new(
        tab_version_before,
        tab_path.clone(),
        tab_case.get("label").as_str(),
        false,
        tab_before_text,
    );
    let tab_results = open_tabs::search_open_tabs(&[tab_snapshot], &query, &cancel).unwrap();
    let tab_before_ranges = ranges_from_json(tab_before.get("expected_matches"));
    let actual_before: Vec<Range<usize>> = tab_results
        .tabs
        .iter()
        .flat_map(|tab| tab.matches.iter().map(|m| m.range.clone()))
        .collect();
    assert_eq!(actual_before, tab_before_ranges);
    assert_eq!(
        actual_before.len(),
        tab_before.get("expected_count").as_usize()
    );
    let tab_preview = open_tabs::preview_replacements(&tab_results, "done", &cancel).unwrap();
    assert_eq!(tab_preview.total_edits(), 2);
    let tab_plan = tab_preview.tab(tab_doc).expect("tab plan");
    assert_eq!(
        tab_plan.preview_text(),
        replace_ranges(tab_before_text, &tab_before_ranges, "done")
    );
    assert_eq!(&*tab_plan.snapshot.text, tab_before_text);

    let host = FakeTabs::default();
    host.open(tab_version_after, tab_after_text);
    let stale_report =
        open_tabs::apply_approved(&tab_preview, &[TabApproval::all(tab_version_before)], &host);
    assert_eq!(
        stale_report[0].status,
        TabApplyStatus::Stale {
            current: tab_version_after,
        }
    );
    assert!(host.replace_calls.borrow().is_empty());
    assert_eq!(host.undo_depth(tab_doc), 0);
    assert_eq!(host.text(tab_doc).as_deref(), Some(tab_after_text));
    let old_tab_hit = tab_results.hits()[0].clone();
    assert_eq!(
        open_tabs::resolve_hit(&old_tab_hit, &host),
        HitResolution::Stale {
            current: tab_version_after,
        }
    );
    host.close(tab_doc);
    assert_eq!(
        open_tabs::resolve_hit(&old_tab_hit, &host),
        HitResolution::Closed
    );
    let closed_report =
        open_tabs::apply_approved(&tab_preview, &[TabApproval::all(tab_version_before)], &host);
    assert_eq!(closed_report[0].status, TabApplyStatus::Closed);
    assert!(host.replace_calls.borrow().is_empty());

    let after_tab_snapshot = TabSnapshot::new(
        tab_version_after,
        tab_path,
        tab_case.get("label").as_str(),
        false,
        tab_after_text,
    );
    let after_tab_results =
        open_tabs::search_open_tabs(&[after_tab_snapshot], &query, &cancel).unwrap();
    let actual_after: Vec<Range<usize>> = after_tab_results
        .tabs
        .iter()
        .flat_map(|tab| tab.matches.iter().map(|m| m.range.clone()))
        .collect();
    assert_eq!(
        actual_after,
        ranges_from_json(tab_after.get("expected_matches"))
    );
    assert_eq!(
        actual_after.len(),
        tab_after.get("expected_count").as_usize()
    );
    assert_ne!(tab_version_before, tab_version_after);
    assert!(tab_case.get("stale_target_rejected").as_bool());

    // Results panel model: stale/missing rows are marked and never revealed.
    let activator = FakeActivator::default();
    activator.files.borrow_mut().insert(
        notes_path.clone(),
        LiveTarget {
            version: Version {
                document: DocumentId(200),
                revision: Revision(2),
            },
            text: changed.text.clone(),
        },
    );
    activator.documents.borrow_mut().insert(
        tab_doc.0,
        LiveTarget {
            version: tab_version_after,
            text: tab_after_text.to_owned(),
        },
    );
    let mut model = ResultsModel::new();
    let model_cancel = Cancellation::default();
    let run = model.begin(model_cancel);
    let file_target = SearchTarget::File(notes_path.clone());
    let doc_target = SearchTarget::Document(tab_version_before);
    let added = model
        .push_batch(
            run,
            vec![
                hit_from_range(file_target.clone(), before_text, found_before[0].clone()),
                hit_from_range(file_target.clone(), before_text, found_before[1].clone()),
                hit_from_range(doc_target, before_text, found_before[0].clone()),
            ],
        )
        .unwrap()
        .added;
    assert_eq!(added.len(), 3);
    model
        .set_progress(
            run,
            PanelProgress {
                searched: 1,
                total: Some(2),
            },
        )
        .unwrap();
    assert_eq!(model.progress().fraction(), Some(0.5));
    assert_eq!(model.rows()[1].location(), "1:12");
    assert_eq!(model.rows()[1].preview, "target one target");
    model.finish(run, Ok(())).unwrap();
    assert_eq!(model.summary(), "3 matches in 2 files");

    let file_stale = model.activate(added[0], &activator).unwrap_err();
    assert!(matches!(
        file_stale,
        ActivationError::Stale {
            row,
            reason: StaleReason::ContentChanged,
        } if row == added[0]
    ));
    assert!(matches!(
        model.row(added[0]).unwrap().state,
        RowState::Stale(StaleReason::ContentChanged)
    ));
    let doc_stale = model.activate(added[2], &activator).unwrap_err();
    assert!(matches!(
        doc_stale,
        ActivationError::Stale {
            row,
            reason: StaleReason::RevisionChanged { expected, current },
        } if row == added[2]
            && expected == tab_version_before
            && current == tab_version_after
    ));
    assert!(matches!(
        model.row(added[2]).unwrap().state,
        RowState::Stale(StaleReason::RevisionChanged { .. })
    ));
    assert!(activator.revealed.borrow().is_empty());

    // Restoring the matched snapshot makes the same row fresh again.
    activator.files.borrow_mut().insert(
        notes_path,
        LiveTarget {
            version: Version {
                document: DocumentId(200),
                revision: Revision(3),
            },
            text: before_text.to_owned(),
        },
    );
    let fresh = model.activate(added[0], &activator).unwrap();
    assert_eq!(fresh.range, found_before[0]);
    assert_eq!(model.row(added[0]).unwrap().state, RowState::Fresh);
    assert_eq!(activator.revealed.borrow().len(), 1);
    fixtures.assert_unchanged();
}

#[test]
fn t050_corpus_stress_temp_counts_and_cancellation_bound() {
    let fixtures = FixturesSnapshot::take();
    let manifest = manifest();
    let spec = stress_spec_from_json(manifest.get("stress_generator"));
    let fixtures_root = search_fixtures_root();
    let tree = TempTree::new("stress");
    assert!(!tree.path().starts_with(&fixtures_root));
    generate_stress(tree.path(), &spec).expect("generate stress tree");
    let tree_snapshot = snapshot_tree(tree.path());
    let regular_files = tree_snapshot
        .keys()
        .filter(|key| key.starts_with("file:"))
        .count();
    assert_eq!(regular_files, spec.expected_regular_files);
    assert!(!fixtures_root.join("dir_00").exists());

    let query = spec.query.clone();
    let cancel = Cancellation::default();
    let stress_root = tree.path().to_path_buf();
    let walked = walk::walk([stress_root.as_path()], &WalkOptions::default(), &cancel).unwrap();
    assert!(walked.errors.is_empty(), "{:?}", walked.errors);
    assert_eq!(
        walked.candidates.len(),
        spec.expected_text_files + spec.expected_empty_files
    );
    assert_eq!(
        walked
            .skipped
            .iter()
            .filter(|skip| skip.reason == SkipReason::Binary)
            .count(),
        spec.expected_binary_files
    );
    #[cfg(unix)]
    if spec.symlink_loop {
        assert_eq!(
            walk_skip_reason(&walked, &stress_root.join("loop")),
            Some(SkipReason::SymlinkDirectory)
        );
    }

    let request = InFilesRequest::new(stress_root.clone(), query.clone())
        .with_options(InFilesOptions::default().with_batch_size(64));
    let mut events = Vec::new();
    let summary = in_files::search_folder(&request, &cancel, |event| events.push(event)).unwrap();
    assert_eq!(
        summary.files_scanned,
        spec.expected_text_files + spec.expected_empty_files
    );
    assert_eq!(summary.files_matched, spec.expected_text_files);
    assert_eq!(summary.matches, spec.expected_matches);
    assert_eq!(summary.unsupported.len(), spec.expected_binary_files);
    assert!(summary.errors.is_empty(), "{:?}", summary.errors);
    assert!(summary
        .unsupported
        .iter()
        .all(|file| file.reason == UnsupportedReason::Binary));

    let mut hit_batches = 0usize;
    let mut all_hits = Vec::new();
    for event in &events {
        if let SearchEvent::Batch { run, hits } = event {
            assert_eq!(*run, in_files::RunId::LOCAL);
            assert!(!hits.is_empty());
            assert!(hits.len() <= 64);
            hit_batches += 1;
            all_hits.extend(hits.clone());
        }
    }
    assert_eq!(all_hits.len(), spec.expected_matches);
    assert_eq!(hit_batches, spec.expected_matches.div_ceil(64));
    let progress: Vec<SearchProgress> = events
        .iter()
        .filter_map(|event| match event {
            SearchEvent::Progress { progress, .. } => Some(*progress),
            _ => None,
        })
        .collect();
    let final_progress = progress
        .iter()
        .rev()
        .find(|progress| progress.phase == SearchPhase::Searching)
        .expect("searching progress");
    assert_eq!(final_progress.searched, summary.files_scanned);
    assert_eq!(final_progress.total, Some(summary.files_scanned));
    assert_eq!(final_progress.matches, spec.expected_matches);
    assert_eq!(final_progress.fraction(), Some(1.0));

    let mut by_file: BTreeMap<PathBuf, Vec<&SearchHit>> = BTreeMap::new();
    for hit in &all_hits {
        match &hit.target {
            SearchTarget::File(path) => by_file.entry(path.clone()).or_default().push(hit),
            other => panic!("stress hits must target files, got {other:?}"),
        }
    }
    assert_eq!(by_file.len(), spec.expected_text_files);
    for (path, hits) in &by_file {
        let bytes = fs::read(path).expect("read stress text file");
        assert_eq!(bytes.len(), spec.expected_file_length);
        let text = std::str::from_utf8(&bytes).expect("stress text is UTF-8");
        let expected: Vec<Range<usize>> = text
            .match_indices(query.text.as_str())
            .map(|(start, matched)| start..start + matched.len())
            .collect();
        assert_eq!(hits.len(), spec.lines_per_file);
        for (index, expected_range) in expected.iter().enumerate() {
            let hit = hits[index];
            assert_eq!(&hit.range, expected_range);
            assert_eq!(&text[hit.range.clone()], query.text.as_str());
            let (line, column) = expected_line_col(text, hit.range.start);
            assert_eq!((hit.line, hit.column), (line, column));
            assert_eq!(hit.preview, expected_line_text(text, hit.range.start));
        }
        if path == &stress_root.join("dir_00/file_00.txt") {
            assert_eq!(
                hits.first().map(|hit| hit.range.clone()),
                Some(spec.expected_first_match.clone())
            );
            assert_eq!(
                hits.last().map(|hit| hit.range.clone()),
                Some(spec.expected_last_match.clone())
            );
        }
    }

    // Cancellation before any work is immediate, repeatably.
    let bound = Duration::from_secs(2);
    let large_text = "needle x\n".repeat(20_000);
    for iteration in 0..3 {
        let pre = Cancellation::default();
        pre.cancel();
        let started = Instant::now();
        assert_eq!(
            literal::find_all(&large_text, &query, 0..large_text.len(), &pre),
            Err(SearchError::Cancelled)
        );
        assert_eq!(
            walk::walk([stress_root.as_path()], &WalkOptions::default(), &pre),
            Err(SearchError::Cancelled)
        );
        assert_eq!(
            in_files::search_folder(&request, &pre, |_| {}),
            Err(SearchError::Cancelled)
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed < bound,
            "pre-cancelled iteration {iteration} took {elapsed:?}"
        );
    }

    // Cancellation from the worker's first batch must stop promptly on every
    // repeat, with the same upper bound.
    let mut cancellation_durations = Vec::new();
    for iteration in 0..3 {
        let token = Cancellation::default();
        let cancel_in_callback = token.clone();
        let cancelled_at = Arc::new(Mutex::new(None::<Instant>));
        let stamp = cancelled_at.clone();
        let (sender, receiver) = mpsc::channel();
        let service = InFilesService::new();
        let iteration_request = InFilesRequest::new(stress_root.clone(), query.clone())
            .with_options(InFilesOptions::default().with_batch_size(32));
        let handle = service.start_with_cancellation(iteration_request, token, move |event| {
            if matches!(&event, SearchEvent::Batch { hits, .. } if !hits.is_empty())
                && !cancel_in_callback.is_cancelled()
            {
                cancel_in_callback.cancel();
                *stamp.lock().expect("cancel timestamp") = Some(Instant::now());
            }
            let _ = sender.send(event);
        });
        let run_id = handle.id();
        let deadline = Instant::now() + Duration::from_secs(10);
        let finished_result = loop {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .unwrap_or_default();
            let event = receiver
                .recv_timeout(remaining)
                .unwrap_or_else(|e| panic!("iteration {iteration}: {e:?}"));
            assert_eq!(event.run(), run_id);
            if let SearchEvent::Finished { run, result } = event {
                assert_eq!(run, run_id);
                break result;
            }
        };
        assert_eq!(finished_result, Err(SearchError::Cancelled));
        assert!(!service.is_running());
        let cancelled_at = cancelled_at
            .lock()
            .expect("cancel timestamp")
            .expect("first batch cancelled the run");
        let elapsed = Instant::now().saturating_duration_since(cancelled_at);
        assert!(
            elapsed < bound,
            "cancelled run iteration {iteration} took {elapsed:?} (bound {bound:?})"
        );
        cancellation_durations.push(elapsed);
    }
    assert_eq!(cancellation_durations.len(), 3);
    assert!(cancellation_durations
        .iter()
        .all(|duration| *duration < bound));
    assert_eq!(
        snapshot_tree(tree.path()),
        tree_snapshot,
        "stress tree stayed intact"
    );

    let temp_path = tree.path().to_path_buf();
    drop(tree);
    assert!(!temp_path.exists(), "temporary stress tree must be removed");
    fixtures.assert_unchanged();
}

#[test]
fn t050_cancelled_search_does_not_contaminate_next_results() {
    let fixtures = FixturesSnapshot::take();
    let tree = TempTree::new("cancel-panel");
    let old_content = "oldneedle\n".repeat(20_000);
    tree.write("old.txt", old_content.as_bytes());
    tree.write("new.txt", b"newneedle\n");

    let mut model = ResultsModel::new();
    let old_cancel = Cancellation::default();
    let old_model_run = model.begin(old_cancel.clone());
    let service = InFilesService::new();
    let old_request = InFilesRequest::new(tree.path().to_path_buf(), literal_query("oldneedle"))
        .with_options(InFilesOptions::default().with_batch_size(32));
    let (handle, receiver) =
        service.start_with_channel_and_cancellation(old_request, old_cancel.clone());
    let service_run = handle.id();
    let first_batch = wait_for_event(
        &receiver,
        |event| matches!(event, SearchEvent::Batch { run, hits } if *run == service_run && !hits.is_empty()),
    );
    let old_hits = match first_batch {
        SearchEvent::Batch { hits, .. } => hits,
        _ => unreachable!(),
    };
    model
        .set_progress(
            old_model_run,
            PanelProgress {
                searched: 0,
                total: Some(2),
            },
        )
        .unwrap();
    model.push_batch(old_model_run, old_hits.clone()).unwrap();
    assert!(model.is_running());
    assert!(model.cancel());
    assert!(old_cancel.is_cancelled());
    assert_eq!(model.state(), &RunState::Cancelled);
    assert_eq!(
        model.push_batch(old_model_run, old_hits.clone()),
        Err(BatchError::NotRunning)
    );

    // Let the old worker finish; its outcome may be Cancelled or Completed
    // depending on how much work happened before the panel cancelled it.
    let deadline = Instant::now() + Duration::from_secs(10);
    let saw_finished = loop {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .unwrap_or_default();
        match receiver.recv_timeout(remaining) {
            Ok(SearchEvent::Finished { run, .. }) if run == service_run => break true,
            Ok(_) => {}
            Err(error) => panic!("old folder search did not finish: {error:?}"),
        }
    };
    assert!(saw_finished);
    assert!(!service.is_running());

    let new_model_run = model.begin(Cancellation::default());
    assert!(model.rows().is_empty());
    assert!(model.groups().is_empty());
    assert_eq!(
        model.push_batch(old_model_run, old_hits.clone()),
        Err(BatchError::StaleRun),
        "old run rows must never enter the new panel"
    );
    let new_request = InFilesRequest::new(tree.path().to_path_buf(), literal_query("newneedle"))
        .with_options(InFilesOptions::default().with_batch_size(2));
    let summary = in_files::search_folder(&new_request, &Cancellation::default(), |event| {
        if let SearchEvent::Batch { hits, .. } = event {
            model
                .push_batch(new_model_run, hits)
                .expect("new run batches accepted");
        }
    })
    .unwrap();
    assert_eq!(summary.matches, 1);
    assert_eq!(summary.files_matched, 1);
    assert_eq!(summary.files_scanned, 2);
    model.finish(new_model_run, Ok(())).unwrap();
    assert_eq!(model.rows().len(), 1);
    assert_eq!(
        model.rows()[0].hit.target,
        SearchTarget::File(tree.join("new.txt"))
    );
    assert_eq!(
        &"newneedle\n"[model.rows()[0].hit.range.clone()],
        "newneedle"
    );
    assert_eq!(model.rows()[0].preview, "newneedle");
    assert_eq!(model.summary(), "1 match in 1 file");
    assert!(model
        .rows()
        .iter()
        .all(|row| row.hit.target != SearchTarget::File(tree.join("old.txt"))));
    assert_eq!(
        model.groups()[0].detail,
        tree.join("new.txt").display().to_string()
    );
    fixtures.assert_unchanged();
}

#[test]
fn t050_find_dialog_corpus_requests_stale_results_and_cancel() {
    let fixtures = FixturesSnapshot::take();
    let manifest = manifest();
    let literal_case = manifest
        .get("literal")
        .as_array()
        .iter()
        .find(|case| case.get("id").as_str() == "literal_ascii_case_sensitive")
        .expect("literal_ascii_case_sensitive");
    let expected_query = query_from_json(literal_case.get("query"));

    let requests = Rc::new(RefCell::new(Vec::<FindRequest>::new()));
    let mode = Rc::new(Cell::new(0u8));
    let service: SearchService = {
        let requests = requests.clone();
        let mode = mode.clone();
        Rc::new(
            move |request: &FindRequest| -> Result<FindOutcome, SearchError> {
                requests.borrow_mut().push(request.clone());
                match mode.get() {
                    0 => Ok(FindOutcome::Started),
                    1 => Ok(FindOutcome::Listed { matches: 2 }),
                    2 => Ok(FindOutcome::Replaced { count: 2 }),
                    3 => Err(SearchError::Cancelled),
                    other => panic!("unexpected mock mode {other}"),
                }
            },
        )
    };

    let mut model = FindDialogModel::new(service);
    model.open(&FindContext::default());
    model.set_query_text(&expected_query.text);
    model.set_case_sensitive(expected_query.case_sensitive);
    model.set_whole_word(expected_query.whole_word);
    model.set_regex(expected_query.regex);
    model.set_multiline(expected_query.multiline);
    model.set_scope_kind(ScopeKind::OpenTabs);

    assert_eq!(
        model.submit(FindAction::FindAll),
        Some(FindOutcome::Started)
    );
    let first_id = requests.borrow().last().unwrap().id;
    {
        let request = requests.borrow().last().unwrap().clone();
        assert_eq!(request.action, FindAction::FindAll);
        assert_eq!(request.query, expected_query);
        assert_eq!(request.scope, SearchScope::OpenTabs);
        assert_eq!(request.replacement, None);
    }
    assert_eq!(model.status().unwrap().text, "Searching…");

    assert_eq!(
        model.submit(FindAction::FindAll),
        Some(FindOutcome::Started)
    );
    let second_id = requests.borrow().last().unwrap().id;
    assert!(second_id > first_id);
    assert!(!model.complete(first_id, Ok(FindOutcome::Listed { matches: 99 })));
    assert_eq!(model.status().unwrap().text, "Searching…");
    assert!(model.complete(second_id, Err(SearchError::Cancelled)));
    assert_eq!(model.status().unwrap().text, "Search cancelled");
    assert_eq!(model.status().unwrap().kind, StatusKind::Info);
    assert!(model.pending().is_none());

    model.set_scope_kind(ScopeKind::Document);
    model.set_replacement("cat");
    mode.set(2);
    assert_eq!(
        model.submit(FindAction::ReplaceAll),
        Some(FindOutcome::Replaced { count: 2 })
    );
    {
        let request = requests.borrow().last().unwrap().clone();
        assert_eq!(request.action, FindAction::ReplaceAll);
        assert_eq!(request.query.text, "fox");
        assert!(request.query.case_sensitive);
        assert_eq!(request.scope, SearchScope::Document);
        assert_eq!(request.replacement.as_deref(), Some("cat"));
    }
    assert_eq!(model.status().unwrap().text, "Replaced 2 occurrences");
    assert_eq!(model.status().unwrap().kind, StatusKind::Info);
    assert_eq!(model.replacement_history(), vec!["cat"]);

    mode.set(0);
    assert_eq!(
        model.submit(FindAction::FindAll),
        Some(FindOutcome::Started)
    );
    let third_id = requests.borrow().last().unwrap().id;
    model.close();
    assert!(!model.complete(third_id, Ok(FindOutcome::Listed { matches: 4 })));
    assert!(model.pending().is_none());
    assert_eq!(
        model.status().unwrap().text,
        "Replaced 2 occurrences",
        "a closed dialog ignores its stale background answer"
    );
    fixtures.assert_unchanged();
}
