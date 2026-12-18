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

For headless integration tests install `xvfb`, `xauth` and `libxtst6` (the
XTest library used by the performance input path). Run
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

### T051 verification record

The workspace release version is `0.3.0`. The default GTK shell's folder
replacement confirmation now runs the real T048
`rustpad_search::replace_files::apply_approved` implementation through the
preview's canonical root and device/inode identities, each file's descriptor
identity and content fingerprint, and a live `BufferStates` view of the open
tabs (dirty buffers and changed clean revisions are skipped by T048 itself).
Backups use a private persistent state directory
(`$XDG_STATE_HOME/rustpad/replace-backups` or
`$HOME/.local/state/rustpad/replace-backups`, mode `0700`; empty or relative
`XDG_STATE_HOME`/`HOME` values are ignored), the status line and
`last_backup_dir()` report the per-run backup directory, and the old
temporary-directory `BackupWriter` is test-only. If that private directory
cannot be prepared (for example it is a symlink or not writable), no file is
written and every selected file is reported as failed with the reason.

Open-tab Replace All now builds the T044 `preview_replacements` model and shows
a per-tab confirmation. Cancelling leaves all buffers untouched; confirming
passes only checked tabs as `TabApproval`s to T044 `apply_approved`, so each
modified tab is one independent undo step and unselected tabs are not edited.

The v0.3 release suite in `tests/releases/v03/mod.rs` drives the real shell,
its shortcut controller, the Find dialog, results panel, confirmation windows
and real temporary-folder storage in five tests:
`t051_live_selection_and_regex`, `t051_live_open_tab_snapshots`,
`t051_live_open_tab_replacement_preview`, `t051_live_find_in_files` and
`t051_live_folder_replace_safety`. They cover modified buffers, nested folders,
regex preview/cancel/selected-file application, CRLF and BOM preservation,
stale disk and dirty-tab skips, private backup creation, summary totals,
manifest loading and restoration of original bytes. The private backup root
rejects symbolic links (both the root itself and any existing ancestor) before
creating directories or changing permissions, so backups cannot escape the
state directory. Earlier v0.1 and v0.2
release suites and the T050 reference corpus tests remain enabled. README.md
documents the v0.3.0 features, stable Rust bootstrap when `cargo` is missing,
icon/menu installation from `resources/desktop/`, the registered search
shortcuts and the current limitations. Compilation and test execution are run
by the coordinator; no physical desktop coverage is added.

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

### T066 verification record

The workspace release version is `0.4.0`. The v0.4 release suite in
`tests/releases/v04/mod.rs` drives the real launch window, the real GTK
command/find/dialog widgets, product `LocalFiles` storage and temporary private
profiles:

- `t066_live_crash_recovery_and_conflicts` kills a live child process with
  dirty named and untitled tabs after confirmed journal snapshots, restarts
  with an externally changed file and verifies both recovered and disk versions,
  exercises a live dirty conflict and deliberate recovery release, and upgrades
  a v0.1 `session.v0` file (importing its draft and parking a missing clean
  tab). It measures the edit-to-confirmed journal interval and enforces a
  2000 ms ceiling; the configured journal debounce is 120 ms, the measured
  live interval was 195 ms on Ubuntu 24.04.5 LTS under headless Xvfb, and the
  release notes ([docs/release-notes-v0.4.md](release-notes-v0.4.md)) record
  the value and environment.
- `t066_live_encoding_roundtrip` verifies byte-exact Turkish Windows-1254
  conversion/save/reopen, unrepresentable-input safety with no write and intact
  undo, and byte-identical UTF-8 BOM/CRLF round trips.
- `t066_live_open_and_restore_windows1254` verifies explicit decoding of a
  pre-existing Windows-1254 file and clean restore of both pre-existing and
  RustPad-saved Windows-1254 tabs in a fresh launch, followed by a byte-exact
  edit/save.
