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

Useful options:

- `--mode cold|warm|both`: cold samples use a fresh profile and fresh fixture
  copy per launch and `posix_fadvise(POSIX_FADV_DONTNEED)` on the binary and
  fixture copy; warm runs one configured warmup launch and keeps page cache.
- `--samples N`, `--warmup N`, `--ui-iterations N`, `--search-iterations N`,
  `--idle-ms N`, `--settle-ms N`, `--poll-ms N`, `--timeout-ms N`.
- `--fixture PATH` for a small explicit fixture, or `--fixture-name` to pick
  `small`, `standard` or `large` from the recipe.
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
