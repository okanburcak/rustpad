# Known feature differences

This page records intentional scope, platform differences and remaining limits
so they are not mistaken for bugs or hidden features.

## Platform and packaging scope

- RustPad 1.0 targets **Ubuntu 24.04 LTS (amd64)** with GTK 4.8+ and
  GtkSourceView 5.6 APIs. It is a native GTK 4 desktop application; Windows and
  macOS builds are not part of this release.
- Headless Xvfb tests validate widgets, buffers, marks, tags, style schemes,
  actions, undo and real temporary storage on a dedicated GTK thread. They do
  **not** cover physical desktop pointer automation, compositor behavior,
  native input-method (IME) preedit/commit interaction or the native Save As
  file chooser; those still need hands-on testing on a real desktop.
- Public APT publishing is disabled until the repository opts in to signed
  publication. Local staging uses the same packaging and signing procedure with
  a staging key and dummy release inputs. The package preserves user data on
  removal and purge.

## Intrinsic defaults versus optional features

- Every default function is built in and works with no extension installed:
  files, editing, search/replace, JSON/XML formatting and tools, themes,
  preferences, shortcuts, toolbar, macros and configured user commands.
- The **extension host is optional and off by default**: no extension is
  enabled and no capability is granted until the user opts in. Extensions are
  additive, versioned, capability-gated and cannot override built-in actions,
  shortcuts, toolbar entries, formatting/tools, preferences, macros or user
  commands.
- **User commands** are opt-in configuration and launch only from an explicit
  editor action. Arguments are passed directly to the process API without a
  shell; runs are bounded by timeout and output limits and supports cancellation.
- **Macros** are built in but intentionally limited to intrinsic snapshot
  commands (formatting, line edits and line cleanup). File operations,
  external/user commands and UI actions cannot be recorded; one run is one
  Undo unit, repetitions are separate undo units, and replay is refused on
  read-only documents or when the active document changed.

## Preferences and profiles

- `settings.toml` is schema version 1. Unknown compatible fields and comments
  are preserved on deliberate save. A malformed/invalid file is left untouched
  on disk until the user deliberately saves a repair; startup never rewrites or
  deletes it. Invalid known values use documented defaults with diagnostics.
- Shortcut and toolbar base defaults remain usable on a fresh or partially
  migrated profile. Overrides cannot steal native text-view keys or reserve
  desktop chords.
- The session profile is single-writer. A second instance shows a notice and
  continues without session recording for that window.
- Large-file viewer tabs are read-only and their contents never enter the
  recovery journal. Preferences and other window-wide actions remain reachable
  while a large-file tab is active; document actions refuse the viewer's hidden
  editor placeholder.

## Editor and large-file limits

- The large-file viewer (files above the 8 MiB default threshold) has no edit,
  undo, save, Replace, split, Follow Log, formatting or mutating tool surface.
  It supports UTF-8/UTF-8-BOM only, truncates displayed lines at 32 KiB, bounds
  Copy at 8 MiB and rejects unsupported streaming-regex constructs with an
  explanation instead of rewriting them. Indexing a very large file is
  incremental; a 1 GB log is navigable and searchable but not instantaneous.
- Editable GtkTextBuffers cannot hold U+0000. Ordinary opens/reloads/reopen with
  encoding reject decoded NUL with a clear status and leave the file/tab
  intact; the read-only large-file viewer shows `␀` and copies NUL bytes
  exactly.
- Automatic encoding detection is BOM-only (defaulting to UTF-8). BOM-less
  single-byte codecs such as Windows-1254 and BOM-less UTF-16 must be opened
  explicitly with **File > Encoding > Open with Encoding**; clean tabs then
  remember that encoding on restore. Unrepresentable input is reported with
  every offending character and never writes or edits.
- If a clean tab's file crosses the viewer threshold, RustPad waits for the
  size to settle before switching to the read-only viewer. A dirty tab keeps
  its text and uses the conflict prompt; plain Save stays blocked while the
  unread large file is on disk, so use Save As or Reload from Disk as prompted.
- Find results and the results panel update on explicit search actions;
  typing refreshes in-buffer overlays but does not repopulate the results
  panel until an action runs. Search-created line bookmarks are separate from
  manual bookmarks and have no dedicated navigation shortcut.
- Folder search uses fixed walker policy (hidden files excluded, symlinked
  directories not followed, duplicate paths removed, files above 8 MiB or
  binary/invalid-encoding skipped with diagnostics); filter controls for those
  options are not in the dialog.
- Folder Replace All is a disk operation with persistent backups, not part of
  in-memory undo. Restoring backups is available through the manifest and API,
  not an in-app button yet. Dirty open buffers, hard-linked files and symlink
  targets outside the selected root are skipped/refused.
- Open-tab Replace All review selects whole tabs rather than individual matches.
- Regex matching is PCRE2 with UTF-8/Unicode properties and hard work limits;
  multi-scalar literal case folds such as `ß`/`ss` are not applied.
- Encoding, split-view, read-only, folder-workspace and log-follow commands are
  menu actions; apart from **File > Reopen Closed File** (`Ctrl+Shift+T`), they
  have no default keyboard accelerators (they can still be customized).
- SQL formatting is token-safe/conservative rather than a full dialect parser and
  rejects ambiguous dialect constructs (MySQL `#`, `DELIMITER`, psql
  meta-commands, braces). Timestamp menu actions default to UTC and auto unit
  detection; ambiguous integers open Timestamp Options instead of guessing.
  JWT inspection never verifies signatures and is always labelled
  **Unverified**; its preview clears on close. Diff work is approximate beyond
  line/cell bounds. The JSON tree has no separate expand-all control. Filter
  Log is a temporary preview whose tags never edit the source.
- Recovery content is kept until saved or deliberately discarded; there is no
  in-app browser for older bounded journal revisions or backups.
- The v0.6 startup/memory/large-file performance targets were recorded as missed
  and remain follow-up roadmap work; see [Performance limits](performance.md)
  and [docs/performance/roadmap.md](../performance/roadmap.md).
