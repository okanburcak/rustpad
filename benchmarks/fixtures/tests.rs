//! T084 reproducible performance fixture generator tests.
//!
//! The real command is `benchmarks/fixtures/generate.py`. These tests run it
//! against small exact-size fixtures in private temporary directories, including
//! failure paths for low space, existing-file collisions, stale live events and
//! cleanup of generator-owned output only.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Debug, PartialEq)]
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
            other => panic!("expected JSON object for key {key}, got {other:?}"),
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

    fn as_i64(&self) -> i64 {
        match self {
            Json::Number(value) => *value,
            other => panic!("expected JSON number, got {other:?}"),
        }
    }

    fn as_bool(&self) -> bool {
        match self {
            Json::Bool(value) => *value,
            other => panic!("expected JSON bool, got {other:?}"),
        }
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
        while matches!(self.peek(), Some(ch) if ch.is_ascii_digit()) {
            self.pos += 1;
        }
        let text: String = self.chars[start..self.pos].iter().collect();
        match text.parse::<i64>() {
            Ok(value) => value,
            Err(_) => panic!("bad JSON number {text}"),
        }
    }

    fn hex4(&mut self) -> u32 {
        let mut value = 0u32;
        for _ in 0..4 {
            let ch = self.bump().expect("short hex escape");
            let digit = ch.to_digit(16).expect("invalid hex escape");
            value = value * 16 + digit;
        }
        value
    }

    fn string(&mut self) -> String {
        assert_eq!(self.bump(), Some('"'), "expected JSON string");
        let mut out = String::new();
        loop {
            match self.bump().expect("unterminated JSON string") {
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
                ch => out.push(ch),
            }
        }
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
            match self.bump().expect("unterminated JSON array") {
                ',' => self.skip_ws(),
                ']' => return Json::Array(items),
                other => panic!("unexpected JSON array separator {other:?}"),
            }
        }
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
            assert_eq!(self.peek(), Some('"'), "expected JSON object key");
            let key = self.string();
            self.skip_ws();
            assert_eq!(self.bump(), Some(':'), "expected JSON colon");
            let value = self.value();
            map.insert(key, value);
            self.skip_ws();
            match self.bump().expect("unterminated JSON object") {
                ',' => {}
                '}' => return Json::Object(map),
                other => panic!("unexpected JSON object separator {other:?}"),
            }
        }
    }
}

fn parse_json(text: &str) -> Json {
    JsonParser::new(text).parse()
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "rustpad-t084-{}-{}-{}",
            std::process::id(),
            label,
            id
        ));
        if path.exists() {
            fs::remove_dir_all(&path).expect("remove stale test directory");
        }
        fs::create_dir_all(&path).expect("create test directory");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("canonical repository root")
}

fn generator_path() -> PathBuf {
    repo_root().join("benchmarks/fixtures/generate.py")
}

fn run_generator(args: &[&str]) -> Output {
    Command::new("python3")
        .arg(generator_path())
        .args(args)
        .current_dir(repo_root())
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("python3 must be available to run the fixture generator")
}

fn run_ok(args: &[&str]) -> Json {
    let output = run_generator(args);
    assert!(
        output.status.success(),
        "generator failed with {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    parse_json(&String::from_utf8_lossy(&output.stdout))
}

fn count_bytes(haystack: &[u8], needle: &[u8]) -> usize {
    if needle.is_empty() {
        return 0;
    }
    haystack
        .windows(needle.len())
        .filter(|window| *window == needle)
        .count()
}

fn json_i64(value: &Json, keys: &[&str]) -> i64 {
    let mut current = value;
    for key in keys {
        current = current.get(key);
    }
    current.as_i64()
}

fn root_file_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .expect("read directory")
        .map(|entry| {
            let entry = entry.expect("directory entry");
            assert!(entry.file_type().expect("file type").is_file());
            entry.file_name().to_string_lossy().into_owned()
        })
        .collect();
    names.sort();
    names
}

