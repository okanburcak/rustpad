# Macros

Macros are intrinsic editor functions, not extensions. A macro records a named
sequence of supported commands and replays them on the active document.

## Supported commands

Only built-in commands that can run safely on an editor snapshot may be
recorded:

- formatting: `pretty-print`, `minify`, `validate`;
- line editing: `duplicate-line`, `move-line-up`, `move-line-down`;
- multiline cleanup: `sort-lines-ascending`, `sort-lines-descending`,
  `remove-duplicate-lines`, `remove-blank-lines`.

External user commands, file operations (`save`, `save-as`, `save-all`, `open`
and similar) and other UI actions are excluded. Attempting to record an
excluded action does not add it and does not interrupt recording.

## Recording, naming and storage

- Recording starts with an explicit macro action, records supported actions,
  and stops with a name (or cancels and discards the partial recording).
- Names must be non-empty, at most 128 Unicode scalar values and contain no
  control characters.
- A macro holds at most 1,000 steps. An empty macro cannot be saved or replayed.
- A macro library holds at most 256 named macros. Saving or loading uses the
  versioned `rustpad-macros-v1` text format (macro names are hex encoded so
  spaces and non-ASCII names round-trip).
- Library files are bounded to 1 MiB and are read/written only on explicit
  save/load actions. Replay never writes files.

## Replay

Replay evaluates each run against a private scratch copy of the current
document, then commits the final result to the live document through the
revision-checked `replace` path:

- **One complete run is one Undo unit**, even when it contains several commands.
- Repetitions are bounded to 1,000 repetitions (`1..=1000`); each repetition is
  its own undo unit. Repetitions that do not change the text are counted as
  skipped.
- Replay checks the active document and refuses if the active document changed,
  if the document is read-only, or if the document is a read-only large-file
  viewer placeholder.
- Cancellation is checked between commands and repetitions. A cancelled,
  failed or stale run never touches the live document; previously completed
  repetitions remain committed and can be undone.
- A formatter command fails cleanly if no formatter exists for the document's
  language (for example `pretty-print` on plain text). A failing step leaves the
  in-progress run unapplied.
- Replay restores the selection/caret after a successful run and returns focus
  to the editor.

See [Preferences, shortcuts and toolbar](preferences.md) for keymap behavior
and [Known feature differences](differences.md) for the deliberate restriction
to supported commands.
