# T079 benchmark runner

`benchmarks/runner/run.py` is the repeatable Ubuntu performance baseline
runner. It drives the real `rustpad` executable on an X11 display (Xvfb or a
desktop session), uses only the Python standard library (`ctypes` against
`libX11` and optional `libXtst`), and writes both `report.json` and
`baseline.md` into a private mode-`0700` directory.

Install Ubuntu’s `libxtst6` for XTest keyboard input. The runner waits for the
fixture tab to open before typing. Run from the repository root:

```bash
python3 benchmarks/runner/run.py \
  --binary target/release/rustpad \
  --fixture-name standard \
  --mode both \
  --format markdown
```

The recipe (`benchmarks/runner/recipe.json`) holds the fixture sizes, sample
counts, interaction settings, environment and p95 targets. Use the same
`--recipe` and `--fixture-name` (or the same explicit `--fixture`) for before
and after comparisons. Generated fixture bytes are deterministic and reported
with their SHA-256, size and query match count; generated documents, private
profiles and logs are created only under a private temporary directory and
never modify the checked-in recipe or fixtures.

Both `run.py` (`time_to_first_editable_frame_ms`) and `open_window.py` stop a
timed launch only on drawn document text. Each first launches the binary once
with no file (untimed) and keeps the settled empty-editor frame. A sample ends
when the document area differs from that frame on at least 12 sampled rows,
with at least three distinct changed pixel values, at the same window size.
The document area excludes the header bar, menu bar, toolbar, tab strip,
status bar and scrollbar. A matching window title or the window chrome is
never enough. Fixtures must fill several visible lines. Each report records
the rule as `document_check`. `compare.py` refuses reports without it, and also
refuses captures whose builds ran on different hosts or displays, with
different runner settings, probe `samples`/`warmup`/`timeout_s`, or
`document_check` rules, or on different fixture bytes.

## Search measurement (both builds)

The runner presses `Ctrl+F` and waits for the editor's Find controls before
typing. It can repeat the shortcut within the recipe timeout if deferred startup
delays the panel. The read-only viewer already has its Find bar when it opens.
In both cases, the runner selects the input with `Ctrl+A` and reads it back
through the X11 `PRIMARY` selection. It proceeds only when the selection
matches the query exactly, then presses End to collapse the input selection.

Each timed search starts with `F3` (Find Next). For an editable document, the
document region must repaint and X11 `PRIMARY` must contain the selected query
text. The large-file viewer must repaint its window and verifies the match in
its GTK text buffer. It reports `selected` through
`RUSTPAD_LARGE_SEARCH_STATUS_OUT` after GTK paints the selection. The first viewer search includes the streaming scan. Subsequent
samples advance through the results.

The selection reader uses the existing `libX11`, requesting bounded UTF-8 data
on a private X11 window. Each report records these rules as
`measurement_method.search_check`.

Useful options:

- `--mode cold|warm|both`: cold samples use a fresh profile and fresh fixture
  copy per launch and fsync then `posix_fadvise(POSIX_FADV_DONTNEED)` the
  binary and fixture copy; warm runs one configured warmup launch and keeps
  page cache.

For the T084 `short_lines` open-time fixtures (token `T084_NEEDLE`), use the
scripted X11 startup probe instead of `run.py` (whose recipe search query is
`needle`):

```bash
python3 benchmarks/runner/open_window.py \
  --runner benchmarks/runner --binary target/release/rustpad \
  --mode cold --warmup 0 --samples 3 --timeout 12 \
  --recipe-fixture standard \
  --output /tmp/rustpad-open-cold.json /tmp/rustpad-fixtures/10MB/short_lines.txt
```

`--mode cold` preserves the probe's fresh-profile, fsync plus
`POSIX_FADV_DONTNEED` cache eviction before every launch; `--mode warm --warmup
1` retains page cache and runs one untimed warm-up launch per path before
measured samples.
`--recipe-fixture standard` adds the runner's generated 1 MiB fixture (the asynchronous editable
medium open) alongside the bare startup path. The report records `mode`,
`warmup`, `samples`, `timeout_s`, `cache_state`, `hardware`, `display` and
`recipe_fixture` alongside `binary_sha256` and the per-path fields (`bytes`,
`fixture_sha256`, `samples_ms`, `median_ms`, `p95_ms`, `target_ms`,
`meets_target`, `failed_samples`). The 1 MiB and 10 MB fixtures have 500 ms p95
targets and 100 MB has a 2 s p95 target; the 1 GB fixture has `target_ms: null`
and is a lifecycle acceptance case, not an open-time target. Publish public
documents with `benchmarks/runner/compare.py --capture FILE --output-dir DIR`.
See `docs/performance/v0.6-verification.md` for the complete baseline/candidate
cold and warm command set.
- `--samples N`, `--warmup N`, `--ui-iterations N`, `--search-iterations N`,
  `--idle-ms N`, `--settle-ms N`, `--poll-ms N`, `--timeout-ms N`.
- `--fixture PATH` for a small explicit fixture, or `--fixture-name` to pick
  `small`, `standard` or `large` from the recipe. Fixtures larger than the
  default 8 MiB read-only large-file viewer threshold (including `large`) are
  driven with bounded page scrolling for UI latency and the viewer's own
  Ctrl+F search bar, so both baseline editor builds and v0.6 viewer builds
  produce complete measurements. For the viewer path, the runner sets
  `RUSTPAD_LARGE_SEARCH_STATUS_OUT` so the viewer reports `running` before its
  "Searching…" repaint and publishes completion after the result frame is
  drawn. A cancelled, failed, unsupported, or empty search fails the sample.
  The baseline editor uses the same verified Find input and `F3` shortcut.
  Its synchronous result must expose the selected match through `PRIMARY`.
- `--build-mode baseline|release|debug` to label the binary; otherwise the mode
  is inferred from the binary path.
- `--format text|json|markdown` controls stdout only; `report.json` and
  `baseline.md` are always written to `--output-dir` (or a fresh private temp
  directory).
- `--output-dir DIR` writes the two report files into an explicit directory.

Invalid options, recipes, binaries, fixtures or fixtures with too few query
matches exit with status 2 and a concise `error:` line on stderr. A missing
window, timeout or unexpected application exit is reported as a measurement
failure instead of a partial success report. If `DISPLAY` is unset, the runner
re-executes itself under `xvfb-run -a` when available.

The registered T079 tests live in `benchmarks/runner/tests.rs` and are compiled
by `crates/app/tests/t079_benchmark.rs`; they launch the real `rustpad` binary
built by Cargo for the integration test, verify cold/warm median/p95/count
reports and exercise the CLI failure paths.