fn assert_no_work_dirs(parent: &Path) {
    if !parent.exists() {
        return;
    }
    for entry in fs::read_dir(parent).expect("read parent directory") {
        let name = entry
            .expect("directory entry")
            .file_name()
            .to_string_lossy()
            .into_owned();
        assert!(
            !name.starts_with(".rustpad-fixtures-work-"),
            "staging directory was not cleaned up: {name}"
        );
    }
}

#[test]
fn t084_recipes_report_sizes_and_categories() {
    let listed = run_ok(&["--list"]);
    assert_eq!(listed.get("generator").as_str(), "rustpad-fixtures");
    assert_eq!(listed.get("schema").as_i64(), 1);
    assert_eq!(
        listed.get("sizes").get("10MB").get("bytes").as_i64(),
        10_000_000
    );
    assert_eq!(
        listed.get("sizes").get("100MB").get("bytes").as_i64(),
        100_000_000
    );
    assert_eq!(
        listed.get("sizes").get("1GB").get("bytes").as_i64(),
        1_000_000_000
    );
    let fixtures = listed.get("fixtures");
    for name in [
        "short_lines",
        "giant_json",
        "mixed_utf8",
        "live_grow_rotate",
    ] {
        assert!(fixtures.maybe(name).is_some(), "missing recipe {name}");
    }

    for (size_name, expected_bytes) in [
        ("10MB", 10_000_000i64),
        ("100MB", 100_000_000i64),
        ("1GB", 1_000_000_000i64),
    ] {
        let free = (expected_bytes * 4 + 100_000_000).to_string();
        let plan = run_ok(&[
            "--plan",
            "--recipe",
            "all",
            "--size",
            size_name,
            "--free-bytes",
            &free,
        ]);
        assert!(plan.get("dry_run").as_bool());
        assert!(plan.get("space_sufficient").as_bool());
        assert_eq!(plan.get("payload_bytes").as_i64(), expected_bytes * 4);
        assert_eq!(plan.get("target_bytes").as_i64(), expected_bytes);
        let planned_fixtures = plan.get("fixtures").as_array();
        assert_eq!(planned_fixtures.len(), 4);
        for fixture in planned_fixtures {
            assert_eq!(fixture.get("bytes").as_i64(), expected_bytes);
            assert!(
                fixture.get("expected_hits").as_i64() > 0,
                "expected hits must be reported for every fixture"
            );
            assert!(!fixture.get("queries").as_array().is_empty());
        }
        assert!(
            plan.get("required_free_bytes").as_i64() > plan.get("required_bytes").as_i64(),
            "space check must include headroom"
        );
    }

    let scratch = TempDir::new("plan");
    let untouched = scratch.path().join("planned-out");
    let plan = run_ok(&[
        "--plan",
        "--recipe",
        "short_lines",
        "--size",
        "4096",
        "--out",
        untouched.to_str().expect("UTF-8 path"),
        "--free-bytes",
        "999999999",
    ]);
    assert_eq!(plan.get("expected_hits").as_i64(), 8);
    assert_eq!(plan.get("bytes").as_i64(), 4096);
    assert!(!untouched.exists(), "--plan must not create output files");
}

