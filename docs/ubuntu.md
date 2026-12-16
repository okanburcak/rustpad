# Building RustPad on Ubuntu

Use Ubuntu 24.04 LTS with stable Rust and Cargo. The build container selects
the toolchain. Workspace checks also use rustfmt and Clippy.

The contracts crate uses only the Rust standard library. Install
`build-essential` for the native linker. From the repository root,
`cargo build -p rustpad-contracts` builds the library and
`cargo test -p rustpad-contracts` runs its tests without a display.
Cargo resolves dependencies across the workspace, so an offline build
needs the workspace registry index and dependency cache prepared in advance.

The desktop build also needs `pkg-config`, `libgtk-4-dev` and
`libgtksourceview-5-dev`. Keep the 0.9 Rust bindings within the GTK 4.8
and GtkSourceView 5.6 API levels. The standalone prototype in `spikes/gtk`
is excluded from the workspace.

For headless integration tests install `xvfb` and `xauth`. Run
`xvfb-run -a cargo test --workspace -- --test-threads=1` to serialize GTK
tests on a virtual display.

## T025 verification record

The Ubuntu CI runner isolates XDG settings and uses an in-memory GSettings
backend. The release probe gets a temporary home and a separate configuration
directory. Its last stdout line must be a JSON object with all ten required
boolean results. A failed measurement or initialization returns a failure exit
code. The runner rejects missing results, non-boolean values and failed checks.

The probe presents the same GTK window as desktop launch. It checks style tags
on JSON, XML and Rust tokens, switches the language of one tab, edits and
reopens Turkish text, and cancels a dirty close. It also checks selection
formatting and undo in unnamed tabs, mixed XML content, and the line and
column of an invalid selection after non-ASCII text.

The T025 workspace tests additionally exercise GTK clipboard paste and the
registered shortcuts. They answer the real close and quit dialogs and check
the bytes written on Save. For partial failure, one file becomes a directory,
another gets an external edit while its tab stays clean, and a third has a
pending edit. Save All must report the blocked file, preserve its buffer,
leave the external edit intact and write the third file. Quit uses one decision
for all modified tabs. Cancelling a filename chooser stops the remaining batch
and leaves all tabs open.

### T036 verification record

The T036 ticket connects T032 (multiple carets via `SourceCarets`) and T033
(rectangular selection via `columns` module) to the live GTK window.
Production wiring installs a per-tab `SelectionController` for existing and
newly created tabs alongside fold gutters and theme attachment. The controller
is owned by its tab so closed buffers are not retained globally.

Selection controls are documented in `docs/selection.md`: Alt+left drag for
rectangular selection, Ctrl+left click to add a caret, Ctrl+Alt+Up/Down for
carets above/below, Ctrl+Alt+R to remove, `win.clear-carets`, and
Ctrl+Alt+Shift+arrows to create/extend a rectangular selection from the
keyboard. Typing, deletion, and clipboard operations act on all live ranges in
one native buffer user action; ordinary GTK behavior and the active input
method remain untouched when no special selection is active, while Return
invokes the advertised Smart Newline edit. Fold gutters show a visible control
column and ignore clicks off a fold header or below the document; bookmark
navigation scrolls the destination line into view. Formatting uses the tab
language only as a fallback hint after text recognition, so a Rust tab can
still format a selected JSON/XML fragment.

Three release undo tests in `tests/releases/v02/mod.rs` now drive the real open
Shell window and its actions rather than standalone engines:

- **t036_rectangular_edit_undo** — creates a column block (1..4 lines, columns
  1..3) through `win.rect-select-right/down`, checks the live overlay, edits
  all four ranges, and verifies one `win.undo` restores the original.
- **t036_multiple_caret_undo** — adds live carets with `win.add-caret-below` on
  a Turkish document, types through the live controller entry point, and
  verifies one `win.undo` restores the original.
- **t036_line_move_undo** — selects a line and uses `win.move-line-up` and
  `win.undo` on the real window.

Three live-window tests were also strengthened:

- **t036_live_fold_controls** — uses the wired fold manager and `win.fold-all`,
  checks visible vs. hidden text, verifies the complete source is saved with
  `win.save`, and unfolds with `win.unfold-all`.
- **t036_live_bookmark_navigation** — toggles bookmarks and navigates through
  real window actions on two tabs, verifying tab isolation and unchanged text.
- **t036_live_theme_switch_and_preview** — creates real visible GtkSourceView
  preview widgets/buffers for Light and Dark, verifies distinct applied preview
  style schemes without changing open documents or the applied preference, and
  keeps the existing all-tab theme switching checks.

Search interface fixtures were published under `fixtures/search/` for the
upcoming T037 ticket. The workspace release version was set to `0.2.0`.

All v0.1 checks (T025 verification probe, T012 harness, T034 editing wiring,
T022 highlighting) continue to pass. The `--self-test` flag and X11 acceptance
behaviour remain available.

#### Test limits

Xvfb tests validate widget, buffer, mark, tag, style-scheme, action, and undo
behavior on the dedicated GTK thread. They do not cover physical desktop
pointer automation, compositor behavior, or native input-method preedit/commit
interaction; no physical desktop or native IME coverage is claimed from Xvfb.

### Local evidence on Ubuntu 24.04.5 LTS

- Standalone rustfmt checks passed for the workspace library roots, application
  binary and integration suites, and GTK spike entry point. Shell syntax and
  Git whitespace checks passed. The CI JSON parser accepted a complete success
  report and rejected empty, numeric and false results in isolation.
- No live desktop was attached. Xvfb failed to bind local display sockets
  and XOpenDisplay returned no display. The GTK and GtkSourceView development
  packages were unavailable through pkg-config. No release binary was present.
- Cargo checks belong to the coordinator. Compilation, Clippy, workspace and
  prototype tests, the prototype probe, the release self-test and independent
  keyboard/clipboard automation remain unverified. A physical desktop session
  and native Save As chooser interaction also remain unmeasured.
