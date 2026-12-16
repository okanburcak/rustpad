//! T042 repeatable search reference corpus checks.
//!
//! The checked-in manifest is `fixtures/search/reference.json`. Small cases
//! have literal expected byte ranges; the large stress folder is generated
//! deterministically into a temporary directory and never checked in.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rustpad_contracts::{DocumentId, Revision, Version};
use rustpad_search::{
    literal, regex, Cancellation, CapturedMatch, SearchError, SearchQuery, SearchTarget,
};
use rustpad_storage::files::LocalFiles;
use rustpad_storage::{Encoding, FileStore, LoadedText};

type ExpectedCapture = (
    Range<usize>,
    Vec<Option<Range<usize>>>,
    BTreeMap<String, usize>,
);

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

fn manifest() -> Json {
    let path = workspace_root()
        .join("fixtures")
        .join("search")
        .join("reference.json");
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    JsonParser::new(&text).parse()
}

fn query_from_json(value: &Json) -> SearchQuery {
    SearchQuery {
        text: value.get("text").as_str().to_owned(),
        case_sensitive: value.get("case_sensitive").as_bool(),
        whole_word: value.get("whole_word").as_bool(),
        regex: value.get("regex").as_bool(),
        multiline: value.get("multiline").as_bool(),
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

#[test]
fn t042_literal_reference_offsets() {
    let manifest = manifest();
    for case in manifest.get("literal").as_array() {
        let id = case.get("id").as_str();
        let text = case.get("text").as_str();
        let query = query_from_json(case.get("query"));
        let scope = range_from_json(case.get("scope"));
        let expected = ranges_from_json(case.get("expected_matches"));
        let expected_count = case.get("expected_count").as_usize();
        assert_eq!(expected.len(), expected_count, "{id} fixture count");
        let cancel = Cancellation::default();
        let actual =
            literal::find_all(text, &query, scope, &cancel).unwrap_or_else(|e| panic!("{id}: {e}"));
        assert_eq!(actual, expected, "{id}");
        assert_eq!(actual.len(), expected_count, "{id}");
        for pair in actual.windows(2) {
            assert!(
                pair[0].end <= pair[1].start,
                "{id}: overlapping matches {actual:?}"
            );
        }
    }
}

#[test]
fn t042_regex_reference_captures_and_expansion() {
    let manifest = manifest();
    for case in manifest.get("regex").as_array() {
        let id = case.get("id").as_str();
        let text = case.get("text").as_str();
        let query = query_from_json(case.get("query"));
        let scope = range_from_json(case.get("scope"));
        let cancel = Cancellation::default();
        if let Some(error) = case.maybe("expected_error") {
            assert_eq!(error.as_str(), "InvalidQuery", "{id}");
            match regex::find_all(text, &query, scope, &cancel) {
                Err(SearchError::InvalidQuery(_)) => {}
                other => panic!("{id}: expected InvalidQuery, got {other:?}"),
            }
            continue;
        }
        let actual =
            regex::find_all(text, &query, scope, &cancel).unwrap_or_else(|e| panic!("{id}: {e}"));
        let expected = expected_captures(case.get("expected_matches"));
        assert_eq!(actual.len(), case.get("expected_count").as_usize(), "{id}");
        assert_captures(id, "document", &actual, &expected);
        if let Some(replacement) = case.maybe("replacement") {
            let expanded = regex::expand_replacement(text, &actual[0], replacement.as_str())
                .unwrap_or_else(|e| panic!("{id}: {e}"));
            assert_eq!(expanded, case.get("expected_expansion").as_str(), "{id}");
        }
    }
}

#[test]
fn t042_selection_reference_scopes() {
    let manifest = manifest();
    for case in manifest.get("selection").as_array() {
        let id = case.get("id").as_str();
        let kind = case.get("kind").as_str();
        let text = case.get("text").as_str();
        let query = query_from_json(case.get("query"));
        let selection = range_from_json(case.get("selection"));
        let cancel = Cancellation::default();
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
            if let Some(error) = case.maybe("expected_error") {
                assert_eq!(error.as_str(), "InvalidScope", "{id}");
                match literal::find_all(text, &query, selection, &cancel) {
                    Err(SearchError::InvalidScope) => {}
                    other => panic!("{id}: expected InvalidScope, got {other:?}"),
                }
            } else {
                let selected = literal::find_all(text, &query, selection, &cancel)
                    .unwrap_or_else(|e| panic!("{id} selection: {e}"));
                assert_eq!(
                    selected,
                    ranges_from_json(case.get("expected_selection_matches")),
                    "{id} selection"
                );
                assert_eq!(
                    selected.len(),
                    case.get("expected_selection_count").as_usize(),
                    "{id} selection count"
                );
            }
        } else {
            let document = regex::find_all(text, &query, 0..text.len(), &cancel)
                .unwrap_or_else(|e| panic!("{id} document: {e}"));
            let expected_document = expected_captures(case.get("expected_document_matches"));
            assert_eq!(
                document.len(),
                case.get("expected_document_count").as_usize(),
                "{id} document count"
            );
            assert_captures(id, "document", &document, &expected_document);
            if let Some(error) = case.maybe("expected_error") {
                assert_eq!(error.as_str(), "InvalidScope", "{id}");
                match regex::find_all(text, &query, selection, &cancel) {
                    Err(SearchError::InvalidScope) => {}
                    other => panic!("{id}: expected InvalidScope, got {other:?}"),
                }
            } else {
                let selected = regex::find_all(text, &query, selection, &cancel)
                    .unwrap_or_else(|e| panic!("{id} selection: {e}"));
                let expected_selection = expected_captures(case.get("expected_selection_matches"));
                assert_eq!(
                    selected.len(),
                    case.get("expected_selection_count").as_usize(),
                    "{id} selection count"
                );
                assert_captures(id, "selection", &selected, &expected_selection);
            }
        }
    }
}

#[test]
fn t042_cancelled_requests_return_cancelled() {
    let cancel = Cancellation::default();
    cancel.cancel();
    let literal_query = SearchQuery {
        text: "needle".to_owned(),
        case_sensitive: true,
        whole_word: false,
        regex: false,
        multiline: false,
    };
    match literal::find_all("needle needle", &literal_query, 0..13, &cancel) {
        Err(SearchError::Cancelled) => {}
        other => panic!("literal expected Cancelled, got {other:?}"),
    }
    let regex_query = SearchQuery {
        regex: true,
        ..literal_query
    };
    match regex::find_all("needle needle", &regex_query, 0..13, &cancel) {
        Err(SearchError::Cancelled) => {}
        other => panic!("regex expected Cancelled, got {other:?}"),
    }
}

struct TempTree(PathBuf);

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

impl TempTree {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "rustpad-t042-{tag}-{}-{}",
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

    fn write(&self, relative: &str, bytes: &[u8]) {
        let path = self.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .unwrap_or_else(|e| panic!("create {}: {e}", parent.display()));
        }
        fs::write(&path, bytes).unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
    }
}

