# Editor engine decision (T007)

## Decision

RustPad v0.1 uses **GTK4 0.9 + GtkSourceView 5 (sourceview5 0.9)**. There is
one `sourceview5::Buffer` per document, which owns the text and the only undo
history. The adapter is `rustpad_editor::SourceEngine`. Everything above the
editor crate uses the `rustpad_editor::EditorEngine` trait, so the fallback
engine below can replace it without app changes.

## Evidence from T002 (`spikes/gtk`)

The spike exercises a shared SourceBuffer with two views. Its probe asserts
grouped undo with `begin_user_action`/`end_user_action`, Unicode-scalar offset
conversion, Turkish insertion, invisible-tag folding and independent scroll
adjustments. It also prints load, RSS and input-latency figures for a 1 MiB
line and for 10 MiB and 100 MiB buffers. The spike README states that **no
runtime results were collected in this checkout**. The coordinator runs
`--probe` under Xvfb, so this decision rests on implemented checks, not
measured numbers. The large-file rows are still to be read from the probe
output. No file-size limit is claimed.

## Editor blockers and how they are resolved

| T002 finding | v0.1 requirement | Resolution |
|---|---|---|
| Independent simultaneous selections in split panes are impossible with one shared buffer | v0.1 has one view per tab and single selection | Not a blocker for v0.1. If splits are needed later, use the fallback. |
| Multi-caret typing needs a custom adapter | Not required in v0.1 | Out of scope |
| Large-buffer cost with highlighting is unmeasured | Open, edit, format | Residual risk. Read probe rows before claiming limits. |
| Formatting must be one undo unit and never mutate on failure | Required | `SourceEngine::replace` checks the revision, then does delete+insert in one user action. `run_command` calls it only for successful, non-identical output. Tests cover this for both engines. |

No open blocker prevents merging the v0.1 interfaces.

## Interface (`crates/editor/src/lib.rs`)

- `EditorEngine` provides `version`, `text`, `load` (outside undo history),
  `selection`/`select` (UTF-8 byte ranges), `replace(expected, edit)` (one undo
  unit, `StaleRevision`/`WrongDocument` checks), `undo`, `language` and
  `set_language` (manual selection, `None` = plain text), and `focus`.
- `run_command(engine, command, formatter)` takes a snapshot and runs it
  through `contracts::Snapshot::run`. It converts selection-relative
  diagnostics to document coordinates (fixture `invalid_fragment` expects
  2,12), applies at most one edit and always refocuses the editor.
- `SourceEngine` is the selected adapter. Its revision advances on every buffer
  `changed` signal, including native undo, so stale results are rejected.
  Highlighting is enabled at construction.
- `MemoryEngine` is a headless double with the same contract, for tests of
  crates above the editor only. The binary never uses it.
- `gtk_thread::run` runs GTK test work on one dedicated, initialised GTK thread
  per test binary. **All GTK tests in the workspace must use it** instead of
  calling `gtk::init` directly.

## Other shared contracts

- `rustpad-contracts`: `DocumentId::fresh`, `Version`, `Snapshot`,
  `Formatter`, `Command` + `CommandDescriptor` (actions `win.pretty-print`,
  `win.minify`, `win.validate`; accelerators Ctrl+Alt+F/M/V), `Language`
  (GtkSourceView ids `json`, `xml`, `rust`), `Diagnostic::shifted`, and
  `doubles::ScriptedFormatter`.
- `rustpad-tools`: `JsonFormatter`, `XmlFormatter` and `formatter_for(Language)`
  form the single formatter registration point. JSON minify is an interim
  validated whitespace stripper (`minify_json`) until
  `rustpad_format_json::minify::minify` exists. Then switch
  `JsonFormatter::minify` to it.
- `rustpad-storage`: `Encoding` (BOM detect/decode/encode), `LineEnding`
  (detected, never converted), `FileFormat`, `LoadedText`, `StorageError` and
  the `FileStore` trait for `files`. Editor text excludes the file BOM, which
  is kept in `FileFormat` and written back on save.
- `rustpad-app::ports`: re-exports the above plus `execute` (routes by the
  engine's language, shows a non-modal status, refocuses), `StatusSink`
  (implemented for `gtk::Label`), `RecordingStatus`, `SHELL_ACTIONS`
  (Ctrl+N/O/S, Ctrl+Shift+S) and `accelerators()`. Ctrl+A/C/V/Z remain native
  GtkTextView bindings.

## Dependency graph (acyclic)

```
contracts   document   format-json   format-xml        (no workspace deps)
tools    -> contracts, format-json, format-xml
storage  -> contracts, document
editor   -> contracts, document, tools, gtk4 =0.9.7, sourceview5 =0.9.1
app      -> contracts, document, storage, tools, editor, gtk4, sourceview5
```

Internal crates are declared once in `[workspace.dependencies]`. Versions,
edition and `publish = false` come from `[workspace.package]`. GTK crates are
pinned to the versions already in `Cargo.lock`. No toolchain pin, build script
or Cargo config is used.

## Fallback (behind `EditorEngine`, not implemented)

If independent split selections become mandatory or probe measurements are
unacceptable, implement the rope-backed engine from `spikes/gtk/README.md`:
GTK shell, DrawingArea + Pango per viewport, GtkIMContext input, one revision
and undo log per document, byte-range selections per pane. It implements
`EditorEngine` and replaces `SourceEngine` in the app's tab construction only.

## Known gaps for later tickets

- `rustpad_document::DocumentId` and `rustpad_contracts::DocumentId` are
  separate types. Tabs should hold the engine's `contracts::DocumentId` as
  the authoritative ID. Unify them once `document` may depend on `contracts`,
  which would change `Cargo.lock`.
- `sourceview5::init()` is not called. Verify style schemes load in the
  highlighting ticket.
