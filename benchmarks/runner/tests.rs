//! T079 registered tests for the repeatable Ubuntu benchmark runner.
//!
//! Included by `crates/app/tests/t079_benchmark.rs` as `mod suite`; Cargo
//! automatically builds the real `rustpad` binary for this integration test
//! and exposes its path as `CARGO_BIN_EXE_rustpad`.  The success test launches
//! that real binary under the display provided by Xvfb, drives the real find
//! dialog and checks that the runner writes cold and warm median/p95 reports
//! with sample counts.  Failure tests exercise the CLI's validation paths.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "rustpad-t079-{tag}-{}-{}-{}",
            std::process::id(),
            stamp,
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = fs::DirBuilder::new();
            builder.mode(0o700);
            builder.create(&path).unwrap();
        }
        #[cfg(not(unix))]
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn workspace_root() -> PathBuf {
    let mut dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    loop {
        let manifest = dir.join("Cargo.toml");
        if fs::read_to_string(&manifest).is_ok_and(|text| text.contains("[workspace]")) {
            return dir;
        }
        assert!(
            dir.pop(),
            "workspace root not found from CARGO_MANIFEST_DIR"
        );
    }
}

fn runner_script(root: &Path) -> PathBuf {
    root.join("benchmarks").join("runner").join("run.py")
}

fn open_window_script(root: &Path) -> PathBuf {
    root.join("benchmarks")
        .join("runner")
        .join("open_window.py")
}

fn recipe_path(root: &Path) -> PathBuf {
    root.join("benchmarks").join("runner").join("recipe.json")
}

fn run_runner(root: &Path, args: &[&str]) -> Output {
    Command::new("python3")
        .arg(runner_script(root))
        .args(args)
        .current_dir(root)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("failed to invoke python3 benchmark runner")
}

fn run_open_window(root: &Path, args: &[&str]) -> Output {
    Command::new("python3")
        .arg(open_window_script(root))
        .args(args)
        .current_dir(root)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("failed to invoke python3 open-window probe")
}

fn write_small_fixture(path: &Path) {
    let mut text = String::new();
    for line in 0..120 {
        if line >= 40 && line % 15 == 10 {
            text.push_str(&format!(
                "row {line:03} needle alpha beta gamma delta epsilon\n"
            ));
        } else {
            text.push_str(&format!(
                "row {line:03} alpha beta gamma delta epsilon zeta eta theta\n"
            ));
        }
    }
    fs::write(path, text).unwrap();
}

fn stderr_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn stdout_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn metric_value(json: &str, mode: &str, metric: &str, key: &str) -> f64 {
    let mode_marker = format!("\"mode\": \"{mode}\"");
    let mode_pos = json
        .find(&mode_marker)
        .unwrap_or_else(|| panic!("report is missing mode {mode}"));
    let after_mode = &json[mode_pos..];
    let metric_marker = format!("\"{metric}\": {{");
    let metric_rel = after_mode
        .find(&metric_marker)
        .unwrap_or_else(|| panic!("report is missing metric {metric} in mode {mode}"));
    let metric_pos = mode_pos + metric_rel;
    let after_metric = &json[metric_pos..];
    let key_marker = format!("\"{key}\": ");
    let key_rel = after_metric
        .find(&key_marker)
        .unwrap_or_else(|| panic!("report metric {metric} in {mode} is missing key {key}"));
    let value_start = metric_pos + key_rel + key_marker.len();
    let value_rest = &json[value_start..];
    let end = value_rest
        .find(|character: char| {
            character == ',' || character == '\n' || character == ' ' || character == '}'
        })
        .expect("unterminated JSON value");
    let raw = &value_rest[..end];
    raw.parse::<f64>()
        .unwrap_or_else(|_| panic!("value for {mode}.{metric}.{key} is not numeric: {raw:?}"))
}

fn assert_mode_metric(json: &str, mode: &str, metric: &str, expected_count: f64) {
    let count = metric_value(json, mode, metric, "count");
    assert!(
        (count - expected_count).abs() < f64::EPSILON,
        "{mode}.{metric} sample count should be {expected_count}, got {count}"
    );
    let median = metric_value(json, mode, metric, "median");
    let p95 = metric_value(json, mode, metric, "p95");
    assert!(
        median.is_finite() && median > 0.0,
        "{mode}.{metric} median={median}"
    );
    assert!(p95.is_finite() && p95 > 0.0, "{mode}.{metric} p95={p95}");
    assert!(p95 >= median, "{mode}.{metric} p95 {p95} < median {median}");
}

#[test]
fn t079_runner_reports_cold_and_warm_statistics_on_small_fixture() {
    let root = workspace_root();
    let scratch = Scratch::new("success");
    let fixture = scratch.path("small.txt");
    write_small_fixture(&fixture);
    let report_dir = scratch.path("report");
    let binary = env!("CARGO_BIN_EXE_rustpad");
    let recipe = recipe_path(&root);
    let output = run_runner(
        &root,
        &[
            "--binary",
            binary,
            "--recipe",
            recipe.to_str().unwrap(),
            "--fixture",
            fixture.to_str().unwrap(),
            "--mode",
            "both",
            "--samples",
            "2",
            "--warmup",
            "1",
            "--ui-iterations",
            "1",
            "--search-iterations",
            "1",
            "--idle-ms",
            "20",
            "--settle-ms",
            "20",
            "--poll-ms",
            "2",
            "--timeout-ms",
            "15000",
            "--format",
            "json",
            "--output-dir",
            report_dir.to_str().unwrap(),
        ],
    );
    let stdout = stdout_text(&output);
    let stderr = stderr_text(&output);
    assert!(
        output.status.success(),
        "benchmark runner failed with {:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status.code()
    );
    let json = fs::read_to_string(report_dir.join("report.json")).expect("report.json written");
    assert_eq!(json, stdout, "json stdout must match report.json");
    let markdown = fs::read_to_string(report_dir.join("baseline.md")).expect("baseline.md written");
    assert!(markdown.contains("# RustPad v0.6 Ubuntu performance baseline report"));
    assert!(markdown.contains("### Cold"));
    assert!(markdown.contains("### Warm"));
    assert!(markdown.contains("Median"));
    assert!(markdown.contains("p95"));

    for key in [
        "\"hardware\"",
        "\"build\"",
        "\"build_mode\"",
        "\"display\"",
        "\"cache\"",
        "\"measurement_method\"",
        "\"fixture\"",
        "\"cold\"",
        "\"warm\"",
        "\"targets\"",
    ] {
        assert!(json.contains(key), "report JSON missing {key}");
    }
    assert!(json.contains("\"input_backend\""));
    assert!(json.contains("\"eviction\""));
    assert!(json.contains("\"sha256\""));
    let expected_size = fs::metadata(&fixture).unwrap().len();
    assert!(
        json.contains(&format!("\"size_bytes\": {expected_size}")),
        "report should record exact fixture size {expected_size}"
    );
    let expected_matches = fs::read_to_string(&fixture)
        .unwrap()
        .matches("needle")
        .count();
    assert!(
        json.contains(&format!("\"query_matches\": {expected_matches}")),
        "report should record exact query match count {expected_matches}"
    );

    for mode in ["cold", "warm"] {
        assert_mode_metric(&json, mode, "launch_to_first_input_ms", 2.0);
        assert_mode_metric(&json, mode, "time_to_first_editable_frame_ms", 2.0);
        assert_mode_metric(&json, mode, "idle_rss_kib", 2.0);
        assert_mode_metric(&json, mode, "peak_rss_kib", 2.0);
        assert_mode_metric(&json, mode, "ui_latency_ms", 2.0);
        assert_mode_metric(&json, mode, "search_speed_ms", 2.0);
    }
    let cold_peak = metric_value(&json, "cold", "peak_rss_kib", "median");
    let cold_idle = metric_value(&json, "cold", "idle_rss_kib", "median");
    assert!(
        cold_peak >= cold_idle,
        "peak RSS {cold_peak} should be at least idle RSS {cold_idle}"
    );
}

/// Regression (T091 fix-02, fix-31): the recipe's 10 MiB `large` fixture
/// exceeds the default 8 MiB viewer threshold, so the release binary opens it
/// read-only in the virtualized viewer. The runner must still complete a
/// measurement using the viewer's scroll and search workflows instead of
/// timing out on the editor-only input. Verify the end-to-end search samples
/// use the viewer result notification rather than an arbitrary repaint.
#[test]
fn t091_runner_large_fixture_completes_in_large_file_viewer() {
    let root = workspace_root();
    let scratch = Scratch::new("large-viewer");
    let report_dir = scratch.path("report");
    let binary = env!("CARGO_BIN_EXE_rustpad");
    let recipe = recipe_path(&root);
    let output = run_runner(
        &root,
        &[
            "--binary",
            binary,
            "--recipe",
            recipe.to_str().unwrap(),
            "--fixture-name",
            "large",
            "--mode",
            "cold",
            "--samples",
            "1",
            "--ui-iterations",
            "1",
            "--search-iterations",
            "2",
            "--idle-ms",
            "20",
            "--settle-ms",
            "20",
            "--poll-ms",
            "2",
            "--timeout-ms",
            "15000",
            "--format",
            "json",
            "--output-dir",
            report_dir.to_str().unwrap(),
        ],
    );
    let stdout = stdout_text(&output);
    let stderr = stderr_text(&output);
    assert!(
        output.status.success(),
        "large-fixture benchmark failed with {:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status.code()
    );
    let json = fs::read_to_string(report_dir.join("report.json")).expect("report.json written");
    assert!(json.contains("\"size_bytes\": 10485760"));
    assert!(json.contains("\"ui_interaction\": \"page_scroll\""));
    assert_mode_metric(&json, "cold", "ui_latency_ms", 1.0);
    assert_mode_metric(&json, "cold", "search_speed_ms", 2.0);
    assert!(json.contains("\"search_completion\": \"viewer_after_paint\""));
}