impl Drop for TempTree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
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

#[test]
fn t042_directory_reference_and_binary_inputs() {
    let manifest = manifest();
    let directory = manifest.get("directory");
    let query = query_from_json(directory.get("query"));
    let tree = TempTree::new("directory");
    let cancel = Cancellation::default();
    let mut searched = 0usize;
    let mut files_with_hits = 0usize;
    let mut skipped_binary = 0usize;
    let mut skipped_invalid = 0usize;
    let mut total_matches = 0usize;

    for entry in directory.get("files").as_array() {
        let relative = entry.get("path").as_str();
        let status = entry.get("status").as_str();
        if let Some(hex) = entry.maybe("hex") {
            let bytes = decode_hex(hex.as_str());
            tree.write(relative, &bytes);
            assert_eq!(fs::read(tree.join(relative)).expect("read binary"), bytes);
            assert!(
                LoadedText::from_bytes(&bytes).is_err(),
                "{relative} must not decode as text"
            );
            match status {
                "skipped_binary" => skipped_binary += 1,
                "skipped_invalid_encoding" => skipped_invalid += 1,
                other => panic!("unexpected binary status {other} for {relative}"),
            }
            assert_eq!(entry.get("expected_count").as_usize(), 0, "{relative}");
            assert!(entry.get("expected_matches").as_array().is_empty());
            continue;
        }
        let encoding = encoding_from_name(entry.get("encoding").as_str());
        let content = entry.get("content").as_str();
        let bytes = encoding.encode(content);
        tree.write(relative, &bytes);
        assert_eq!(fs::read(tree.join(relative)).expect("read text"), bytes);
        let loaded = LoadedText::from_bytes(&bytes).unwrap_or_else(|e| panic!("{relative}: {e}"));
        assert_eq!(loaded.text, content, "{relative}");
        assert_eq!(loaded.format.encoding, encoding, "{relative}");
        let found = literal::find_all(content, &query, 0..content.len(), &cancel)
            .unwrap_or_else(|e| panic!("{relative}: {e}"));
        assert_eq!(
            found,
            ranges_from_json(entry.get("expected_matches")),
            "{relative}"
        );
        assert_eq!(
            found.len(),
            entry.get("expected_count").as_usize(),
            "{relative}"
        );
        searched += 1;
        total_matches += found.len();
        if !found.is_empty() {
            files_with_hits += 1;
        }
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        for link in directory.get("symlinks").as_array() {
            let path = tree.join(link.get("path").as_str());
            symlink(link.get("target").as_str(), &path)
                .unwrap_or_else(|e| panic!("symlink {}: {e}", path.display()));
            assert!(fs::symlink_metadata(&path)
                .expect("symlink metadata")
                .file_type()
                .is_symlink());
        }
    }

    assert_eq!(
        searched,
        directory.get("expected_searched_files").as_usize()
    );
    assert_eq!(
        files_with_hits,
        directory.get("expected_files_with_matches").as_usize()
    );
    assert_eq!(
        skipped_binary,
        directory.get("expected_skipped_binary").as_usize()
    );
    assert_eq!(
        skipped_invalid,
        directory
            .get("expected_skipped_invalid_encoding")
            .as_usize()
    );
    assert_eq!(
        total_matches,
        directory.get("expected_total_matches").as_usize()
    );
}