#[test]
fn t084_generate_small_fixtures_exact_reproducible_and_hits() {
    let scratch = TempDir::new("repro");
    let first = scratch.path().join("first");
    let second = scratch.path().join("second");
    let free = "999999999";

    let first_result = run_ok(&[
        "--recipe",
        "all",
        "--size",
        "4096",
        "--out",
        first.to_str().expect("UTF-8 path"),
        "--free-bytes",
        free,
    ]);
    let second_result = run_ok(&[
        "--recipe",
        "all",
        "--size",
        "4096",
        "--out",
        second.to_str().expect("UTF-8 path"),
        "--free-bytes",
        free,
    ]);
    assert_eq!(
        first_result.get("total_bytes"),
        second_result.get("total_bytes")
    );
    assert_eq!(first_result.get("payload_bytes").as_i64(), 4096 * 4);
    assert_no_work_dirs(scratch.path());

    let first_names = root_file_names(&first);
    let second_names = root_file_names(&second);
    assert_eq!(first_names, second_names);
    for name in &first_names {
        assert_eq!(
            fs::read(first.join(name)).expect("read first output"),
            fs::read(second.join(name)).expect("read second output"),
            "file {name} must reproduce byte for byte"
        );
    }
    for expected in [
        "short_lines.txt",
        "giant_json.json",
        "mixed_utf8.txt",
        "live.log",
        "live.plan.json",
        ".rustpad-fixtures.json",
    ] {
        assert!(first.join(expected).is_file(), "missing {expected}");
    }
    for expected in [
        "benchmarks/fixtures/short_lines.txt",
        "benchmarks/fixtures/giant_json.json",
        "benchmarks/fixtures/mixed_utf8.txt",
        "benchmarks/fixtures/live.log",
    ] {
        assert!(
            !repo_root().join(expected).exists(),
            "generated fixture was checked into {expected}"
        );
    }

    let manifest = parse_json(
        &fs::read_to_string(first.join(".rustpad-fixtures.json")).expect("read manifest"),
    );
    assert_eq!(manifest.get("generator").as_str(), "rustpad-fixtures");
    assert_eq!(manifest.get("schema").as_i64(), 1);
    assert_eq!(manifest.get("size").as_str(), "4096B");
    assert_eq!(manifest.get("target_bytes").as_i64(), 4096);
    let fixtures = manifest.get("fixtures").as_array();
    assert_eq!(fixtures.len(), 4);
    for fixture in fixtures {
        let recipe = fixture.get("recipe").as_str();
        let filename = fixture.get("filename").as_str();
        let data = fs::read(first.join(filename)).expect("read fixture");
        assert_eq!(data.len() as i64, 4096, "recipe {recipe} size");
        assert_eq!(fixture.get("bytes").as_i64(), 4096);
        let queries = fixture.get("queries").as_array();
        assert!(!queries.is_empty());
        let fixture_hits = fixture.get("expected_hits").as_i64();
        let first_query_hits = queries[0].get("expected_hits").as_i64();
        assert_eq!(fixture_hits, first_query_hits);
        for query in queries {
            let text = query.get("text").as_str();
            let expected = query.get("expected_hits").as_i64();
            assert!(expected > 0, "recipe {recipe} query {text} should match");
            let actual = count_bytes(&data, text.as_bytes()) as i64;
            assert_eq!(
                actual, expected,
                "recipe {recipe} query {text} expected hits"
            );
        }
        for file_entry in fixture.get("files").as_array() {
            let path = first.join(file_entry.get("path").as_str());
            assert_eq!(
                fs::metadata(&path).expect("fixture metadata").len(),
                file_entry.get("bytes").as_i64() as u64
            );
            let digest = file_entry.get("sha256").as_str();
            assert_eq!(digest.len(), 64);
            assert!(digest.chars().all(|ch| ch.is_ascii_hexdigit()));
        }
    }

    let giant = fs::read(first.join("giant_json.json")).expect("read giant json");
    assert!(!giant.contains(&b'\n'), "giant JSON must be one line");
    assert!(giant.starts_with(b"{"));
    assert!(giant.ends_with(b"}"));
    assert!(count_bytes(&giant, b"T084_NEEDLE") > 0);
    let giant_text = std::str::from_utf8(&giant).expect("giant JSON must be UTF-8");
    let giant_value = parse_json(giant_text);
    assert!(giant_value.get("payload").as_str().contains("T084_NEEDLE"));

    let mixed = fs::read(first.join("mixed_utf8.txt")).expect("read mixed utf8");
    let mixed_text = std::str::from_utf8(&mixed).expect("mixed_utf8 must be valid UTF-8");
    assert!(mixed_text.contains("İstanbul"));
    assert!(mixed_text.contains("日本語"));
    assert!(mixed_text.contains("🙂"));

    let short_lines = fs::read(first.join("short_lines.txt")).expect("read short lines");
    assert!(count_bytes(&short_lines, b"\n") >= 60);
    assert_eq!(count_bytes(&short_lines, b"T084_NEEDLE"), 8);
}