/// The viewer may repaint before the scan completes. That frame and a failed
/// search cannot satisfy the timing gate even when the pixels changed.
#[test]
fn t091_large_benchmark_waits_for_completed_paint() {
    let root = workspace_root();
    let runner = root.join("benchmarks/runner");
    let script = r#"
from pathlib import Path
import sys
import tempfile

sys.path.insert(0, sys.argv[1])
import run

class Process:
    def poll(self):
        return None

class Client:
    def __init__(self, status):
        self.status = status
        self.captures = 0

    def capture_grid(self, window):
        self.captures += 1
        if self.captures == 1:
            self.status.write_text("complete")
        return b"\x10\x20", 1

settings = {"timeout_ms": 3000, "poll_ms": 1}
before = b"\x00\x00", 1
with tempfile.TemporaryDirectory() as name:
    status = Path(name) / "search-status"
    status.write_text("running")
    client = Client(status)
    result = run.wait_large_search_result(client, 1, before, Process(), settings, status, "result")
    assert result == (b"\x10\x20", 1)
    assert client.captures == 2, "scanning repaint ended a measured search"
    for state in ("cancelled", "failed", "unsupported"):
        status.write_text(state)
        try:
            run.wait_large_search_result(client, 1, before, Process(), settings, status, "result")
        except run.BenchError as error:
            assert state in str(error)
        else:
            raise AssertionError(f"{state} counted as a completed search")
    assert client.captures == 2, "failed searches reached the result frame check"
"#;
    let output = Command::new("python3")
        .args(["-B", "-c", script])
        .arg(&runner)
        .output()
        .expect("failed to invoke python3");
    assert!(
        output.status.success(),
        "viewer search timing gate failed:\n{}",
        stderr_text(&output)
    );
}

/// Regression (T091 fix-03): the documented T084 open-time workflow uses the
/// scripted startup probe with cold and warm modes and preserves its original
/// result fields. Exercise both modes against the real binary and check the
/// verification document publishes the exact baseline/candidate commands.
#[test]
fn t091_open_window_probe_reports_cold_and_warm_measurements() {
    let root = workspace_root();
    let scratch = Scratch::new("open-window");
    let fixture = scratch.path("short_open.txt");
    write_small_fixture(&fixture);
    let binary = env!("CARGO_BIN_EXE_rustpad");
    let runner = root.join("benchmarks").join("runner");
    let fixture_size = fs::metadata(&fixture).unwrap().len();

    for (mode, warmup) in [("cold", "0"), ("warm", "1")] {
        let report_path = scratch.path(&format!("{mode}-open.json"));
        let output = run_open_window(
            &root,
            &[
                "--runner",
                runner.to_str().unwrap(),
                "--binary",
                binary,
                "--mode",
                mode,
                "--samples",
                "1",
                "--timeout",
                "15",
                "--warmup",
                warmup,
                "--recipe-fixture",
                "small",
                "--output",
                report_path.to_str().unwrap(),
                fixture.to_str().unwrap(),
            ],
        );
        let stdout = stdout_text(&output);
        let stderr = stderr_text(&output);
        assert!(
            output.status.success(),
            "open_window.py {mode} failed with {:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
            output.status.code()
        );
        let json = fs::read_to_string(&report_path).expect("open-window JSON written");
        for key in [
            "\"binary_sha256\"",
            "\"results\"",
            "\"bytes\"",
            "\"fixture_sha256\"",
            "\"samples_ms\"",
            "\"median_ms\"",
            "\"p95_ms\"",
            "\"target_ms\"",
            "\"meets_target\"",
            "\"failed_samples\"",
        ] {
            assert!(json.contains(key), "{mode} report missing {key}: {json}");
        }
        assert!(
            json.contains("\"bytes\": 0"),
            "{mode} startup entry missing"
        );
        assert!(
            json.contains(&format!("\"bytes\": {fixture_size}")),
            "{mode} fixture entry missing size {fixture_size}: {json}"
        );
        assert!(json.contains("\"failed_samples\": []"), "{mode}: {json}");
        assert!(json.contains("\"target_ms\": 500"), "{mode}: {json}");
        // Regression (T091 fix-05): the report records how it was measured so
        // cold and warm reports are distinguishable and traceable.
        for required in [
            format!("\"mode\": \"{mode}\""),
            format!("\"warmup\": {warmup}"),
            "\"samples\": 1".to_owned(),
            "\"timeout_s\": 15".to_owned(),
            "\"tool\": \"benchmarks/runner/open_window.py\"".to_owned(),
            "\"hardware\"".to_owned(),
            "\"cpu_model\"".to_owned(),
            "\"display\"".to_owned(),
            "\"input_backend\"".to_owned(),
            "\"environment\"".to_owned(),
            "\"cache_state\"".to_owned(),
            "\"recipe_fixture\"".to_owned(),
            "\"name\": \"small\"".to_owned(),
            "\"bytes\": 65536".to_owned(),
            "\"name\": \"small.txt\"".to_owned(),
        ] {
            assert!(
                json.contains(&required),
                "{mode} report missing {required}: {json}"
            );
        }
    }

    // Invalid options fail before any launch.
    let output = run_open_window(
        &root,
        &[
            "--runner",
            runner.to_str().unwrap(),
            "--binary",
            binary,
            "--recipe-fixture",
            "no-such-fixture",
        ],
    );
    assert_eq!(output.status.code(), Some(2), "{}", stderr_text(&output));
    assert!(stderr_text(&output).contains("unknown recipe fixture"));
    let missing = scratch.path("missing.txt");
    let output = run_open_window(
        &root,
        &[
            "--runner",
            runner.to_str().unwrap(),
            "--binary",
            binary,
            missing.to_str().unwrap(),
        ],
    );
    assert_eq!(output.status.code(), Some(2), "{}", stderr_text(&output));
    assert!(stderr_text(&output).contains("not a regular file"));

    let docs = fs::read_to_string(
        root.join("docs")
            .join("performance")
            .join("v0.6-verification.md"),
    )
    .expect("v0.6 verification document exists");
    for required in [
        "benchmarks/runner/open_window.py",
        "--mode cold",
        "--mode warm --warmup 1",
        "target/release/rustpad-baseline",
        "target/release/rustpad",
        "T084_NEEDLE",
        "1 GB fixture",
        "target_ms: null",
    ] {
        assert!(
            docs.contains(required),
            "verification document is missing {required:?}"
        );
    }
}

fn run_compare(root: &Path, capture: &Path, output_dir: &Path) -> Output {
    Command::new("python3")
        .arg(root.join("benchmarks").join("runner").join("compare.py"))
        .arg("--capture")
        .arg(capture)
        .arg("--output-dir")
        .arg(output_dir)
        .current_dir(root)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("failed to invoke python3 comparison formatter")
}

const PRIVATE_HOST: &str = "private-bench-host";
const PRIVATE_HOME: &str = "/home/private-bench-user";

fn synthetic_metric(unit: &str, p95: f64) -> String {
    let low = p95 / 2.0;
    format!(
        "{{\"unit\": \"{unit}\", \"count\": 2, \"median\": {low}, \"p95\": {p95}, \
         \"min\": {low}, \"max\": {p95}, \"samples\": [{low}, {p95}]}}"
    )
}

fn synthetic_section(mode: &str, frame_p95: f64, idle_p95: f64) -> String {
    format!(
        "{{\"mode\": \"{mode}\", \"cache_state\": {{\"eviction\": \"synthetic\"}}, \
         \"metrics\": {{\
           \"launch_to_first_input_ms\": {},\
           \"time_to_first_editable_frame_ms\": {},\
           \"idle_rss_kib\": {},\
           \"ui_latency_ms\": {},\
           \"search_speed_ms\": {},\
           \"peak_rss_kib\": {}\
         }}, \"runs\": []}}",
        synthetic_metric("ms", frame_p95 + 100.0),
        synthetic_metric("ms", frame_p95),
        synthetic_metric("KiB", idle_p95),
        synthetic_metric("ms", 40.0),
        synthetic_metric("ms", 90.0),
        synthetic_metric("KiB", idle_p95 + 1000.0),
    )
}

/// Host identity shared by every report of one synthetic capture (the
/// same-host rule compares these privately; the host name is never published).
fn synthetic_hardware() -> String {
    format!(
        "{{\"os\": \"Ubuntu 24.04.5 LTS\", \"os_version\": \"24.04\", \
           \"kernel\": \"6.8.0\", \"architecture\": \"x86_64\", \"cpu_model\": \"Synthetic CPU\", \
           \"cpu_count\": 6, \"memory_total_kib\": 1024, \"hostname\": \"{PRIVATE_HOST}\"}}"
    )
}

fn synthetic_display() -> &'static str {
    "{\"backend\": \"x11\", \"display\": \":99\", \"server_vendor\": \"X\", \
       \"screen_width\": 1280, \"screen_height\": 800, \"input_backend\": \"XTest\", \
       \"session_type\": \"\", \"environment\": {\"GDK_BACKEND\": \"x11\"}}"
}

