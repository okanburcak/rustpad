# RustPad v0.6 performance fixtures (T084)

This directory stores **recipes**, not generated documents. The generator in
`generate.py` reads `recipes.json` and streams reproducible fixtures on demand
into a private staging directory. Generated files are never checked into Git.

## Recipes and sizes

`recipes.json` defines the named sizes used by the v0.6 performance methods:

| Name | Exact bytes |
| --- | ---: |
| `10MB` | 10,000,000 |
| `100MB` | 100,000,000 |
| `1GB` | 1,000,000,000 |

Every size can be combined with any recipe, or with `--recipe all` to generate
all four inputs in one directory:

- `short_lines` — `short_lines.txt`: many 64-byte lines with a deterministic
  `T084_NEEDLE` token every eighth line.
- `giant_json` — `giant_json.json`: one valid JSON line with a very large string
  payload containing repeated `T084_NEEDLE` tokens.
- `mixed_utf8` — `mixed_utf8.txt`: lines mixing 1-byte ASCII with 2-, 3- and
  4-byte UTF-8 scalars (Turkish `İstanbul`, Japanese text and emoji). It reports
  exact hits for both `T084_NEEDLE` and `İstanbul`.
- `live_grow_rotate` — `live.log` plus `live.plan.json`: a line-oriented log
  input with a deterministic event plan. `--live-step` applies the next event:
  it appends a deterministic chunk, then rotates `live.log` to `live.log.1`
  (starting a new numbered active file), then appends again. Expected active and
  rotated sizes and hit counts after each event are recorded in the plan.

An exact byte count can also be supplied (for example `--size 4096`); the T084
tests use small fixtures with that form.

## Commands

```bash
# Show recipes and the three named sizes as JSON.
python3 benchmarks/fixtures/generate.py --list

# Check exact sizes, expected hits and available space without writing.
python3 benchmarks/fixtures/generate.py --plan --recipe all --size 10MB --out /tmp/rp-10mb

# Generate a single fixture or all four into an explicit directory.
python3 benchmarks/fixtures/generate.py --recipe short_lines --size 10MB --out /tmp/rp-short
python3 benchmarks/fixtures/generate.py --recipe all --size 10MB --out /tmp/rp-10mb

# Omit --out to get a fresh private temporary directory; the path is printed as out_dir.
python3 benchmarks/fixtures/generate.py --recipe mixed_utf8 --size 100MB

# Apply the next planned growth/rotation event to a generated live fixture.
python3 benchmarks/fixtures/generate.py --live-step --out /tmp/rp-live
python3 benchmarks/fixtures/generate.py --live-step --out /tmp/rp-live --event rotate

# Remove only the files tracked by .rustpad-fixtures.json (never unrelated files).
python3 benchmarks/fixtures/generate.py --cleanup --out /tmp/rp-live
```

The command prints a JSON summary on stdout and exits nonzero with an `error:`
line on stderr when a check fails. The output summary includes exact per-file
`bytes`, `payload_bytes`, `total_bytes`, `queries` with exact `expected_hits`,
`expected_hits` for the primary query, and per-file SHA-256 digests. Generation
results also include `out_dir`, while `--plan` includes `free_bytes`,
`headroom_bytes`, `required_bytes`, `required_free_bytes` and
`space_sufficient`.

## Safety and reproducibility guarantees

- **Space check:** before creating any target output the generator checks free
  space at the destination (or its nearest existing ancestor) for the exact
  planned fixture bytes plus headroom (1%, minimum 64 KiB). The check can be
  driven deterministically with `--free-bytes N` or
  `RUSTPAD_FIXTURES_FREE_BYTES=N`; insufficient space fails before writing.
- **Exact sizes and hits:** every recipe streams a deterministic pattern and
  checks its written byte count and literal query hit counts against the recipe
  plan before publishing. Query counts are also reported independently for each
  query in `queries`.
- **Reproducibility:** no timestamps, random seeds or absolute output paths are
  stored in generated contents or metadata. Running the generator twice with the
  same recipe and size produces byte-identical fixture files, plans and
  `.rustpad-fixtures.json`.
- **Only own output is removed:** files are written in a private
  `.rustpad-fixtures-work-*` staging directory and moved into place only after
  all checks pass. On failure the staging directory and any newly created empty
  directories are removed. Existing files not owned by `.rustpad-fixtures.json`
  are refused unless `--force` is passed, and `--cleanup` deletes only paths
  listed by that manifest plus the manifest itself, leaving unrelated files and
  user-named output directories intact. Only an empty private temporary
  directory created by the generator (`rustpad-fixtures-*`) is removed.

## Tests

`benchmarks/fixtures/tests.rs` is registered as the `t084_benchmark`
integration test via `crates/app/tests/t084_benchmark.rs`. It runs this real
command on small fixtures and covers recipe sizes/categories, exact sizes and
search hit counts, byte-for-byte reproducibility, space-check failure, existing
file collision refusal, live growth/rotation steps and stale/ exhausted live
events, and cleanup that preserves unrelated files. Run with:

```bash
cargo test -p rustpad-app --test t084_benchmark -- --test-threads=1
```
