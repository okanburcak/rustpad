# RustPad v0.3 search integration

Start from the approved v0.2 checkout. Use the existing editor, tab host, file
store, and undo engine. Do not remove any earlier tests or change their meaning.
The shared Rust search types are in `crates/search/src/lib.rs`. Leaf tasks own
only the files assigned by the coordinator. Keep dependent features out of the
first-wave implementation. Search code should work on snapshots and remain
independent of GTK. Publish UI work on the GTK thread. Match and edit offsets
are half-open UTF-8 byte ranges.

## Shared first-wave entry points

- `literal::find_all(text: &str, query: &SearchQuery, scope: Range<usize>, cancel:
  &Cancellation) -> Result<Vec<Range<usize>>, SearchError>` returns sorted,
  non-overlapping matches within the valid scope. Put wraparound, revisions
  and tests for both directions in the literal module. Preserve dotted and
  dotless I behavior explicitly and document the chosen rules.
- `regex::find_all` uses the same arguments and returns
  `Result<Vec<CapturedMatch>, SearchError>`. Each capture range is absolute
  within the original text. Expose `regex::expand_replacement(text: &str,
  matched: &CapturedMatch, replacement: &str) -> Result<String, SearchError>`.
  Use PCRE2 with UTF-8 and Unicode properties, enforce match/depth work limits,
  and check cancellation between matches. A single pathological match must
  have a hard work bound. Advance past zero-width matches by one scalar.
- The walk module should expose a typed candidate path/options/result API.
  Do not follow symlink directories by default. Deduplicate inputs and return
  skipped-file diagnostics. Bound file sizes for binary/unsupported detection
  and check cancellation while walking. Reuse the storage encoding rules.
- The Find dialog takes a `SearchQuery` and `SearchScope` and makes requests
  through an injectable callback. The results panel accepts `SearchHit` in
  bounded batches with progress/cancellation. Each row keeps the full path or
  document version; display labels are never identifiers. GTK actions must
  be testable with fake service/activator callbacks until T049 hook-up.
- Keep the v0.2 search corpus examples in `fixtures/search/`. T042 verifies
  additional reference cases and generates large inputs only inside a temp
  directory, never in the checked-in fixtures.

## Later-wave acceptance

Work from live document/buffer versions and preserve text outside edit scopes.
Build replacement plans before writes and reject stale/closed/changed targets.
Replace All is one undo transaction per open document. Folder writes require
explicit confirmation with per-file selection, recheck file and buffer state,
preserve encoding and line endings, and include recoverable backups and accurate
per-file statuses. A cancelled search cannot contaminate the next result panel.

Register enabled ticket tests using the lowercase ticket prefix. T051 must
exercise the actual GTK shell, shortcuts, results panel, confirmations and
real storage inside a temporary folder. Use these release test names:
`t051_live_selection_and_regex`, `t051_live_open_tab_snapshots`,
`t051_live_find_in_files` and `t051_live_folder_replace_safety`. Retain the
v0.1 and v0.2 release coverage. Use version 0.3.0 for the final candidate.
