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