#[test]
fn t084_space_check_failure_paths_and_owned_cleanup() {
    let scratch = TempDir::new("failures");
    let out = scratch.path().join("out");

    let plan = run_ok(&[
        "--plan",
        "--recipe",
        "all",
        "--size",
        "4096",
        "--out",
        out.to_str().expect("UTF-8 path"),
        "--free-bytes",
        "1",
    ]);
    assert!(!plan.get("space_sufficient").as_bool());
    assert_eq!(plan.get("free_bytes").as_i64(), 1);
    assert!(plan.get("required_free_bytes").as_i64() > plan.get("required_bytes").as_i64());
    assert!(!out.exists());

    let failed = run_generator(&[
        "--recipe",
        "all",
        "--size",
        "4096",
        "--out",
        out.to_str().expect("UTF-8 path"),
        "--free-bytes",
        "1",
    ]);
    assert!(!failed.status.success());
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(
        stderr.contains("insufficient free space"),
        "unexpected stderr: {stderr}"
    );
    assert!(!out.exists(), "failed space check must create nothing");
    assert_no_work_dirs(scratch.path());

    fs::create_dir_all(&out).expect("create collision directory");
    let sentinel = out.join("short_lines.txt");
    fs::write(&sentinel, b"user contents").expect("write sentinel");
    let collision = run_generator(&[
        "--recipe",
        "short_lines",
        "--size",
        "4096",
        "--out",
        out.to_str().expect("UTF-8 path"),
        "--free-bytes",
        "999999999",
    ]);
    assert!(!collision.status.success());
    assert_eq!(
        fs::read(&sentinel).expect("read sentinel"),
        b"user contents"
    );
    assert_no_work_dirs(scratch.path());
    fs::remove_file(&sentinel).expect("remove collision sentinel");

    let unrelated = out.join("keep-me.txt");
    fs::write(&unrelated, b"keep me").expect("write unrelated file");
    run_ok(&[
        "--recipe",
        "all",
        "--size",
        "4096",
        "--out",
        out.to_str().expect("UTF-8 path"),
        "--free-bytes",
        "999999999",
    ]);
    assert!(out.join("short_lines.txt").is_file());
    assert!(out.join("giant_json.json").is_file());
    assert!(out.join("mixed_utf8.txt").is_file());
    assert!(out.join("live.log").is_file());
    assert!(out.join("live.plan.json").is_file());
    assert!(out.join(".rustpad-fixtures.json").is_file());

    let cleanup = run_ok(&["--cleanup", "--out", out.to_str().expect("UTF-8 path")]);
    let removed: Vec<&str> = cleanup
        .get("removed")
        .as_array()
        .iter()
        .map(Json::as_str)
        .collect();
    for name in [
        "short_lines.txt",
        "giant_json.json",
        "mixed_utf8.txt",
        "live.log",
        "live.plan.json",
        ".rustpad-fixtures.json",
    ] {
        assert!(removed.contains(&name), "cleanup should remove {name}");
        assert!(
            !out.join(name).exists(),
            "{name} still exists after cleanup"
        );
    }
    assert_eq!(
        fs::read(&unrelated).expect("read unrelated file"),
        b"keep me"
    );
    assert!(!cleanup.get("removed_directory").as_bool());
    assert!(out.is_dir());

    let again = run_generator(&["--cleanup", "--out", out.to_str().expect("UTF-8 path")]);
    assert!(
        !again.status.success(),
        "cleanup without a manifest must refuse"
    );
    assert_eq!(
        fs::read(&unrelated).expect("read unrelated file"),
        b"keep me"
    );

    let temp_result = run_ok(&[
        "--recipe",
        "short_lines",
        "--size",
        "4096",
        "--free-bytes",
        "999999999",
    ]);
    let temp_out = PathBuf::from(temp_result.get("out_dir").as_str());
    assert!(temp_out.join("short_lines.txt").is_file());
    assert!(temp_out.join(".rustpad-fixtures.json").is_file());
    let temp_cleanup = run_ok(&["--cleanup", "--out", temp_out.to_str().expect("UTF-8 path")]);
    assert!(temp_cleanup.get("removed_directory").as_bool());
    assert!(!temp_out.exists());
}