/// Digest of each synthetic measured file: the standard 1 MiB runner fixture
/// and the 10 MB / 100 MB T084 manifest files.
fn synthetic_fixture_sha(bytes: u64) -> String {
    match bytes {
        1_048_576 => "d".repeat(64),
        10_000_000 => "1".repeat(64),
        100_000_000 => "2".repeat(64),
        1_000_000_000 => "c".repeat(64),
        other => panic!("no synthetic fixture of {other} bytes"),
    }
}

fn synthetic_runner_report(sha: &str, label: &str, frame_p95: f64, idle_p95: f64) -> String {
    format!(
        "{{\"schema_version\": 1, \"tool\": \"benchmarks/runner/run.py\", \
         \"output_dir\": \"{PRIVATE_HOME}/{label}-out\", \
         \"recipe\": {{\"path\": \"{PRIVATE_HOME}/recipe.json\", \"settings\": {{\"samples\": 2}}, \
           \"fixtures\": {{\"standard\": {{\"size_bytes\": 1048576, \"lines\": 16384}}}}}}, \
         \"hardware\": {}, \
         \"build\": {{\"binary\": \"{PRIVATE_HOME}/{label}/rustpad\", \"sha256\": \"{sha}\", \
           \"size_bytes\": 4096, \"build_mode\": \"{label}\"}}, \
         \"display\": {}, \
         \"measurement_method\": {{\"metrics\": {{}}, \
           \"document_check\": {{\"document_rule\": \"synthetic\"}}}}, \
         \"fixture\": {{\"source\": \"recipe:standard\", \"path\": null, \"fixture_name\": \"standard\", \
           \"sha256\": \"{}\", \"size_bytes\": 1048576, \"lines\": 16384, \"query\": \"needle\"}}, \
         \"cold\": {}, \"warm\": {}, \"target_misses\": []}}",
        synthetic_hardware(),
        synthetic_display(),
        synthetic_fixture_sha(1_048_576),
        synthetic_section("cold", frame_p95, idle_p95),
        synthetic_section("warm", frame_p95 / 2.0, idle_p95),
    )
}

fn synthetic_probe_result(bytes: u64, p95: Option<f64>, target: Option<u64>) -> String {
    let p95_json = p95.map_or("null".to_owned(), |value| value.to_string());
    let samples = p95.map_or(String::new(), |value| value.to_string());
    let failed = if p95.is_none() {
        "\"timed out after 12 seconds\""
    } else {
        ""
    };
    let name = if bytes == 0 {
        "null".to_owned()
    } else {
        format!("\"{PRIVATE_HOME}/fixtures/f{bytes}.txt\"")
    };
    let target = target.map_or("null".to_owned(), |value| value.to_string());
    let fixture_sha = if bytes == 0 {
        "null".to_owned()
    } else {
        format!("\"{}\"", synthetic_fixture_sha(bytes))
    };
    format!(
        "{{\"bytes\": {bytes}, \"name\": {name}, \"fixture_sha256\": {fixture_sha}, \
         \"samples_ms\": [{samples}], \"median_ms\": {p95_json}, \"p95_ms\": {p95_json}, \
         \"target_ms\": {target}, \"meets_target\": false, \"failed_samples\": [{failed}]}}"
    )
}

fn synthetic_probe(sha: &str, mode: &str, empty_p95: f64, big_p95: Option<f64>) -> String {
    let warmup = if mode == "warm" { 1 } else { 0 };
    format!(
        "{{\"schema_version\": 2, \"tool\": \"benchmarks/runner/open_window.py\", \
         \"binary_sha256\": \"{sha}\", \"mode\": \"{mode}\", \"warmup\": {warmup}, \
         \"samples\": 3, \"timeout_s\": 12, \"cache_state\": {{}}, \
         \"document_check\": {{\"document_rule\": \"synthetic\"}}, \
         \"recipe_fixture\": {{\"name\": \"standard\", \"size_bytes\": 1048576, \
           \"sha256\": \"{}\"}}, \
         \"hardware\": {}, \
         \"display\": {}, \
         \"results\": [{}, {}, {}, {}]}}",
        synthetic_fixture_sha(1_048_576),
        synthetic_hardware(),
        synthetic_display(),
        synthetic_probe_result(0, Some(empty_p95), Some(500)),
        synthetic_probe_result(1_048_576, Some(420.5), Some(500)),
        synthetic_probe_result(10_000_000, Some(610.25), Some(500)),
        synthetic_probe_result(100_000_000, big_p95, Some(2000)),
    )
}

fn synthetic_short_lines_manifest(size: &str, bytes: u64) -> String {
    format!(
        "{{\"generator\": \"rustpad-fixtures\", \"size\": \"{size}\", \
           \"out_dir\": \"{PRIVATE_HOME}/{size}\", \"fixtures\": [{{\"recipe\": \"short_lines\", \
           \"title\": \"Many short lines\", \"kind\": \"short_lines\", \"filename\": \"short_lines.txt\", \
           \"bytes\": {bytes}, \"expected_hits\": {hits}, \"queries\": [], \
           \"files\": [{{\"path\": \"short_lines.txt\", \"bytes\": {bytes}, \
             \"expected_hits\": {hits}, \"sha256\": \"{sha}\"}}]}}]}}",
        hits = bytes / 512,
        sha = synthetic_fixture_sha(bytes),
    )
}

fn synthetic_capture(probe_cold_mode: &str, desktop_sha: &str) -> String {
    let baseline = "a".repeat(64);
    let candidate = "b".repeat(64);
    let gigabyte = "c".repeat(64);
    format!(
        "{{\"baseline\": {}, \"candidate\": {}, \
         \"file_open\": {{\
           \"cold\": {{\"baseline\": {}, \"candidate\": {}}},\
           \"warm\": {{\"baseline\": {}, \"candidate\": {}}}\
         }}, \
         \"large_fixtures\": [{}, {}, {{\"generator\": \"rustpad-fixtures\", \"size\": \"1GB\", \
           \"out_dir\": \"{PRIVATE_HOME}/1GB\", \"fixtures\": [{{\"recipe\": \"short_lines\", \
           \"title\": \"Many short lines\", \"kind\": \"short_lines\", \"filename\": \"short_lines.txt\", \
           \"bytes\": 1000000000, \"expected_hits\": 1953125, \"queries\": [], \
           \"files\": [{{\"path\": \"short_lines.txt\", \"bytes\": 1000000000, \
             \"expected_hits\": 1953125, \"sha256\": \"{gigabyte}\"}}]}}]}}], \
         \"desktop\": {{\"binary_sha256\": \"{desktop_sha}\", \"fixture_sha256\": \"{gigabyte}\", \
           \"bytes\": 1000000000, \"passed_checks\": [\"open\", \"original-byte copy\", \
           \"Go to Line\", \"reopen\", \"small-file draft recovery\"]}}}}",
        synthetic_runner_report(&baseline, "baseline", 3792.98, 135044.0),
        synthetic_runner_report(&candidate, "release", 2902.335, 135220.0),
        synthetic_probe(&baseline, "cold", 2772.204, None),
        synthetic_probe(&candidate, probe_cold_mode, 1320.886, Some(1600.226)),
        synthetic_probe(&baseline, "warm", 1500.0, Some(9000.0)),
        synthetic_probe(&candidate, "warm", 700.0, Some(1200.0)),
        synthetic_short_lines_manifest("10MB", 10_000_000),
        synthetic_short_lines_manifest("100MB", 100_000_000),
    )
}

/// Regression (T091 fix-05): the published comparison and samples are produced
/// by the checked-in formatter from measured reports, the cold-start target is
/// the runner's documented metric (not the empty-window probe), the candidate
/// open paths are labelled, and no host name or private path is published.
#[test]
fn t091_compare_formats_capture_with_documented_targets_and_no_private_data() {
    let root = workspace_root();
    let scratch = Scratch::new("compare");
    let capture = scratch.path("capture.json");
    let candidate_sha = "b".repeat(64);
    fs::write(&capture, synthetic_capture("cold", &candidate_sha)).unwrap();
    let out = scratch.path("public");
    let output = run_compare(&root, &capture, &out);
    assert!(
        output.status.success(),
        "compare.py failed: {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        stdout_text(&output),
        stderr_text(&output)
    );
    let markdown =
        fs::read_to_string(out.join("performance-comparison.md")).expect("comparison written");
    let samples =
        fs::read_to_string(out.join("performance-samples.json")).expect("samples written");

    // Cold startup is the runner's first-editable-frame p95 (2902.335), not
    // the empty-window probe (1320.886), which is reported separately.
    let cold_start_row = "| Cold startup | cold | 2902.335 ms | 500 ms | \
        `candidate.cold.metrics.time_to_first_editable_frame_ms.p95` | Missed target |";
    for expected in [
        cold_start_row,
        "| Empty startup paint (separate probe) | cold | 1320.886 ms |",
        "| 1,048,576 bytes | full editable load | asynchronous editable | 500 |",
        "| 10,000,000 bytes | full editable load | read-only viewer | 500 |",
        "| 100,000,000 bytes | full editable load | read-only viewer | 2000 |",
        "## Startup and file opening (cold)",
        "## Startup and file opening (warm)",
        "Mode cold: 3 measured launches per input, 0 untimed warm-up launches, 12 s",
        "Mode warm: 3 measured launches per input, 1 untimed warm-up launches, 12 s",
        "| 2000 | Unavailable | 1600.226 |",
        "## Target misses",
        "**Idle memory (cold)**",
        "**Cold startup (cold)**",
        "original-byte copy",
    ] {
        assert!(
            markdown.contains(expected),
            "comparison missing {expected:?}:\n{markdown}"
        );
    }
    let candidate_desktop = format!("\"binary_sha256\": \"{candidate_sha}\"");
    for expected in [
        "\"generator\": \"benchmarks/runner/compare.py\"",
        "\"candidate_path\": \"asynchronous editable\"",
        "\"candidate_path\": \"read-only viewer\"",
        "\"source\": \"candidate.cold.metrics.time_to_first_editable_frame_ms.p95\"",
        candidate_desktop.as_str(),
    ] {
        assert!(
            samples.contains(expected),
            "samples missing {expected:?}:\n{samples}"
        );
    }
    for text in [&markdown, &samples] {
        assert!(!text.contains(PRIVATE_HOST), "host name published");
        assert!(!text.contains(PRIVATE_HOME), "private path published");
        assert!(!text.contains("\"hostname\""), "hostname key published");
    }

    // A warm report filed as the cold file-open report is rejected.
    let mislabelled = scratch.path("mislabelled.json");
    fs::write(&mislabelled, synthetic_capture("warm", &candidate_sha)).unwrap();
    let rejected = scratch.path("rejected");
    let output = run_compare(&root, &mislabelled, &rejected);
    assert_eq!(output.status.code(), Some(2), "{}", stderr_text(&output));
    assert!(stderr_text(&output).contains("cold file-open report"));
    assert!(!rejected.join("performance-samples.json").exists());

    // A desktop audit of a different build cannot be attached.
    let other_build = scratch.path("other-build.json");
    fs::write(&other_build, synthetic_capture("cold", &"e".repeat(64))).unwrap();
    let output = run_compare(&root, &other_build, &rejected);
    assert_eq!(output.status.code(), Some(2), "{}", stderr_text(&output));
    assert!(stderr_text(&output).contains("desktop.binary_sha256"));
    assert!(!rejected.join("performance-comparison.md").exists());

    // Invalid JSON is reported without writing anything.
    let invalid = scratch.path("invalid.json");
    fs::write(&invalid, "{ not json").unwrap();
    let output = run_compare(&root, &invalid, &rejected);
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr_text(&output).contains("invalid capture JSON"));
}