- `t066_live_split_readonly_and_watchers` verifies shared split buffer, undo,
  journal record and watcher with independent cursor/scrolling, read-only
  enforcement across mutating paths, self-save vs external watcher handling,
  Save As recheck and live log following (incomplete UTF-8, pause/resume,
  rotation, bounds and stop).

README.md documents the v0.4.0 features, Ubuntu build/install steps, action
controls and current limitations. The full checks are run by the coordinator
through `scripts/ci/check.sh`; no physical desktop coverage is claimed.

### T078 verification record

The workspace release version is `0.5.0`. The v0.5 live suite in
`tests/releases/v05/mod.rs` drives the real GTK window and Tools menu entries
with synthetic offline data:

- `t078_live_source_previews` exercises the JSON tree with duplicate keys and
  click navigation, stale/invalid safety, tab diff, the external-change
  comparison action and conflict dialog (shared immutable diff model), and log
  filtering from Follow Log.
- `t078_live_reversible_text_tools` exercises SQL, lines, Base64, URL,
  timestamp and UUID tools including selection scope, strict error handling,
  focus and one Undo per edit.
- `t078_live_local_token_and_checksum_tools` verifies local unverified JWT
  inspection with no text/profile/disk leakage, published SHA-256 and CRC-32
  vectors, selection scope and raw-file-bytes versus editor-text labels.
- `t078_live_tools_menu_and_permissions` verifies real menu reachability
  (including parameterized options), unique shortcuts with v0.1/native bindings
  intact, unchanged default highlighting/formatting, read-only availability
  versus mutating refusals, focus and no unexpected document writes.
- `t078_live_json_tree_expands_nested_nodes` drives nested expand/collapse
  toggles and exact source selection through the revision-checked tree model.
- `t078_live_diff_navigation_links_source` drives Previous/Next change
  controls and left/right source links, rejecting stale revisions and closed
  tabs without changing the source.
- `t078_live_log_filter_highlights_matches` checks real GTK match tags mapped
  from numbered highlights, invalid-regex preservation, clearing and unchanged
  source.
- `t078_live_timestamp_offset_and_units` uses the visible unit and fixed UTC
  offset controls, rejects invalid offsets and ambiguity without guessing, and
  verifies one-step Undo.
- `t078_live_output_preview_clears_on_close` verifies the generic read-only
  preview clears its buffer on close and reopens with fresh content.

See [release-notes-v0.5.md](release-notes-v0.5.md). Compilation and test
execution remain with the coordinator; no physical desktop is attached.

### T091 verification record

The workspace release version is `0.6.0`. T091 wires the T085 deferred startup
and T088 performance policy into the real launch, File > Open, file-drop,
recent-file and folder-panel entry points before a complete file read, routes
large files to the T089 bounded read-only viewer and T090 cancellable streaming
search, and routes Copy/Find/Next/Previous/Go to Line through the active
viewer. Large files remain in the workspace/session state without journaling
their contents, and small files keep the ordinary editable path and restored
rendering budgets.

The v0.6 live suite in `tests/releases/v06/mod.rs` (also compiled into the
library test target through `crates/app/src/lib.rs` and
`crates/app/tests/release_v06.rs`) registers
`t091_live_async_open_cancellation`,
`t091_live_large_view_navigation_and_copy`,
`t091_live_large_search_jump_and_cancellation` and
`t091_live_edit_budgets_restore_small_file`; the session suite also registers
`t091_large_recovered_disk_copy_failure_is_parked_and_saved` and the benchmark
suite registers `t091_compare_formats_capture_with_documented_targets_and_no_private_data`
for the generated comparison/sample files. The method, fixture definitions,
proposed 500 ms cold-startup / 80 MB idle-RSS / 10 MB 500 ms / 100 MB 2 s
targets, baseline evidence, and the coordinator capture tables (with explicit
miss and agreed-exception rows) are in
[docs/performance/v0.6-verification.md](performance/v0.6-verification.md).
Cargo checks, release builds and Xvfb/Ubuntu measurements remain with the
coordinator in this worktree; no physical desktop is attached.
