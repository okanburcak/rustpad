# RustPad 0.5.0 release notes

## 0.5.1 patch

Follow diff source links after GTK finishes switching tabs. A revision change
before the selection is applied cancels the jump. The GTK test suite covers
the cross-tab selection and a revision change during the jump.

On X11, editor tools keep their replacement text selected and available for
middle-click paste. Encoding and decoding still apply as separate undo steps.

RustPad 0.5.0 is the developer-tools release. It keeps all v0.1–v0.4 behaviour
and tests and wires the shipped developer tools into the real GTK **Tools**
menu with unique, non-shadowing shortcuts.

## Shipped tools

- **SQL:** Format SQL, Minify SQL and Validate SQL preserve comments, quoted
  strings/identifiers, dollar-quoted bodies, placeholders, operators and BOMs.
  Parsing is bounded to 4 MiB and reports whole-document diagnostics without
  editing rejected input.
- **Lines:** stable ascending/descending sort, duplicate removal and empty /
  whitespace-only line removal. Selections expand to whole touched lines;
  untouched prefix/suffix bytes, mixed line endings, final-newline state and a
  leading BOM stay in place.
- **Base64:** canonical padded standard Base64 encode/decode. Invalid syntax,
  binary control bytes and non-UTF-8 decoded data are distinct errors and never
  inserted lossily.
- **URL:** strict RFC 3986 component and form encode/decode. Component mode
  encodes space as `%20` and plus as `%2B`; form mode uses `+` for space and
  `%2B` for plus, keeping literal plus, encoded plus and space distinct.
- **Timestamps:** Unix epoch ↔ RFC 3339 with seconds/millisecond precision,
  UTC conversion, explicit ambiguity/missing-offset diagnostics and bounded
  64-byte input. The visible **Tools > Timestamp Options…** window exposes
  direction, automatic/seconds/milliseconds unit choices and UTC or fixed
  `±HH:MM` offset controls parsed by `UtcOffset::parse`; an ambiguous
  `AmbiguousUnit` reports both renderings and opens these controls rather than
  guessing, invalid offsets never edit, and each conversion is one Undo.
- **UUID v4:** generated with the `uuid` crate's system randomness. Inserting a
  batch is one revision-guarded edit and one Undo; copy-only works on read-only
  documents and never edits.
- **JSON tree:** read-only UTF-8 snapshot preview with duplicate keys numbered
  by occurrence, source locations, per-row expand/collapse toggles driven by
  `JsonTreeModel::toggle` and `Row::expandable`, and revision-checked click
  navigation. Stale trees refresh or report invalid JSON without selecting a
  wrong range.
- **Diff:** one immutable `rustpad_tools::diff::Diff` change model backs both
  Compare Tabs and the conflict "Compare" / Tools > Compare with External
  Change action. The real preview window has Previous/Next change controls and
  per-side source links built from the model's existing line ranges; source
  jumps select only a live tab whose revision still matches, and reject closed
  or edited tabs. Diff work is bounded by line/cell limits and supports a
  shared cancellation token.
- **Log filtering:** temporary numbered preview with literal or PCRE2
  include/exclude patterns using the existing regex work limits and
  cancellation. Reachable from **Tools > Filter Log…** and **Tools > Follow
  Log > Filter Log…**; matched ranges from `FilteredLog::numbered_highlights`
  are checked-converted from UTF-8 bytes to character offsets and painted as
  real GTK text tags. Filtering never edits the followed source and invalid
  patterns keep the previous result and tags.
- **JWT inspection:** entirely local and read-only, always labelled
  **Unverified — decoded locally; signature not checked**. Token and decoded
  contents are not put in logs, telemetry, document edits, navigation history,
  session state or files. The generic read-only preview reads its text from the
  actual preview buffer, clears that buffer when closed, and reopens fresh; a
  synthetic GTK regression covers closing and reopening it.