/// Regression (T091 fix-36): the desktop audit is published under the 1 GB
/// heading, so only the 1,000,000,000-byte manifest fixture may be attached;
/// records using the 10 MB audit fixture or another digest are rejected.
#[test]
fn t091_compare_rejects_non_1gb_desktop_audit() {
    let root = workspace_root();
    let scratch = Scratch::new("compare-desktop-fixture");
    let template = scratch.path("capture.json");
    let candidate_sha = "b".repeat(64);
    fs::write(&template, synthetic_capture("cold", &candidate_sha)).unwrap();
    let variants = scratch.path("variants");
    let script = r#"
import copy
import json
from pathlib import Path
import sys

template, out = Path(sys.argv[1]), Path(sys.argv[2])
out.mkdir(mode=0o700)
base = json.loads(template.read_text())

def variant(name, edit):
    capture = copy.deepcopy(base)
    edit(capture)
    (out / f"{name}.json").write_text(json.dumps(capture))

def ten_mb_record(c):
    c["desktop"]["fixture_sha256"] = "1" * 64
    c["desktop"]["bytes"] = 10_000_000

def one_gb_size_with_ten_mb_digest(c):
    c["desktop"]["fixture_sha256"] = "1" * 64
    c["desktop"]["bytes"] = 1_000_000_000

def unknown_one_gb_digest(c):
    c["desktop"]["fixture_sha256"] = "e" * 64
    c["desktop"]["bytes"] = 1_000_000_000

for edit in (ten_mb_record, one_gb_size_with_ten_mb_digest, unknown_one_gb_digest):
    variant(edit.__name__, edit)
"#;
    let assembled = Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(&template)
        .arg(&variants)
        .output()
        .expect("failed to invoke python3");
    assert!(
        assembled.status.success(),
        "could not build capture variants: {}",
        stderr_text(&assembled)
    );

    for (case, expected) in [
        ("ten_mb_record", "desktop.bytes"),
        ("one_gb_size_with_ten_mb_digest", "desktop.fixture_sha256"),
        ("unknown_one_gb_digest", "desktop.fixture_sha256"),
    ] {
        let capture = variants.join(format!("{case}.json"));
        assert!(capture.exists(), "variant {case} was not generated");
        let out = scratch.path(&format!("rejected-{case}"));
        let output = run_compare(&root, &capture, &out);
        let stderr = stderr_text(&output);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{case}: compare.py must refuse a non-1 GB desktop record; stdout:\n{}\nstderr:\n{stderr}",
            stdout_text(&output)
        );
        assert!(
            stderr.contains(expected),
            "{case}: expected {expected:?} in stderr:\n{stderr}"
        );
        assert!(
            !out.join("performance-comparison.md").exists()
                && !out.join("performance-samples.json").exists(),
            "{case}: nothing may be written for an invalid desktop record"
        );
    }
}

/// Regression (T091 fix-12): the documented T079 runner commands must emit
/// `--mode both` reports with separate cold and warm sections that
/// `compare.py` accepts without hand-merging JSON, and a single-mode report
/// must still be rejected.
#[test]
fn t091_documented_runner_commands_feed_compare_in_both_mode_shape() {
    let root = workspace_root();
    let scratch = Scratch::new("documented-compare");
    let fixture = scratch.path("small.txt");
    write_small_fixture(&fixture);
    let binary = env!("CARGO_BIN_EXE_rustpad");
    let recipe = recipe_path(&root);

    let docs = fs::read_to_string(
        root.join("docs")
            .join("performance")
            .join("v0.6-verification.md"),
    )
    .expect("v0.6 verification document exists");
    let runner_section = docs
        .split("### Launch, idle RSS, UI latency and search (T079 runner)")
        .nth(1)
        .expect("T079 runner section exists")
        .split("### In-process startup phase confirmation")
        .next()
        .expect("T079 runner section is delimited");
    assert_eq!(
        runner_section.matches("benchmarks/runner/run.py").count(),
        2,
        "documented T079 workflow must run exactly baseline and release commands:\n{runner_section}"
    );
    for required in [
        "--build-mode baseline --fixture-name standard --mode both",
        "--build-mode release --fixture-name standard --mode both",
    ] {
        assert!(
            runner_section.contains(required),
            "documented T079 commands are missing {required:?}:\n{runner_section}"
        );
    }
    assert!(
        !runner_section.contains("--mode cold") && !runner_section.contains("--mode warm"),
        "documented T079 runner commands must not emit single-mode reports:\n{runner_section}"
    );

    for build_mode in ["baseline", "release"] {
        let report_dir = scratch.path(&format!("{build_mode}-report"));
        let output = run_runner(
            &root,
            &[
                "--binary",
                binary,
                "--recipe",
                recipe.to_str().unwrap(),
                "--fixture",
                fixture.to_str().unwrap(),
                "--build-mode",
                build_mode,
                "--mode",
                "both",
                "--samples",
                "1",
                "--warmup",
                "0",
                "--ui-iterations",
                "1",
                "--search-iterations",
                "1",
                "--idle-ms",
                "20",
                "--settle-ms",
                "20",
                "--poll-ms",
                "2",
                "--timeout-ms",
                "15000",
                "--format",
                "markdown",
                "--output-dir",
                report_dir.to_str().unwrap(),
            ],
        );
        assert!(
            output.status.success(),
            "documented runner set {build_mode} failed with {:?}\nstdout:\n{}\nstderr:\n{}",
            output.status.code(),
            stdout_text(&output),
            stderr_text(&output)
        );
    }

    let template = scratch.path("capture-template.json");
    fs::write(&template, synthetic_capture("cold", &"b".repeat(64))).unwrap();
    let capture = scratch.path("capture.json");
    let rejected_capture = scratch.path("single-capture.json");
    let script = r#"
import json
from pathlib import Path
import sys

template, baseline, release, output, rejected = map(Path, sys.argv[1:])
capture = json.loads(template.read_text())
for label, path in (("baseline", baseline), ("candidate", release)):
    report = json.loads(path.read_text())
    capture[label] = report
    sha = report["build"]["sha256"]
    for mode in ("cold", "warm"):
        probe = capture["file_open"][mode][label]
        probe["binary_sha256"] = sha
        # Probes run on the same host and display as the runner.
        probe["hardware"] = dict(report["hardware"])
        probe["display"] = dict(report["display"])
    print(sha)
capture["desktop"]["binary_sha256"] = capture["candidate"]["build"]["sha256"]
output.write_text(json.dumps(capture))
del capture["baseline"]["warm"]
rejected.write_text(json.dumps(capture))
"#;
    let assembled = Command::new("python3")
        .arg("-c")
        .arg(script)
        .args([
            template,
            scratch.path("baseline-report").join("report.json"),
            scratch.path("release-report").join("report.json"),
            capture.clone(),
            rejected_capture.clone(),
        ])
        .output()
        .expect("failed to invoke python3");
    assert!(
        assembled.status.success(),
        "could not assemble captures: {}",
        stderr_text(&assembled)
    );
    let hashes = stdout_text(&assembled);
    let mut hashes = hashes.lines();
    let baseline_sha = hashes.next().expect("baseline digest");
    let candidate_sha = hashes.next().expect("candidate digest");
    let out = scratch.path("public");
    let output = run_compare(&root, &capture, &out);
    assert!(
        output.status.success(),
        "compare.py rejected reports produced by the documented --mode both commands: {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        stdout_text(&output),
        stderr_text(&output)
    );
    let markdown =
        fs::read_to_string(out.join("performance-comparison.md")).expect("comparison written");
    let samples =
        fs::read_to_string(out.join("performance-samples.json")).expect("samples written");
    assert!(markdown.contains("## Standard runner (cold and warm)"));
    assert!(markdown.contains(baseline_sha));
    assert!(markdown.contains(candidate_sha));
    assert!(samples.contains("\"cold\"") && samples.contains("\"warm\""));
    for text in [&markdown, &samples] {
        assert!(!text.contains(PRIVATE_HOST), "host name published");
        assert!(
            !text.contains(PRIVATE_HOME),
            "private absolute path published"
        );
    }

    // The old single-mode report shape is rejected, not silently accepted.
    let rejected = scratch.path("rejected");
    let output = run_compare(&root, &rejected_capture, &rejected);
    assert_eq!(output.status.code(), Some(2), "{}", stderr_text(&output));
    assert!(
        stderr_text(&output).contains("baseline.warm must be a JSON object"),
        "unexpected stderr: {}",
        stderr_text(&output)
    );
    assert!(!rejected.join("performance-samples.json").exists());
}

