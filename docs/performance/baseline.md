# RustPad v0.6 Ubuntu performance baselines (T079)

This document defines the repeatable Ubuntu performance baseline method for
RustPad v0.6 and records the environment fields, metric definitions, fixture
definitions, cache state and statistics required for before/after comparisons.
The repeatable runner is `benchmarks/runner/run.py`; its versioned recipe is
`benchmarks/runner/recipe.json` and its registered tests are in
`benchmarks/runner/tests.rs` (compiled through
`crates/app/tests/t079_benchmark.rs`).

## Status of numeric capture in this worktree

The T079 implementation adds the runner, recipe, registered tests and this
method document. This stage worker was restricted to editing the assigned
paths and was not allowed to run Cargo or attach an Xvfb/desktop display; this
checkout has no built `target/release/rustpad` binary. Therefore this file does
not invent measured numbers. The coordinator runs the command below on the
Ubuntu host and records the emitted samples, median and p95 values.

```bash
python3 benchmarks/runner/run.py \
  --binary target/release/rustpad \
  --fixture-name standard \
  --mode both \
  --format markdown
```

The runner writes `report.json` and `baseline.md` into a private mode-`0700`
temporary directory (or `--output-dir DIR`), plus generated fixtures, private
profiles and stderr logs under that private directory. Generated reports are
not checked in as fixtures; publish measured samples and fixture definitions
with the v0.6 verification record when the coordinator captures them. To
compare baseline and release builds, run the same command with each binary on
the same host, `--build-mode baseline` and `--build-mode release`, and the
exact same `--recipe` and fixture name or fixture file.

## Environment fields recorded for every run

The runner emits the following fields in `report.json` and the report header:

| Field | How it is recorded |
| --- | --- |
| Hardware | OS name/version from `/etc/os-release`, kernel and architecture from `uname`, CPU model from `/proc/cpuinfo` (`model name`), logical CPU count, total RAM from `/proc/meminfo` (`MemTotal`) and hostname. The documented Ubuntu target in this checkout is Ubuntu 24.04.5 LTS on x86_64; exact hardware is populated automatically when the runner executes on the benchmark host. |
| Build mode | `build.build_mode` (`baseline`, `release`, `debug` or explicit `--build-mode`), binary path, binary size and SHA-256 of the executable. Build mode is inferred from the binary path unless overridden. |
| Display | X11 backend, `DISPLAY`, X server vendor, screen width and height, input backend (`XTest` or `XSendEvent`), session type and the GTK environment. The CI-virtualized baseline display is headless Xvfb at `1280x800x24` through `xvfb-run -a -s "-noreset -screen 0 1280x800x24"`; it is not a physical desktop. |
| Cache state | Explicit cold and warm sections described below, including whether `posix_fadvise(POSIX_FADV_DONTNEED)` succeeded for the binary and fixture copy. |
| Fixture identity | Fixture source (`recipe:<name>` or explicit path), SHA-256, exact byte size, line count, search query and query match count; generated fixture definitions are copied into the report. |
| Recipe identity | Recipe path, name, SHA-256 and the complete effective measurement settings. |

The benchmark process uses a fresh private `HOME`/XDG profile per launch with
`GSETTINGS_BACKEND=memory`, `GDK_BACKEND=x11`, `GSK_RENDERER=cairo`,
`GTK_THEME=Adwaita`, `NO_AT_BRIDGE=1`, `LANG=C.UTF-8` and a generated
`gtk-4.0/settings.ini` disabling cursor blink, animations and overlay
scrolling. This keeps frame pixels stable and isolates the run from user
preferences and session state.

## Metrics captured

All times are milliseconds (`ms`) and memory values are kibibytes (`KiB`)
reported by `/proc/<pid>/status`. Every metric in a mode reports `count`,
`median`, `p95`, `min`, `max`, unit, the raw `samples` array, and target status.

| Metric key | What is measured |
| --- | --- |
| `launch_to_first_input_ms` | Cold/warm launch to first input: wall clock from spawning the `rustpad` process with the fixture path until the frame after the first injected editor `a` key differs from the pre-input frame by at least 2 sampled pixel cells. |
| `time_to_first_editable_frame_ms` | Wall clock from spawning the process until the mapped `RustPad` window first presents a painted, non-uniform frame. A configured settle period follows before idle/input measurements. |
| `idle_rss_kib` | Idle RSS (`VmRSS`) after the first editable frame, settle period and idle wait. |
| `ui_latency_ms` | UI latency from injecting an editor `a` key until the first changed sampled frame; the character is removed with BackSpace and the frame settles before the next iteration. Fixtures larger than the default 8 MiB read-only large-file viewer threshold (including the recipe `large` fixture) instead inject `Page_Down` in the viewer/baseline viewport and restore with `Page_Up`, because the viewer has no edit surface. Iterations from all launches in the mode are aggregated. |
| `search_speed_ms` | Search speed through the real `Ctrl+F` find panel (ordinary documents) or the large-file viewer's `Ctrl+F` search bar (fixtures above the 8 MiB threshold). The query is typed and positively verified in the focused Find input through the X11 `PRIMARY` selection (with bounded setup retry if the first `Ctrl+F` predates deferred startup); then time runs from non-editing `F3` (Find Next) until the painted document region changes and `PRIMARY` reads back the selected query match. Editor typing, chrome/status frames and setup sleeps never satisfy the measurement. The large-file viewer additionally requires its private after-paint completion status. Iterations from all launches in the mode are aggregated. |
| `peak_rss_kib` | Peak memory from kernel `VmHWM` after the input-latency and search workload. |