- **Checksums:** SHA-256 and CRC-32 with published FIPS/standard test vectors.
  Results clearly label **Editor text (UTF-8 bytes)** (selection or whole
  document, exact CR/LF bytes) versus **Raw file bytes** (streamed read-only
  from disk on a worker thread, never synchronously on the GTK thread).
  Completion is tied to the requested document and path: a result is discarded
  if that tab closed or moved to another path. Digests can be copied; nothing
  writes files.

## Menus, shortcuts and safety

- The original v0.1 actions (**Format JSON/XML** `Ctrl+Alt+F`, **Minify**
  `Ctrl+Alt+M`, **Validate** `Ctrl+Alt+V`) remain first in the Tools menu and
  keep their names and shortcuts.
- `win.sql-format` `Ctrl+Alt+S`, `win.sql-minify` `Ctrl+Alt+Shift+S`,
  `win.base64-encode` `Ctrl+Alt+E`, `win.base64-decode` `Ctrl+Alt+Shift+E`,
  `win.url-encode-component` `Ctrl+Alt+U`, `win.url-encode-form` `Ctrl+Alt+Y`,
  `win.url-decode-component` `Ctrl+Alt+Shift+U`, `win.url-decode-form`
  `Ctrl+Alt+Shift+Y`, `win.timestamp-epoch-to-timestamp` `Ctrl+Alt+T`,
  `win.timestamp-timestamp-to-epoch` `Ctrl+Alt+Shift+T`, `win.uuid-insert`
  `Ctrl+Alt+G`, `win.uuid-copy` `Ctrl+Alt+Shift+G`, checksum actions
  `Ctrl+Alt+K/J` (+Shift variants), `win.jwt-inspect` `Ctrl+Alt+I`,
  `win.json-tree` `Ctrl+Alt+P`, `win.diff-tabs` `Ctrl+Alt+D`,
  `win.compare-external` `Ctrl+Alt+Shift+D`, `win.filter-log` `Ctrl+Alt+L`,
  and line sort `Ctrl+Alt+A` (+Shift for descending). `win.timestamp-options`
  opens the visible timestamp controls from the Tools menu without a shortcut.
  Registry and GTK shortcut triggers are checked for duplicates; native
  `Ctrl+Z/A/C/X/V` remain native.
- Parameterized actions are available from **Tools > Tool Options**:
  `win.url-encode`/`win.url-decode` with `component`/`form`,
  `win.checksum` with `text-sha256`/`file-crc32`/etc.,
  `win.timestamp-convert` with explicit unit/direction tokens plus fixed-offset
  forms such as `epoch:seconds:+03:00` and `timestamp:auto:-05:30`, and
  `win.uuid-batch` with `insert`/`copy`, count, format and separator.
- Every mutating tool refuses read-only and followed documents without changing
  text, revision, undo history or disk. Validation, JSON tree, diff, log
  filter, checksums, UUID copy and JWT inspection remain available. Approved
  edits are one native editor action with one Undo; focus returns to the editor
  after every action. Default syntax highlighting, language selection and
  JSON/XML formatting behaviour are unchanged.

## Verification

The v0.5 live release suite in `tests/releases/v05/mod.rs` (also compiled into
the library test target and run through `crates/app/tests/release_v05.rs`)
exercises every tool offline on synthetic data with the real GTK window:

- `t078_live_source_previews`
- `t078_live_reversible_text_tools`
- `t078_live_local_token_and_checksum_tools`
- `t078_live_tools_menu_and_permissions`
- `t078_live_json_tree_expands_nested_nodes`
- `t078_live_diff_navigation_links_source`
- `t078_live_diff_keeps_large_previews_bounded`
- `t078_live_log_filter_highlights_matches`
- `t078_live_timestamp_offset_and_units`
- `t078_live_output_preview_clears_on_close`

Earlier v0.1–v0.4 suites remain enabled. The full checks are run by the
coordinator through `scripts/ci/check.sh` under Xvfb; no physical desktop
session or compositor pointer/IME automation is claimed from headless tests.