/// Regression (T091 fix-13): `compare.py` publishes "the same Ubuntu host and
/// X11 display" and identical fixture bytes, so it must refuse captures whose
/// baseline and candidate came from different hosts, displays, settings or
/// fixture files, instead of matching rows by byte count alone.
#[test]
fn t091_compare_rejects_mixed_hosts_settings_and_fixture_digests() {
    let root = workspace_root();
    let scratch = Scratch::new("compare-identity");
    let template = scratch.path("capture.json");
    fs::write(&template, synthetic_capture("cold", &"b".repeat(64))).unwrap();
    let variants = scratch.path("variants");
    let script = r#"
import copy
import json
from pathlib import Path
import sys

template, out = Path(sys.argv[1]), Path(sys.argv[2])
out.mkdir(mode=0o700)
base = json.loads(template.read_text())

def row(report, size):
    return next(result for result in report["results"] if result["bytes"] == size)

def variant(name, edit):
    capture = copy.deepcopy(base)
    edit(capture)
    (out / f"{name}.json").write_text(json.dumps(capture))

def other_cpu(c): c["baseline"]["hardware"]["cpu_model"] = "Other CPU"
def other_host(c): c["baseline"]["hardware"]["hostname"] = "another-host"
def other_screen(c): c["baseline"]["display"]["screen_width"] = 1920
def other_env(c): c["baseline"]["display"]["environment"] = {"GDK_BACKEND": "wayland"}
def other_settings(c): c["baseline"]["recipe"]["settings"]["samples"] = 3
def other_standard(c): c["candidate"]["fixture"]["sha256"] = "e" * 64
def unknown_10mb(c):
    row(c["file_open"]["cold"]["baseline"], 10_000_000)["fixture_sha256"] = "9" * 64
def cross_build_10mb(c):
    # Both digests are real manifest files of the same size, yet the two
    # builds opened different bytes.
    c["large_fixtures"][0]["fixtures"][0]["files"].append(
        {"path": "other.txt", "bytes": 10_000_000, "expected_hits": 1, "sha256": "9" * 64}
    )
    row(c["file_open"]["cold"]["baseline"], 10_000_000)["fixture_sha256"] = "9" * 64
def cross_build_medium(c):
    row(c["file_open"]["warm"]["candidate"], 1_048_576)["fixture_sha256"] = "e" * 64
def missing_100mb(c):
    row(c["file_open"]["warm"]["candidate"], 100_000_000)["fixture_sha256"] = None
def probe_other_cpu(c):
    c["file_open"]["warm"]["candidate"]["hardware"]["cpu_model"] = "Other CPU"
def probe_other_display(c):
    c["file_open"]["cold"]["baseline"]["display"]["screen_height"] = 1080
def review_repro(c):
    other_cpu(c)
    row(c["file_open"]["cold"]["baseline"], 10_000_000)["fixture_sha256"] = "8" * 64
    c["candidate"]["fixture"]["sha256"] = "7" * 64
def probe_without_document_check(c):
    del c["file_open"]["cold"]["candidate"]["document_check"]
def runner_without_document_check(c):
    del c["baseline"]["measurement_method"]["document_check"]

for edit in (
    other_cpu, other_host, other_screen, other_env, other_settings, other_standard,
    unknown_10mb, cross_build_10mb, cross_build_medium, missing_100mb,
    probe_other_cpu, probe_other_display, review_repro,
    probe_without_document_check, runner_without_document_check,
):
    variant(edit.__name__, edit)
"#;
    let assembled = Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(&template)
        .arg(&variants)
        .output()
        .expect("failed to invoke python3");
    assert!(
        assembled.status.success(),
        "could not build capture variants: {}",
        stderr_text(&assembled)
    );

    // The unmodified capture is comparable and keeps its same-host sentence.
    let accepted = scratch.path("accepted");
    let output = run_compare(&root, &template, &accepted);
    assert!(
        output.status.success(),
        "consistent capture rejected: {}",
        stderr_text(&output)
    );
    let markdown = fs::read_to_string(accepted.join("performance-comparison.md")).unwrap();
    assert!(markdown.contains("on the same Ubuntu host and X11 display"));

    for (case, expected) in [
        ("other_cpu", "baseline.hardware.cpu_model differs"),
        ("other_host", "baseline.hardware.hostname differs"),
        ("other_screen", "baseline.display.screen_width differs"),
        ("other_env", "baseline.display.environment differs"),
        ("other_settings", "recipe.settings differ"),
        ("other_standard", "differs from candidate.fixture.sha256"),
        (
            "unknown_10mb",
            "file_open.cold.baseline.results[bytes=10000000].fixture_sha256 does not match any large_fixtures manifest",
        ),
        (
            "cross_build_10mb",
            "file_open.cold.candidate.results[bytes=10000000].fixture_sha256",
        ),
        (
            "cross_build_medium",
            "file_open.warm.candidate.results[bytes=1048576].fixture_sha256",
        ),
        (
            "missing_100mb",
            "file_open.warm.candidate.results[bytes=100000000].fixture_sha256 is missing",
        ),
        ("probe_other_cpu", "file_open.warm.candidate.hardware.cpu_model differs"),
        ("probe_other_display", "file_open.cold.baseline.display.screen_height differs"),
        ("review_repro", "baseline.hardware.cpu_model differs"),
        (
            "probe_without_document_check",
            "file_open.cold.candidate.document_check is missing",
        ),
        (
            "runner_without_document_check",
            "baseline.measurement_method.document_check is missing",
        ),
    ] {
        let capture = variants.join(format!("{case}.json"));
        assert!(capture.exists(), "variant {case} was not generated");
        let out = scratch.path(&format!("rejected-{case}"));
        let output = run_compare(&root, &capture, &out);
        let stderr = stderr_text(&output);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{case}: compare.py must refuse the capture; stdout:\n{}\nstderr:\n{stderr}",
            stdout_text(&output)
        );
        assert!(
            stderr.contains(expected),
            "{case}: expected {expected:?} in stderr:\n{stderr}"
        );
        assert!(!stderr.contains("another-host"), "{case}: host name echoed");
        assert!(
            !out.join("performance-comparison.md").exists()
                && !out.join("performance-samples.json").exists(),
            "{case}: nothing may be written for an incomparable capture"
        );
    }
    // Cross-build mismatches name both builds' digests' locations.
    let output = run_compare(
        &root,
        &variants.join("cross_build_10mb.json"),
        &scratch.path("x"),
    );
    assert!(stderr_text(&output).contains("identical fixture bytes"));
}

/// Regression (T091 fix-19): a freshly written fixture can still have dirty
/// pages in the page cache, which POSIX_FADV_DONTNEED cannot drop. The one
/// shared cold-eviction helper must fsync before advising eviction, both the
/// runner and the probe must use it, and the first-editable-frame runner must
/// not keep a drifting private fsync/eviction copy.
#[test]
fn t091_cold_cache_eviction_fsyncs_before_fadvise_and_probe_uses_shared_helper() {
    let root = workspace_root();
    let runner = root.join("benchmarks").join("runner");
    let script = r#"
import os
import sys
import tempfile
from pathlib import Path

runner = Path(sys.argv[1])
sys.path.insert(0, str(runner))
import run

with tempfile.TemporaryDirectory() as name:
    path = Path(name) / "fixture.bin"
    path.write_bytes(b"x" * 4096)
    events = []
    real_fsync = os.fsync
    real_fadvise = getattr(os, "posix_fadvise", None)
    assert real_fadvise is not None, "Ubuntu must provide posix_fadvise"

    def target_of(fd):
        try:
            return os.path.realpath(os.readlink(f"/proc/self/fd/{fd}"))
        except OSError:
            return ""

    def recording_fsync(fd):
        events.append(("fsync", target_of(fd)))
        return real_fsync(fd)

    def recording_fadvise(fd, offset, length, advice):
        events.append(("fadvise", target_of(fd), advice))
        return real_fadvise(fd, offset, length, advice)

    run.os.fsync = recording_fsync
    run.os.posix_fadvise = recording_fadvise
    assert run.evict_file_cache(path) is True
    wanted = str(path.resolve())
    operations = [event for event in events if event[1] == wanted]
    assert [event[0] for event in operations] == ["fsync", "fadvise"], operations
    assert operations[1][2] == getattr(os, "POSIX_FADV_DONTNEED", 4), operations

source = (runner / "open_window.py").read_text()
assert "bench.evict_file_cache" in source
assert "os.posix_fadvise" not in source, "probe must use the shared helper"
assert "def evict_file_cache" not in source, "probe must not duplicate eviction"
run_source = (runner / "run.py").read_text()
assert run_source.count("os.fsync") == 1, "cold runner keeps a separate fsync copy"
print("ok")
"#;
    let output = Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(&runner)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("failed to invoke python3");
    assert!(
        output.status.success() && stdout_text(&output).trim() == "ok",
        "cold eviction helper check failed:\nstdout:\n{}\nstderr:\n{}",
        stdout_text(&output),
        stderr_text(&output)
    );
}

