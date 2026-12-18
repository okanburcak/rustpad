# Architecture and invariants

The workspace is pinned in `Cargo.toml` and `Cargo.lock` with an acyclic crate
graph (see [docs/engine.md](../engine.md)):

| Crate | Responsibility |
| --- | --- |
| `rustpad-contracts` | Shared document/revision/command/formatter contracts, zero I/O, standard library only |
| `rustpad-document` | Document identity, revision and undo/cache state, read-only permissions |
| `rustpad-format-json`, `rustpad-format-xml` | Standalone pretty-print/minify/validate with positioned diagnostics |
| `rustpad-tools` | Formatter adapters (`JsonFormatter`, `XmlFormatter`, `formatter_for`), SQL/lines/Base64/URL/timestamp/UUID/JSON tree/diff/log filter/JWT/checksum tools, and `user_commands` |
| `rustpad-storage` | File loading/saving, BOM/encoding/line-ending preservation, codecs, bounded windows, line index and asynchronous open |
| `rustpad-editor` | `EditorEngine` trait, GtkSourceView `SourceEngine`, selections/multi-caret, folding, macros, follow-log, rendering budgets and large-file viewer |
| `rustpad-search` | Literal/PCRE2 search, scope and open-tab search, folder walk/backup/replace, cancellable large-file streaming search |
| `rustpad-session` | Versioned workspace state, crash-safe draft journal, recovery join/offer and single-writer profile helpers |
| `rustpad-settings` | Versioned TOML preferences: default template, tolerant parse/migration, unknown-field-preserving atomic save |
| `rustpad-extensions` | Optional extension API: protocol versions, manifests, capabilities, snapshots/edits, host enforcement and built-in boundary |
| `rustpad-app` | GTK shell, command registry, keymap/shortcut model, theme editor, wiring, preferences and release entry points |

The GTK shell lives in `crates/app/src/shell/`; `CommandRegistry` is the single
source of action names, labels, menu slots, toolbar entries and default
accelerators. Menus, toolbar buttons and shortcuts dispatch the same
`win.<action>` handler. Native text-view keys (`Ctrl+Z`, `Ctrl+X/C/V/A`,
`Return`) stay owned by GtkTextView and are never registered by the shell.

## Data invariants

- Ranges are zero-based half-open UTF-8 byte ranges on scalar boundaries;
  validation diagnostics are one-based line/column in document coordinates.
- One GtkSourceBuffer and one native undo history exist per document. Every
  approved edit goes through the revision-checked replace path as one undo
  action; validation/failure never edits.
- Storage preserves BOMs, line endings and exact bytes unless the user
  explicitly converts them. Encoding decoding/encoding is strict and never
  inserts U+FFFD; single-byte encoding reports every unrepresentable character
  and writes nothing.
- Dirty text is stored in the private journal (`$XDG_STATE_HOME/rustpad` or
  `~/.local/state/rustpad`), separate from workspace tab/view state. Saved or
  explicitly discarded drafts are the only ones removed; damaged records are
  quarantined, never silently deleted.
- Read-only documents and the large-file viewer refuse mutation; the viewer's
  hidden editor placeholder must never be used by document actions. Window-wide
  actions (preferences, extensions, theme, open, quit) remain reachable.
- Large files above the threshold never enter an editable GTK buffer or the
  journal; all offsets and copy operations use original file bytes.

## v1.0 feature modules

- **Preferences (`crates/settings`)**: schema version 1 with `[editor]`,
  `[appearance]`, `[tools]`, `[keyboard.shortcuts]` and `[performance]`.
  Loading never writes. Invalid files remain byte-for-byte on disk until an
  explicit save; valid files preserve compatible unknown fields and comments.
  Default JSON/XML formatters are enabled; base shortcuts and toolbar fall back
  to defaults on fresh/partial profiles.
- **Shortcuts and toolbar (`crates/app/src/keymap`, `crates/settings`)**:
  inspectable actions from the registry, rebind/clear/reset with conflict and
  desktop-reservation checks, reversible previews, and default toolbar actions
  `new-tab`, `open`, `save`, `undo`, `redo`, `pretty-print`, `validate`.
- **Macros (`crates/editor/src/macros`)**: named sequences of supported
  intrinsic commands. Replay evaluates on a scratch document and commits one
  edit per run (one Undo), checks the active document and read-only state,
  observes cancellation, and caps steps/repetitions/name/library/file size.
- **User commands (`crates/tools/src/user_commands`)**: explicit-action only;
  argv array passed directly to `std::process::Command`, no shell;
  `{file}`/`{dir}` expansion inside one argument; bounded stdout/stderr,
  runtime timeout and cancellation with process-group termination; revision-
  guarded output edit only from successful complete stdout.
- **Extensions (`crates/extensions`)**: protocol `1.0`, opt-in host config with
  no defaults, explicit capability grants, manifest validation and reserved
  built-in names, document snapshots with revision checks, worker-thread
  invocation with 2 s default / 30 s max timeout and 64 KiB output bound.
  `BUILTIN_FEATURES` enumerates functions extensions can never replace.
- **Themes (`crates/app/src/theme_editor`)**: versioned custom theme TOML
  schema with validated light/dark base palettes and color fields.

## Test registration map

The coordinator preregisters focused test paths before dispatch:

- `crates/app/tests/t101_guides.rs` includes `docs/user/tests.rs` (documentation
  coverage, link/path/command checks, formatter/optional-feature and recovery
  invariants).
- `crates/app/tests/t100_package.rs` includes `packaging/deb/tests.rs` (package
  build/publisher checks).
- `crates/app/tests/t102_regression_matrix.rs` includes
  `tests/release_matrix/mod.rs`.

Unit tests live beside their modules (`#[cfg(test)] mod tests`), and live GTK
release suites live under `tests/releases/v02..v06` and `tests/releases/v10`
as they are integrated. Keep every earlier test enabled and use the lower-case
ticket id prefix.