Frame changes are observed by sampling the mapped window's root-window region
with `XGetImage` as a 128x96 pixel grid of native pixel cells. Input is
injected with `XTestFakeKeyEvent` when `libXtst` is available, with
`XSendEvent` as the stdlib-only fallback; the chosen backend is recorded in the
report. The runner uses the real RustPad window, editor, shortcuts and Find
dialog; it does not substitute a mock editor. Search setup and match checks
read bounded X11 `PRIMARY` text through the same already-loaded `libX11`
(`XConvertSelection`/`XGetWindowProperty`); this works for both v0.5.1 and the
v0.6 release without release-only instrumentation, and the only additional
runtime dependency is the existing X11 display connection.

## Statistics and sample counts

- `median` is the median of all samples for that metric in that mode.
- `p95` is nearest-rank: `sorted[ceil(0.95 * count) - 1]`.
- `count` is the number of measured samples; `samples` lists every rounded
  sample. Launch/first-frame/idle/peak metrics use one sample per launch
  (`settings.samples`); UI latency and search speed aggregate every iteration
  from every launch (`samples * ui_iterations` and
  `samples * search_iterations`).
- Cold and warm results are emitted in separate `cold` and `warm` sections
  with their own cache state, metrics and sample counts.
- Targets in the recipe are compared against p95; every miss is listed in
  `target_misses` and in the Markdown "Target misses" section.

Default recipe measurement settings: `samples=10`, `warmup=1`,
`ui_iterations=10`, `search_iterations=5`, `idle_ms=250`, `settle_ms=80`,
`poll_ms=5`, `timeout_ms=15000`, query `needle`, window title `RustPad`.
`run.py` accepts CLI overrides for small tests, but before/after comparisons
must use identical settings and fixture definitions.

## Fixture sizes and settings

`benchmarks/runner/recipe.json` defines these deterministic ASCII fixtures so
before and after runs use the same fixture sizes and settings:

| Fixture | Exact bytes | Lines | Query | Query matches |
| --- | ---: | ---: | --- | ---: |
| `small` | 65,536 (64 KiB) | 1,024 | `needle` | 1,024 |
| `standard` (default) | 1,048,576 (1 MiB) | 16,384 | `needle` | 16,384 |
| `large` | 10,485,760 (10 MiB) | 131,072 | `needle` | 131,072 |

Each line is generated as `NNNNNN needle ` plus deterministic `x` filler and
a newline; filler distribution makes the total exactly `size_bytes`. The
runner records the fixture SHA-256 and definition in every report. Tests use a
small explicit fixture with the same query (`needle`) to exercise the complete
real-binary path quickly. Large generated trees/files are never checked in.

## Cold versus warm cache state

- **Cold**: every sample gets a fresh private profile and a fresh fixture copy
  under the private temp directory. Before spawning the process the runner
  calls `posix_fadvise(POSIX_FADV_DONTNEED)` on the binary and the fixture copy
  so their pages are not preloaded. Shared system libraries are not evicted
  because dropping them requires root privileges; this limitation is recorded
  in the report. `cold.cache_state.binary_fadvise_supported` and
  `fixture_fadvise_supported` record whether the advice succeeded.
- **Warm**: the runner performs `settings.warmup` complete warmup launches
  against the same temporary fixture copy first, then measures samples with no
  cache eviction and OS page cache retained. Each sample still uses a fresh
  private profile so session/recents state does not contaminate the launch.

## Targets and target misses

The recipe defines p95 targets per mode (cold launch to first input 2500 ms
cold / 1800 ms warm, time to first editable frame 2000 ms cold / 1500 ms warm,
idle RSS 262144 KiB, UI latency 60 ms, search speed 250 ms, peak memory
524288 KiB). The runner reports `meets_target` per metric and lists every
target miss with mode, metric, p95 and target. Update the recorded baseline in
the verification record only with measured samples from the same recipe and
fixture definitions.

## Registered tests and failure paths

`benchmarks/runner/tests.rs` registers three Rust tests through
`crates/app/tests/t079_benchmark.rs`:

- `t079_runner_reports_cold_and_warm_statistics_on_small_fixture` launches the
  real Cargo-built `rustpad` executable under the test display on a small
  fixture, runs both cold and warm modes, and verifies report JSON/Markdown,
  fixture identity, hardware/build/display/cache fields, sample counts,
  median/p95 positivity and peak-vs-idle RSS.
- `t079_runner_rejects_invalid_binary_fixture_recipe_and_options` exercises
  failure paths: missing binary, missing fixture, invalid recipe JSON, fixture
  without enough query matches, zero samples and invalid mode.
- `t079_recipe_and_baseline_document_define_comparable_fixtures_and_method`
  checks that the recipe records the three fixture sizes and targets and that
  this document records the required environment fields, metrics and
  statistics.

## Measurement limits

Xvfb validates GTK widgets, the real editor path and the real find panel, but
does not represent a physical desktop, compositor, GPU renderer or physical
keyboard/IME timing. Frame-change detection resolution is bounded by
`poll_ms`; cold eviction covers the binary and fixture, not shared libraries.
These limits are stated in every generated report so baseline numbers are
interpreted with the same method before and after v0.6 changes.