/// Regression (T091 fix-19): compare.py must refuse captures whose baseline
/// and candidate file-open probes used different sample counts, warm-up
/// counts, timeouts or drawn-document rules, and runner reports timed with
/// different drawn-document rules, instead of publishing the candidate's
/// settings as if they described both builds.
#[test]
fn t091_compare_rejects_mismatched_probe_settings_and_document_checks() {
    let root = workspace_root();
    let scratch = Scratch::new("compare-settings");
    let template = scratch.path("capture.json");
    fs::write(&template, synthetic_capture("cold", &"b".repeat(64))).unwrap();
    let variants = scratch.path("variants");
    let script = r#"
import copy
import json
from pathlib import Path
import sys

template, out = Path(sys.argv[1]), Path(sys.argv[2])
out.mkdir(mode=0o700)
base = json.loads(template.read_text())

def variant(name, edit):
    capture = copy.deepcopy(base)
    edit(capture)
    (out / f"{name}.json").write_text(json.dumps(capture))

def review_repro(c):
    probe = c["file_open"]["cold"]["baseline"]
    probe["samples"] = 1
    probe["timeout_s"] = 30
    probe["document_check"]["document_rule"] = "older drawn-document rule"
def probe_samples(c):
    c["file_open"]["cold"]["baseline"]["samples"] = 1
def probe_warmup(c):
    c["file_open"]["warm"]["baseline"]["warmup"] = 0
def probe_timeout(c):
    c["file_open"]["warm"]["candidate"]["timeout_s"] = 30
def probe_document_cold(c):
    c["file_open"]["cold"]["baseline"]["document_check"]["document_rule"] = "older rule"
def probe_document_warm(c):
    c["file_open"]["warm"]["candidate"]["document_check"]["reference"] = "another reference"
def runner_document_check(c):
    c["baseline"]["measurement_method"]["document_check"]["document_rule"] = "older rule"

for edit in (
    review_repro, probe_samples, probe_warmup, probe_timeout,
    probe_document_cold, probe_document_warm, runner_document_check,
):
    variant(edit.__name__, edit)
"#;
    let assembled = Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(&template)
        .arg(&variants)
        .output()
        .expect("failed to invoke python3");
    assert!(
        assembled.status.success(),
        "could not build capture variants: {}",
        stderr_text(&assembled)
    );

    for case in [
        "review_repro",
        "probe_samples",
        "probe_warmup",
        "probe_timeout",
        "probe_document_cold",
        "probe_document_warm",
        "runner_document_check",
    ] {
        let expected: Vec<&str> = match case {
            "review_repro" => vec![
                "file_open.cold.baseline.samples differs from file_open.cold.candidate.samples",
                "file_open.cold.baseline.timeout_s differs from file_open.cold.candidate.timeout_s",
                "file_open.cold.baseline.document_check differs from file_open.cold.candidate.document_check",
                "document_rule",
                "identical measurement settings",
            ],
            "probe_samples" => vec!["file_open.cold.baseline.samples differs"],
            "probe_warmup" => vec!["file_open.warm.baseline.warmup differs"],
            "probe_timeout" => vec![
                "file_open.warm.baseline.timeout_s differs from file_open.warm.candidate.timeout_s",
            ],
            "probe_document_cold" => vec![
                "file_open.cold.baseline.document_check differs from file_open.cold.candidate.document_check",
                "document_rule",
            ],
            "probe_document_warm" => vec![
                "file_open.warm.baseline.document_check differs from file_open.warm.candidate.document_check",
                "reference",
            ],
            "runner_document_check" => vec![
                "baseline.measurement_method.document_check differs from candidate.measurement_method.document_check",
                "document_rule",
            ],
            other => panic!("unexpected case {other}"),
        };
        let capture = variants.join(format!("{case}.json"));
        assert!(capture.exists(), "variant {case} was not generated");
        let out = scratch.path(&format!("rejected-{case}"));
        let output = run_compare(&root, &capture, &out);
        let stderr = stderr_text(&output);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{case}: compare.py must refuse mismatched probe settings or document checks; stdout:\n{}\nstderr:\n{stderr}",
            stdout_text(&output)
        );
        for required in expected {
            assert!(
                stderr.contains(required),
                "{case}: expected {required:?} in stderr:\n{stderr}"
            );
        }
        assert!(
            !out.join("performance-comparison.md").exists()
                && !out.join("performance-samples.json").exists(),
            "{case}: nothing may be written for an incomparable capture"
        );
    }
}

/// Regression (T091 fix-13): the open-time probe and the runner's first
/// editable frame must stop on drawn document text, not on window chrome plus
/// a matching title. The pure document-area rules reject chrome, scrollbar,
/// status-line and plain-background changes, and the real probe cannot
/// complete a sample for a 1-byte file whose document area shows no lines.
#[test]
fn t091_open_window_probe_waits_for_drawn_document_not_chrome() {
    let root = workspace_root();
    let runner = root.join("benchmarks").join("runner");
    let script = r#"
import sys
sys.path.insert(0, sys.argv[1])
import x11

COLUMNS, ROWS, CELL = x11.GRID_COLUMNS, x11.GRID_ROWS, 4
BG, CHROME, INK = b"\xff\xff\xff\x00", b"\x30\x30\x30\x00", [b"\x00\x00\x00\x00", b"\x55\x55\x55\x00", b"\xaa\xaa\xaa\x00"]

def frame(paint):
    cells = [[BG] * COLUMNS for _ in range(ROWS)]
    for row in range(0, int(ROWS * 0.25)):
        for column in range(COLUMNS):
            cells[row][column] = CHROME
    paint(cells)
    return (b"".join(b"".join(row) for row in cells), CELL)

reference = frame(lambda cells: None)

def title_and_chrome(cells):
    # New tab label / header title, scrollbar and status line only.
    for column in range(10, 60):
        cells[5][column] = INK[0]
        cells[20][column] = INK[1]
    for row in range(ROWS):
        cells[row][COLUMNS - 3] = INK[2]
    for row in range(int(ROWS * 0.90), ROWS):
        for column in range(0, 80):
            cells[row][column] = INK[row % 3]

def background_swap(cells):
    for row in range(int(ROWS * 0.3), int(ROWS * 0.9)):
        for column in range(COLUMNS):
            cells[row][column] = b"\xf0\xf0\xf0\x00"

def text_lines(cells):
    title_and_chrome(cells)
    for row in range(int(ROWS * 0.32), int(ROWS * 0.85)):
        if row % 3 == 2:
            continue
        for column in range(4, 70, 2):
            cells[row][column] = INK[(row + column) % 3]

def one_line(cells):
    for column in range(4, 12):
        cells[int(ROWS * 0.32)][column] = INK[column % 3]

chrome = frame(title_and_chrome)
swap = frame(background_swap)
text = frame(text_lines)
single = frame(one_line)
assert x11.frame_colors(chrome) >= 2, "chrome frame has colours (old stop rule passed)"
assert not x11.document_painted(chrome, reference), "chrome/title change is not a document"
assert not x11.document_painted(swap, reference), "plain background swap is not text"
assert not x11.document_painted(single, reference), "one short line is not a painted viewport"
assert x11.document_painted(text, reference), "drawn lines are a painted document"
assert x11.shows_empty_editor(reference, reference)
assert x11.shows_empty_editor(chrome, reference), "chrome changes keep the empty editor"
assert not x11.shows_empty_editor(text, reference)
assert x11.document_change((b"\x00" * 12, 3), reference) is None, "pixel formats differ"
assert x11.document_change(None, reference) is None
print("ok")
"#;
    let output = Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(&runner)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("failed to invoke python3");
    assert!(
        output.status.success() && stdout_text(&output).trim() == "ok",
        "document-area rules failed:\nstdout:\n{}\nstderr:\n{}",
        stdout_text(&output),
        stderr_text(&output)
    );

    // The real probe on the reviewer's 1-byte file: chrome and the matching
    // title appear, but the document area never shows lines of text, so the
    // sample is incomplete rather than timed.
    let scratch = Scratch::new("open-window-chrome");
    let tiny = scratch.path("x.txt");
    fs::write(&tiny, "x").unwrap();
    let report_path = scratch.path("tiny.json");
    let binary = env!("CARGO_BIN_EXE_rustpad");
    let output = run_open_window(
        &root,
        &[
            "--runner",
            runner.to_str().unwrap(),
            "--binary",
            binary,
            "--samples",
            "1",
            "--timeout",
            "4",
            "--output",
            report_path.to_str().unwrap(),
            tiny.to_str().unwrap(),
        ],
    );
    assert!(
        output.status.success(),
        "probe failed: {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        stdout_text(&output),
        stderr_text(&output)
    );
    let json = fs::read_to_string(&report_path).expect("probe report written");
    let tiny_entry = json
        .split("\"bytes\": 1,")
        .nth(1)
        .unwrap_or_else(|| panic!("1-byte entry missing: {json}"));
    assert!(
        tiny_entry.contains("waiting for drawn document text"),
        "1-byte sample must not complete on window chrome: {json}"
    );
    assert!(tiny_entry.contains("\"samples_ms\": []"), "{json}");
    assert!(tiny_entry.contains("\"meets_target\": false"), "{json}");
    assert!(json.contains("\"document_check\""), "{json}");
    // The bare startup entry still completes on the painted empty editor.
    let empty_entry = json
        .split("\"bytes\": 0,")
        .nth(1)
        .unwrap_or_else(|| panic!("startup entry missing: {json}"));
    let empty_entry = empty_entry.split("\"bytes\": 1,").next().unwrap();
    assert!(empty_entry.contains("\"failed_samples\": []"), "{json}");
}