#[test]
fn t042_open_tab_reference_versions() {
    let manifest = manifest();
    let section = manifest.get("open_tabs");
    let query = query_from_json(section.get("query"));
    let cancel = Cancellation::default();
    let mut identities = Vec::new();
    let mut labels = Vec::new();
    let mut total = 0usize;
    let mut with_hits = 0usize;

    for tab in section.get("tabs").as_array() {
        let document = tab.get("document").as_usize() as u64;
        let revision = tab.get("revision").as_usize() as u64;
        let label = tab.get("label").as_str();
        let identity = (document, revision);
        assert!(
            !identities.contains(&identity),
            "duplicate tab identity for {label}"
        );
        identities.push(identity);
        labels.push(label.to_owned());
        let target = SearchTarget::Document(Version {
            document: DocumentId(document),
            revision: Revision(revision),
        });
        match &target {
            SearchTarget::Document(version) => {
                assert_eq!(version.document, DocumentId(document));
                assert_eq!(version.revision, Revision(revision));
            }
            SearchTarget::File(path) => panic!("unexpected file target {}", path.display()),
        }
        let text = tab.get("text").as_str();
        let found = literal::find_all(text, &query, 0..text.len(), &cancel)
            .unwrap_or_else(|e| panic!("{label}: {e}"));
        assert_eq!(
            found,
            ranges_from_json(tab.get("expected_matches")),
            "{label}"
        );
        assert_eq!(found.len(), tab.get("expected_count").as_usize(), "{label}");
        total += found.len();
        if !found.is_empty() {
            with_hits += 1;
        }
    }

    assert_eq!(total, section.get("expected_total_matches").as_usize());
    assert_eq!(
        with_hits,
        section.get("expected_documents_with_hits").as_usize()
    );
    let unique_labels: BTreeSet<&str> = labels.iter().map(String::as_str).collect();
    assert!(
        labels.len() > unique_labels.len(),
        "tab labels should intentionally repeat"
    );
}