#[test]
fn t084_live_growth_and_rotation_plan() {
    let scratch = TempDir::new("live");
    let out = scratch.path().join("live-out");
    let out_text = out.to_str().expect("UTF-8 path");

    let initial = run_ok(&[
        "--recipe",
        "live_grow_rotate",
        "--size",
        "4096",
        "--out",
        out_text,
        "--free-bytes",
        "999999999",
    ]);
    let plan_path = out.join("live.plan.json");
    let plan = parse_json(&fs::read_to_string(&plan_path).expect("read live plan"));
    let grow_bytes = plan.get("grow_bytes").as_i64();
    assert_eq!(grow_bytes, 4096);
    assert_eq!(plan.get("event_index").as_i64(), 0);
    assert_eq!(plan.get("events").as_array().len(), 4);
    let initial_hits = initial.get("expected_hits").as_i64();
    let initial_bytes = fs::read(out.join("live.log")).expect("read live log");
    assert_eq!(
        initial_hits,
        count_bytes(&initial_bytes, b"T084_NEEDLE") as i64
    );
    let initial_len = fs::metadata(out.join("live.log"))
        .expect("live metadata")
        .len();
    assert_eq!(initial_len, 4096);

    let grown_once = run_ok(&["--live-step", "--out", out_text, "--event", "grow"]);
    assert_eq!(grown_once.get("event_index").as_i64(), 1);
    let grown_len = fs::metadata(out.join("live.log"))
        .expect("live metadata")
        .len() as i64;
    assert_eq!(grown_len, 4096 + grow_bytes);
    let grown_bytes = fs::read(out.join("live.log")).expect("read live log");
    let hits_once = count_bytes(&grown_bytes, b"T084_NEEDLE") as i64;
    assert!(hits_once > initial_hits);
    assert_eq!(grown_once.get("expected_hits").as_i64(), hits_once);

    run_ok(&["--live-step", "--out", out_text, "--event", "grow"]);
    let two_grows_size = 4096 + 2 * grow_bytes;
    let active_len = fs::metadata(out.join("live.log"))
        .expect("live metadata")
        .len() as i64;
    assert_eq!(active_len, two_grows_size);

    let wrong_event = run_generator(&["--live-step", "--out", out_text, "--event", "grow"]);
    assert!(!wrong_event.status.success());
    let unchanged_len = fs::metadata(out.join("live.log"))
        .expect("live metadata")
        .len() as i64;
    assert_eq!(
        unchanged_len, two_grows_size,
        "rejected event must not modify the active file"
    );

    let rotated = run_ok(&["--live-step", "--out", out_text, "--event", "rotate"]);
    assert_eq!(rotated.get("event_index").as_i64(), 3);
    let rotated_len = fs::metadata(out.join("live.log.1"))
        .expect("rotated metadata")
        .len() as i64;
    assert_eq!(rotated_len, two_grows_size);
    let header = fs::read_to_string(out.join("live.log")).expect("read rotated active header");
    assert_eq!(header, "# rustpad-t084 live log generation=1\n");
    let header_len = fs::metadata(out.join("live.log"))
        .expect("active metadata")
        .len() as i64;
    assert_eq!(header_len, header.len() as i64);
    assert_eq!(rotated.get("bytes").as_i64(), header.len() as i64);
    assert_eq!(rotated.get("expected_hits").as_i64(), 0);

    let final_step = run_ok(&["--live-step", "--out", out_text]);
    assert_eq!(final_step.get("event_index").as_i64(), 4);
    let final_plan = parse_json(&fs::read_to_string(&plan_path).expect("read final plan"));
    assert_eq!(final_plan.get("event_index").as_i64(), 4);
    let active_expected = json_i64(&final_plan, &["state", "active", "hits", "token"]);
    let active_bytes = fs::read(out.join("live.log")).expect("read active live log");
    let active_actual = count_bytes(&active_bytes, b"T084_NEEDLE") as i64;
    assert_eq!(active_expected, active_actual);
    let rotated_expected = json_i64(&final_plan, &["state", "rotated", "hits", "token"]);
    let rotated_bytes = fs::read(out.join("live.log.1")).expect("read rotated live log");
    let rotated_actual = count_bytes(&rotated_bytes, b"T084_NEEDLE") as i64;
    assert_eq!(rotated_expected, rotated_actual);

    let exhausted = run_generator(&["--live-step", "--out", out_text]);
    assert!(!exhausted.status.success());
    let exhausted_stderr = String::from_utf8_lossy(&exhausted.stderr);
    assert!(
        exhausted_stderr.contains("already been applied"),
        "unexpected stderr: {exhausted_stderr}"
    );

    let cleanup = run_ok(&["--cleanup", "--out", out_text]);
    assert!(!out.join("live.log.1").exists());
    assert!(!out.join("live.log").exists());
    assert!(!out.join("live.plan.json").exists());
    assert!(!out.join(".rustpad-fixtures.json").exists());
    let removed = cleanup.get("removed").as_array();
    assert!(removed.iter().any(|item| item.as_str() == "live.log.1"));
    assert!(!cleanup.get("removed_directory").as_bool());
    assert!(out.is_dir());
}