#[test]
fn t079_runner_rejects_invalid_binary_fixture_recipe_and_options() {
    let root = workspace_root();
    let scratch = Scratch::new("failure");
    let fixture = scratch.path("small.txt");
    write_small_fixture(&fixture);
    let recipe = recipe_path(&root);
    let binary = env!("CARGO_BIN_EXE_rustpad");

    // Missing binary.
    let missing_binary = scratch.path("missing-rustpad");
    let output = run_runner(
        &root,
        &[
            "--binary",
            missing_binary.to_str().unwrap(),
            "--recipe",
            recipe.to_str().unwrap(),
            "--fixture",
            fixture.to_str().unwrap(),
        ],
    );
    assert!(!output.status.success(), "missing binary must fail");
    assert!(
        stderr_text(&output).contains("binary not found"),
        "unexpected stderr: {}",
        stderr_text(&output)
    );

    // Missing fixture.
    let missing_fixture = scratch.path("missing.fixture");
    let output = run_runner(
        &root,
        &[
            "--binary",
            binary,
            "--recipe",
            recipe.to_str().unwrap(),
            "--fixture",
            missing_fixture.to_str().unwrap(),
        ],
    );
    assert!(!output.status.success(), "missing fixture must fail");
    assert!(
        stderr_text(&output).contains("fixture not found"),
        "unexpected stderr: {}",
        stderr_text(&output)
    );

    // Invalid recipe JSON.
    let invalid_recipe = scratch.path("invalid-recipe.json");
    fs::write(&invalid_recipe, "{ not valid json").unwrap();
    let output = run_runner(
        &root,
        &[
            "--binary",
            binary,
            "--recipe",
            invalid_recipe.to_str().unwrap(),
            "--fixture",
            fixture.to_str().unwrap(),
        ],
    );
    assert!(!output.status.success(), "invalid recipe must fail");
    assert!(
        stderr_text(&output).contains("invalid recipe JSON"),
        "unexpected stderr: {}",
        stderr_text(&output)
    );

    // Fixture without enough search matches.
    let no_match_fixture = scratch.path("no-match.txt");
    fs::write(&no_match_fixture, "alpha beta gamma\n").unwrap();
    let output = run_runner(
        &root,
        &[
            "--binary",
            binary,
            "--recipe",
            recipe.to_str().unwrap(),
            "--fixture",
            no_match_fixture.to_str().unwrap(),
            "--search-iterations",
            "1",
        ],
    );
    assert!(!output.status.success(), "fixture without query must fail");
    assert!(
        stderr_text(&output).contains("search query"),
        "unexpected stderr: {}",
        stderr_text(&output)
    );

    // Invalid sample count and invalid mode.
    let output = run_runner(
        &root,
        &[
            "--binary",
            binary,
            "--recipe",
            recipe.to_str().unwrap(),
            "--fixture",
            fixture.to_str().unwrap(),
            "--samples",
            "0",
        ],
    );
    assert!(!output.status.success(), "zero samples must fail");
    assert!(
        stderr_text(&output).contains("samples"),
        "unexpected stderr: {}",
        stderr_text(&output)
    );

    let output = run_runner(
        &root,
        &[
            "--binary",
            binary,
            "--recipe",
            recipe.to_str().unwrap(),
            "--fixture",
            fixture.to_str().unwrap(),
            "--mode",
            "lukewarm",
        ],
    );
    assert!(!output.status.success(), "invalid mode must fail");
    assert!(
        stderr_text(&output).contains("invalid --mode"),
        "unexpected stderr: {}",
        stderr_text(&output)
    );
}

#[test]
fn t079_recipe_and_baseline_document_define_comparable_fixtures_and_method() {
    let root = workspace_root();
    let recipe_text = fs::read_to_string(recipe_path(&root)).expect("recipe.json exists");
    for required in [
        "\"small\"",
        "\"standard\"",
        "\"large\"",
        "\"size_bytes\": 65536",
        "\"size_bytes\": 1048576",
        "\"size_bytes\": 10485760",
        "\"samples\"",
        "\"query\": \"needle\"",
        "\"targets\"",
        "\"cold\"",
        "\"warm\"",
    ] {
        assert!(
            recipe_text.contains(required),
            "recipe.json is missing {required}"
        );
    }
    let baseline = root.join("docs").join("performance").join("baseline.md");
    let text = fs::read_to_string(&baseline).expect("docs/performance/baseline.md exists");
    for required in [
        "hardware",
        "build mode",
        "display",
        "cache state",
        "median",
        "p95",
        "sample count",
        "cold",
        "warm",
        "time to first editable frame",
        "idle RSS",
        "UI latency",
        "search speed",
        "peak memory",
    ] {
        assert!(
            text.to_lowercase().contains(&required.to_lowercase()),
            "baseline.md is missing {required:?}"
        );
    }
}

/// Regression (T091 fix-24): window discovery and `wait_window` must only
/// consider mapped windows owned by the spawned process (and matching the
/// title hint). A stale RustPad window with the same fixture title from
/// another process must never be returned as the timed sample's window.
#[test]
fn t091_runner_pid_matches_window_and_ignores_stale_same_title_window() {
    let root = workspace_root();
    let runner = root.join("benchmarks").join("runner");
    let script = r#"
import sys
import tempfile
import threading
import time
from pathlib import Path
from types import SimpleNamespace

runner = Path(sys.argv[1])
sys.path.insert(0, str(runner))
import run
import x11

viewable = SimpleNamespace(map_state=x11.IS_VIEWABLE, width=640, height=480)

class FakeProcess:
    def __init__(self, pid):
        self.pid = pid

    def poll(self):
        return None

def make_client():
    client = object.__new__(x11.X11Client)
    client.root = 1
    client.windows = {}
    client._children = lambda window: list(
        client.windows.get("children", {}).get(window, [])
    )
    client.window_attributes = lambda window: (
        viewable if window in client.windows.get("mapped", ()) else None
    )
    client._window_title = lambda window: client.windows.get("titles", {}).get(window, "")
    client._window_pid = lambda window: client.windows.get("pids", {}).get(window)
    return client

client = make_client()
client.windows = {
    "children": {1: [10, 30, 40]},
    "mapped": {10, 30, 40},
    "titles": {
        10: "fixture.txt - RustPad",
        30: "",
        40: "Untitled - RustPad",
    },
    "pids": {10: 111, 30: None, 40: 222},
}
# Only the spawned pid and a title matching the hint qualify.
assert client.find_window_now(222, "RustPad") == 40
assert client.find_window_now(111, "RustPad") == 10
assert client.find_window_now(999, "RustPad") is None
assert client.find_window_now(222, "fixture.txt") is None, "stale pid/title excluded"

# wait_window must wait for the spawned pid's document window instead of
# timing the stale same-title window from another process.
wait_client = make_client()
wait_client.windows = {
    "children": {1: [10, 30]},
    "mapped": {10, 30},
    "titles": {10: "fixture.txt - RustPad", 30: ""},
    "pids": {10: 111, 30: None},
}
process = FakeProcess(222)
settings = {"timeout_ms": 800, "poll_ms": 5, "window_title": "RustPad"}
with tempfile.TemporaryDirectory() as name:
    stderr = Path(name) / "stderr.log"

    def publish_new_window():
        time.sleep(0.06)
        wait_client.windows["children"][1].append(20)
        wait_client.windows["mapped"].add(20)
        wait_client.windows["titles"][20] = "fixture.txt - RustPad"
        wait_client.windows["pids"][20] = 222

    publish = threading.Thread(target=publish_new_window, daemon=True)
    publish.start()
    started = time.monotonic()
    window = run.wait_window(
        wait_client, process, 222, settings, stderr, "fixture.txt"
    )
    elapsed = time.monotonic() - started
    assert window == 20, window
    assert elapsed >= 0.04, f"returned before the spawned window mapped: {elapsed}"

    # Even if discovery returned a stale window id, wait_window itself rejects
    # it because its _NET_WM_PID does not match the spawned process.
    stale_client = make_client()
    stale_client.windows = {
        "children": {1: [10]},
        "mapped": {10},
        "titles": {10: "fixture.txt - RustPad"},
        "pids": {10: 111},
    }
    stale_client.find_window_now = lambda pid, hint: 10
    fast = {"timeout_ms": 80, "poll_ms": 5, "window_title": "RustPad"}
    try:
        run.wait_window(stale_client, process, 222, fast, stderr, "fixture.txt")
    except run.BenchError as error:
        assert "did not open fixture.txt" in str(error), str(error)
    else:
        raise AssertionError("wait_window accepted a stale window from another pid")
print("ok")
"#;
    let output = Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(&runner)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("failed to invoke python3");
    assert!(
        output.status.success() && stdout_text(&output).trim() == "ok",
        "stale-window regression check failed:\nstdout:\n{}\nstderr:\n{}",
        stdout_text(&output),
        stderr_text(&output)
    );
}