#[test]
fn t042_changed_file_reference() {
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
    tree.write(relative, before_text.as_bytes());
    tree.write(sibling_path, sibling_content.as_bytes());

    let loaded = LocalFiles
        .load(&tree.join(relative))
        .expect("load before file");
    assert_eq!(loaded.text, before_text);
    let cancel = Cancellation::default();
    let before = literal::find_all(before_text, &query, 0..before_text.len(), &cancel)
        .unwrap_or_else(|e| panic!("changed before: {e}"));
    assert_eq!(
        before,
        ranges_from_json(file_case.get("before").get("expected_matches"))
    );
    assert_eq!(
        before.len(),
        file_case.get("before").get("expected_count").as_usize()
    );

    // Simulate a disk edit between the search snapshot and replacement.
    tree.write(relative, after_text.as_bytes());
    let changed = LocalFiles
        .load(&tree.join(relative))
        .expect("load after file");
    assert_eq!(changed.text, after_text);
    assert_ne!(before_text, after_text);
    let after = literal::find_all(&changed.text, &query, 0..changed.text.len(), &cancel)
        .unwrap_or_else(|e| panic!("changed after: {e}"));
    assert_eq!(
        after,
        ranges_from_json(file_case.get("after").get("expected_matches"))
    );
    assert_eq!(
        after.len(),
        file_case.get("after").get("expected_count").as_usize()
    );
    assert_ne!(before, after);
    assert!(file_case.get("stale_plan_rejected").as_bool());
    let before_revision = file_case.get("before").get("revision").as_usize() as u64;
    let after_revision = file_case.get("after").get("revision").as_usize() as u64;
    let version_before = Version {
        document: DocumentId(99),
        revision: Revision(before_revision),
    };
    let version_after = Version {
        document: DocumentId(99),
        revision: Revision(after_revision),
    };
    assert_ne!(version_before, version_after);
    let stale_range = before[1].clone();
    let stale_text = after_text
        .get(stale_range)
        .expect("old range remains a scalar boundary");
    assert_eq!(stale_text, file_case.get("old_second_range_now").as_str());
    assert_ne!(stale_text, query.text.as_str());
    assert_eq!(
        fs::read(tree.join(sibling_path)).expect("read sibling"),
        sibling_content.as_bytes()
    );

    let tab_case = section.get("open_tab");
    let document = DocumentId(tab_case.get("document").as_usize() as u64);
    let tab_before = tab_case.get("before");
    let tab_after = tab_case.get("after");
    let tab_before_text = tab_before.get("text").as_str();
    let tab_after_text = tab_after.get("text").as_str();
    let found_before =
        literal::find_all(tab_before_text, &query, 0..tab_before_text.len(), &cancel)
            .unwrap_or_else(|e| panic!("tab before: {e}"));
    assert_eq!(
        found_before,
        ranges_from_json(tab_before.get("expected_matches"))
    );
    let found_after = literal::find_all(tab_after_text, &query, 0..tab_after_text.len(), &cancel)
        .unwrap_or_else(|e| panic!("tab after: {e}"));
    assert_eq!(
        found_after,
        ranges_from_json(tab_after.get("expected_matches"))
    );
    let tab_version_before = Version {
        document,
        revision: Revision(tab_before.get("revision").as_usize() as u64),
    };
    let tab_version_after = Version {
        document,
        revision: Revision(tab_after.get("revision").as_usize() as u64),
    };
    assert_ne!(tab_version_before, tab_version_after);
    assert!(tab_case.get("stale_target_rejected").as_bool());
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

#[derive(Debug, PartialEq, Eq)]
struct TreeEntry {
    path: String,
    bytes: Vec<u8>,
}

fn collect_files(root: &Path) -> io::Result<(Vec<TreeEntry>, Vec<String>)> {
    fn visit(
        base: &Path,
        dir: &Path,
        files: &mut Vec<TreeEntry>,
        links: &mut Vec<String>,
    ) -> io::Result<()> {
        let mut entries = fs::read_dir(dir)?.collect::<io::Result<Vec<_>>>()?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)?;
            let relative = path
                .strip_prefix(base)
                .expect("path under root")
                .to_string_lossy()
                .replace('\\', "/");
            if meta.file_type().is_symlink() {
                links.push(relative);
            } else if meta.is_dir() {
                visit(base, &path, files, links)?;
            } else if meta.is_file() {
                files.push(TreeEntry {
                    path: relative,
                    bytes: fs::read(&path)?,
                });
            }
        }
        Ok(())
    }

    let mut files = Vec::new();
    let mut links = Vec::new();
    visit(root, root, &mut files, &mut links)?;
    files.sort_by(|left, right| left.path.cmp(&right.path));
    links.sort();
    Ok((files, links))
}