/// Regression (T091 fix-19): generated fixtures used to be closed without an
/// fsync, leaving freshly written pages dirty so an immediate cold probe's
/// POSIX_FADV_DONTNEED could not evict them. Every generated data file and
/// metadata file must be fsynced before publication.
#[test]
fn t091_generated_fixtures_are_fsynced_before_cold_eviction() {
    let scratch = TempDir::new("fsync");
    let out = scratch.path().join("synced-out");
    let script = r#"
import contextlib
import importlib.util
import io
import os
import sys
from pathlib import Path

generator_path, out_dir = Path(sys.argv[1]), Path(sys.argv[2])
spec = importlib.util.spec_from_file_location("rustpad_fixture_generate", generator_path)
module = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = module
spec.loader.exec_module(module)
synced = []
real_fsync = os.fsync

def recording_fsync(fd):
    try:
        target = os.path.realpath(os.readlink(f"/proc/self/fd/{fd}"))
    except OSError:
        target = ""
    synced.append(Path(target).name)
    return real_fsync(fd)

module.os.fsync = recording_fsync
with contextlib.redirect_stdout(io.StringIO()):
    rc = module.main([
        "--recipe", "all", "--size", "4096", "--out", str(out_dir),
        "--free-bytes", "999999999",
    ])
assert rc == 0, rc
expected = [
    "short_lines.txt", "giant_json.json", "mixed_utf8.txt",
    "live.log", "live.plan.json", ".rustpad-fixtures.json",
]
missing = [name for name in expected if name not in synced]
assert not missing, f"generated files were not fsynced: {missing}; synced={synced}"
for name in expected:
    assert (out_dir / name).is_file(), out_dir / name
print("ok")
"#;
    let output = Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(generator_path())
        .arg(&out)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("failed to invoke python3");
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == "ok",
        "fixture fsync check failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