/// Keep keystrokes out of the editor when Ctrl+F arrives before deferred
/// startup. Require the exact Find query and a painted document match before
/// reporting a search sample.
#[test]
fn t091_runner_search_verifies_find_input_and_rejects_wrong_editor_activation() {
    let root = workspace_root();
    let runner = root.join("benchmarks").join("runner");
    let script = r#"
from pathlib import Path
import sys
import tempfile
import time

sys.path.insert(0, sys.argv[1])
import run
import x11


class Process:
    def poll(self):
        return None


class FakeFindClient:
    def __init__(self, wired_after=1):
        self.editor = "row 000 alpha beta\nneedle needle\n"
        self.original = self.editor
        self.input_text = ""
        self.wired_after = wired_after
        self.attempts = 0
        self.primary = None
        self.f3 = 0

    @property
    def dialog_open(self):
        return self.attempts >= self.wired_after

    def capture_grid(self, window):
        return panel if self.dialog_open else before

    def send_key(self, name, ctrl=False):
        if ctrl and name == "f":
            self.attempts += 1
        elif ctrl and name == "a":
            self.primary = self.input_text if self.dialog_open else self.editor
        elif name == "End":
            self.primary = None
        elif name == "F3":
            self.f3 += 1
            if self.dialog_open and self.input_text == "needle":
                self.primary = "needle"
        else:
            raise AssertionError(f"unexpected key during non-editing setup: {name}")

    def send_text(self, text):
        if self.dialog_open:
            self.input_text += text
        else:
            self.editor += text

    def read_primary_text(self, timeout_ms=250, max_bytes=4096):
        return self.primary


COLUMNS, ROWS, CELL = x11.GRID_COLUMNS, x11.GRID_ROWS, 4
BG = b"\xff\xff\xff\x00"
INK = b"\x20\x20\x20\x00"


def frame(rows=None):
    cells = [[BG] * COLUMNS for _ in range(ROWS)]
    for row, columns in (rows or []):
        for column in columns:
            cells[row][column] = INK
    return (b"".join(b"".join(line) for line in cells), CELL)


before = frame()
panel = frame([(75, range(3, 110)), (76, range(3, 110))])
chrome_only = frame([(2, [10, 11, 12]), (3, [20, 21, 22]), (90, [4, 5, 6]), (91, [7, 8, 9]), (80, [30, 31, 32])])
document_change = frame([(20, [10, 11, 12]), (21, [20, 21, 22])])


class FakeResultClient:
    def __init__(self, frames, primary):
        self.frames = list(frames)
        self.primary = primary
        self.captures = 0

    def capture_grid(self, window):
        self.captures += 1
        value = self.frames.pop(0) if self.frames else None
        return value

    def read_primary_text(self, timeout_ms=250, max_bytes=4096):
        value = self.primary
        if value is None:
            return None
        if len(value.encode("utf-8")) > max_bytes:
            return None
        return value


settings = {"timeout_ms": 120, "poll_ms": 5, "query": "needle"}
setup_settings = {**settings, "timeout_ms": 600}
region = run.SEARCH_REGION_EDITOR

# A changed chrome/status/panel frame is not a Find activation or result.
assert not run.search_match_painted(before, chrome_only, region)
assert not run.search_match_painted(None, document_change, region)
assert not run.search_match_painted(before, (b"\x00", 1), region)
assert run.search_match_painted(before, document_change, region)
assert not run.verify_search_result(
    FakeResultClient([], "needle"), before, chrome_only, "needle", region, 5
), "chrome/status-only frame accepted as a search result"
assert not run.verify_search_result(
    FakeResultClient([], None), before, document_change, "needle", region, 5
), "document change without a selected query match accepted"
assert run.verify_search_result(
    FakeResultClient([], "needle"), before, document_change, "needle", region, 5
)

# Old wrong-editor activation: document repaint from typing/newline, but
# PRIMARY is not the selected query. The measured result must time out.
try:
    run.wait_search_result_frame(
        FakeResultClient([document_change], "needle\n"),
        window=1,
        before=before,
        process=Process(),
        settings=settings,
        region=region,
        query="needle",
    )
except run.BenchError as error:
    assert "timed out" in str(error), str(error)
else:
    raise AssertionError("unselected document input counted as a search result")

# When the first Ctrl+F races startup, retry without modifying the editor.
deferred = FakeFindClient(wired_after=2)
used = run.prepare_search_query(
    deferred, window=1, process=Process(), settings=setup_settings,
    query="needle", viewer_active=False,
)
assert used == 2, used
assert deferred.attempts == 2, deferred.attempts
assert deferred.editor == deferred.original, "setup left query text in the editor"
assert deferred.input_text == "needle", deferred.input_text
assert deferred.f3 == 0, "setup timed or ran a search"
assert deferred.primary is None, "setup selection was left active"

# Positive workflow: first Ctrl+F focuses the Find input; F3 selects a match
# in the document region and PRIMARY exposes it.
positive = FakeFindClient()
used = run.prepare_search_query(
    positive, window=1, process=Process(), settings=settings,
    query="needle", viewer_active=False,
)
assert used == 1, used
assert positive.input_text == "needle"
positive.send_key("F3")
assert positive.primary == "needle"
result_client = FakeResultClient([document_change], positive.primary)
frame_out, frame_at = run.wait_search_result_frame(
    result_client, window=1, before=before, process=Process(),
    settings=settings, region=region, query="needle",
)
assert frame_out == document_change
assert frame_at > 0

# Permanently wrong editor focus must fail setup within the bounded timeout,
# never fall through to timing editor typing/newlines.
stuck = FakeFindClient(wired_after=999)
started = time.monotonic()
try:
    run.prepare_search_query(
        stuck, window=1, process=Process(), settings=settings,
        query="needle", viewer_active=False,
    )
except run.BenchError as error:
    assert "Find panel to appear" in str(error), str(error)
else:
    raise AssertionError("wrong-editor activation passed Find input verification")
elapsed = time.monotonic() - started
assert elapsed < 2.0, f"bounded setup retry took {elapsed:.3f}s"
assert stuck.f3 == 0
assert stuck.editor == stuck.original

# If the controls repaint but GTK did not focus the Find entry, the content
# check must still fail closed.
wrong_focus = FakeFindClient()
wrong_focus.read_primary_text = lambda **kwargs: wrong_focus.editor
try:
    run.prepare_search_query(wrong_focus, 1, Process(), settings, "needle")
except run.BenchError as error:
    assert "could not verify query" in str(error), str(error)
else:
    raise AssertionError("incorrect Find input passed exact verification")
assert wrong_focus.f3 == 0
print("ok")
"#;
    let output = Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(&runner)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("failed to invoke python3");
    assert!(
        output.status.success() && stdout_text(&output).trim() == "ok",
        "search verification regression failed:\nstdout:\n{}\nstderr:\n{}",
        stdout_text(&output),
        stderr_text(&output)
    );
}

/// Require a changed viewer frame and confirmation that GTK painted a
/// selected match. A scan completion or a no-match result cannot succeed.
#[test]
fn t091_runner_viewer_search_requires_painted_match_after_complete_status() {
    let root = workspace_root();
    let runner = root.join("benchmarks").join("runner");
    let script = r#"
from pathlib import Path
import sys
import tempfile

sys.path.insert(0, sys.argv[1])
import run
import x11

COLUMNS, ROWS, CELL = x11.GRID_COLUMNS, x11.GRID_ROWS, 4
BG = b"\xff\xff\xff\x00"
INK = b"\x20\x20\x20\x00"


def frame(rows=None):
    cells = [[BG] * COLUMNS for _ in range(ROWS)]
    for row, columns in (rows or []):
        for column in columns:
            cells[row][column] = INK
    return (b"".join(b"".join(line) for line in cells), CELL)


before = frame()
chrome_only = frame([(2, [10, 11, 12]), (90, [4, 5, 6])])
document_change = frame([(35, [10, 11, 12]), (36, [20, 21, 22])])


class Process:
    def poll(self):
        return None


class ViewerClient:
    def __init__(self, status, frames, states):
        self.status = status
        self.frames = iter(frames)
        self.states = iter(states)
        self.last = None
        self.captures = 0

    def capture_grid(self, window):
        self.captures += 1
        state = next(self.states, None)
        if state is not None:
            self.status.write_text(state)
        self.last = next(self.frames, self.last)
        return self.last


settings = {"timeout_ms": 160, "poll_ms": 3}


def wait(client):
    return run.wait_large_search_result(
        client, 1, before, Process(), settings, client.status, "result",
        done_status="selected",
    )


with tempfile.TemporaryDirectory() as name:
    status = Path(name) / "status"
    status.write_text("running")
    client = ViewerClient(
        status, [document_change, chrome_only, before, document_change],
        ["complete", "selected"],
    )
    assert wait(client) == document_change
    assert client.captures == 4, client.captures

    for state, frame, error_fragment in [
        ("selected", before, "timed out"),
        ("complete", document_change, "timed out"),
        ("no_match", document_change, "no_match"),
    ]:
        status.write_text(state)
        try:
            wait(ViewerClient(status, [frame], []))
        except run.BenchError as error:
            assert error_fragment in str(error), str(error)
        else:
            raise AssertionError(f"viewer accepted {state} without a painted match")

print("ok")
"#;
    let output = Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(&runner)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("failed to invoke python3");
    assert!(
        output.status.success() && stdout_text(&output).trim() == "ok",
        "viewer search match gate regression failed:\nstdout:\n{}\nstderr:\n{}",
        stdout_text(&output),
        stderr_text(&output)
    );
}