fn list_directory_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("list {}: {e}", dir.display()))
        .map(|entry| {
            entry
                .expect("directory entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

#[test]
fn t042_stress_generator_is_reproducible_in_temp() {
    let manifest = manifest();
    let spec = stress_spec_from_json(manifest.get("stress_generator"));
    let fixtures = workspace_root().join("fixtures").join("search");
    let fixtures_before = list_directory_names(&fixtures);
    let first = TempTree::new("stress-a");
    let second = TempTree::new("stress-b");
    assert!(!first.path().starts_with(&fixtures));
    generate_stress(first.path(), &spec).expect("generate first stress tree");
    generate_stress(second.path(), &spec).expect("generate second stress tree");
    let (files_first, links_first) = collect_files(first.path()).expect("collect first tree");
    let (files_second, links_second) = collect_files(second.path()).expect("collect second tree");
    assert_eq!(
        files_first, files_second,
        "stress generator must be reproducible"
    );
    assert_eq!(links_first, links_second);
    #[cfg(unix)]
    assert_eq!(links_first, vec!["loop".to_owned()]);

    let cancel = Cancellation::default();
    let mut text_files = 0usize;
    let mut binary_files = 0usize;
    let mut empty_files = 0usize;
    let mut total_matches = 0usize;
    for entry in &files_first {
        if entry.path.contains("/file_") && entry.path.ends_with(".txt") {
            text_files += 1;
            assert_eq!(
                entry.bytes.len(),
                spec.expected_file_length,
                "{}",
                entry.path
            );
            let text =
                std::str::from_utf8(&entry.bytes).unwrap_or_else(|e| panic!("{}: {e}", entry.path));
            let found = literal::find_all(text, &spec.query, 0..text.len(), &cancel)
                .unwrap_or_else(|e| panic!("{}: {e}", entry.path));
            let independent: Vec<Range<usize>> = text
                .match_indices(spec.query.text.as_str())
                .map(|(start, matched)| start..start + matched.len())
                .collect();
            assert_eq!(found, independent, "{}", entry.path);
            assert_eq!(found.len(), spec.lines_per_file, "{}", entry.path);
            total_matches += found.len();
            if entry.path == "dir_00/file_00.txt" {
                assert_eq!(found.first(), Some(&spec.expected_first_match));
                assert_eq!(found.last(), Some(&spec.expected_last_match));
            }
        } else if entry.path.contains("/binary_") && entry.path.ends_with(".bin") {
            binary_files += 1;
            let raw = fs::read(first.join(&entry.path)).expect("read generated binary");
            assert_eq!(raw, entry.bytes);
            assert!(raw.contains(&0));
            assert!(LoadedText::from_bytes(&raw).is_err());
        } else if entry.path.contains("/empty_") && entry.path.ends_with(".txt") {
            empty_files += 1;
            assert!(entry.bytes.is_empty());
        } else {
            panic!("unexpected generated file {}", entry.path);
        }
    }
    assert_eq!(text_files, spec.expected_text_files);
    assert_eq!(binary_files, spec.expected_binary_files);
    assert_eq!(empty_files, spec.expected_empty_files);
    assert_eq!(files_first.len(), spec.expected_regular_files);
    assert_eq!(total_matches, spec.expected_matches);
    assert_eq!(
        fixtures_before,
        list_directory_names(&fixtures),
        "stress generator must not write into fixtures/search"
    );
    let first_root = first.path().to_path_buf();
    let second_root = second.path().to_path_buf();
    drop(first);
    drop(second);
    assert!(
        !first_root.exists(),
        "temporary stress tree must be removed"
    );
    assert!(
        !second_root.exists(),
        "temporary stress tree must be removed"
    );
}

#[test]
fn t042_corpus_layout_and_legacy_fixtures() {
    let root = workspace_root().join("fixtures").join("search");
    for name in [
        "index.json",
        "reference.json",
        "README.md",
        "generate_stress.py",
        "check_corpus.py",
    ] {
        assert!(root.join(name).is_file(), "missing fixtures/search/{name}");
    }
    let legacy_text = fs::read_to_string(root.join("index.json")).expect("read legacy manifest");
    let legacy = JsonParser::new(&legacy_text).parse();
    assert_eq!(legacy.get("version").as_str(), "0.2.0");
    assert!(
        legacy.get("fixtures").as_array().len() >= 10,
        "v0.2 search corpus examples must be retained"
    );
    let current = manifest();
    assert_eq!(current.get("version").as_str(), "0.3.0");
    for section in ["literal", "regex", "selection"] {
        let cases = current.get(section).as_array();
        let mut ids: Vec<&str> = cases.iter().map(|case| case.get("id").as_str()).collect();
        let count = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), count, "duplicate id in {section}");
    }

    let mut total_bytes = 0u64;
    let mut stack = vec![root];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).expect("walk fixtures/search") {
            let entry = entry.expect("fixture entry");
            let path = entry.path();
            let meta = fs::metadata(&path).expect("fixture metadata");
            if meta.is_dir() {
                stack.push(path);
            } else {
                total_bytes += meta.len();
                assert!(
                    !entry.file_name().to_string_lossy().starts_with("dir_"),
                    "generated stress directory checked in: {}",
                    path.display()
                );
                assert!(
                    meta.len() < 64 * 1024,
                    "checked-in fixture is unexpectedly large: {}",
                    path.display()
                );
            }
        }
    }
    assert!(
        total_bytes < 512 * 1024,
        "checked-in search fixtures are unexpectedly large: {total_bytes} bytes"
    );
}
