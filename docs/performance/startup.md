# RustPad v0.6 startup latency (T085)

This document profiles the Ubuntu launch path, describes the deferred startup
implementation in `crates/app/src/startup/`, and defines the cold/warm
comparison against the proposed **500 ms cold-launch target**
(`COLD_LAUNCH_TARGET_MS = 500`, process spawn to first editable frame).

## Verified v0.5.1 baseline

Ten cold launches on Ubuntu 24.04.5 LTS under Xvfb with the 1 MiB standard
fixture produced a median first painted frame of 1,578 ms and p95 of 3,793 ms.
First input had a median of 2,111 ms and p95 of 4,338 ms. Cold p95 idle RSS was
135,044 KiB. The comparison uses the verified v0.5.1 executable
`0e7c7b2e483b0626ecf63dab150309976f2e8dc6a8bd958e656555f7f0db1549`.
Record the v0.6 results with the same method in the release evidence.

## Launch path profile (before and after)

The real entry point is `crates/app/src/main.rs` ->
`launch::build_application().run()` -> GTK `activate`/`open` ->
`launch::open_files` -> `launch::main_window_at` -> `Shell::new` + recents +
`wiring::core::install_wiring` + `wiring::session::install_session` -> open
startup paths via `open_into` -> `shell.present()`.

| Phase | Before T085 (all synchronous before `present`) | After T085 |
| --- | --- | --- |
| Shell construction | `Shell::new`: CSS, action group, shortcuts, menus, toolbar, tab host, one untitled tab | Same (required for first editable frame) |
| First-use syntax | Deferred until after all core wiring | Installed immediately: `win.set-language` state/action, language menu, `win.syntax-highlighting` action/menu item/`Ctrl+Alt+H`, tab-switch language/syntax sync |
| Formatter commands | Available through shell registry/default handlers | Kept available immediately (`pretty-print`, `minify`, `validate` use `Shell::new` handlers and `ports::execute_in_tab`) |
| Recent files | Synchronously loads bounded `recent-files` list (no file stats) | Same small list loaded before first frame; no listed path is stat-checked |
| Startup paths | Opened after full wiring/session restore, before `present` | Opened before `present` with `launch::open_into`; path is visible and active on the first frame |
| Core wiring (editing/selection controllers, theme controller, search dialog/results panel, workspace panel, file modes/watchers, developer tools) | Built synchronously before `present` | Deferred to an idle-priority callback after the first frame |
| Session profile open (lease, `fsync` lock, state store, journal writer threads) | Synchronously before `present` | Deferred to a second idle stage after wiring |
| Session restore / recovery drafts / watchers / session listeners | Synchronously before `present` | Deferred to a third idle stage; startup paths are reconciled afterwards |

The deferred stages use `glib::idle_add_local_once`, whose priority is lower
than GTK redraw priority, and stop cleanly if the window/shell is destroyed
before they run. Each stage records a mark in `StartupProfile`.

### Ordering and correctness constraints preserved

- **Syntax and formatter on first use.** Startup and deferred core wiring share the
  same language and syntax action registration. Formatter commands use the
  handlers installed by `Shell::new` and work before deferred wiring.
- **Opening a path on startup still works.** Startup files are opened before
  `present` in the same order as before (reusing a pristine untitled tab), with
  the same error reporting for missing paths and remote URIs.
- **Session state loads incrementally after the first frame.** A profile
  open/restore problem (held lease, damaged snapshot, missing restored file) is
  reported as a status notice without closing startup files or losing unsaved
  edits.
- **Startup paths versus restored session tabs.** Deferred restore can see a
  file that was already opened at startup. After restore:
  - a clean startup tab yields to the restored tab for the same canonical path
    (preserving the saved view/language/bookmarks);
  - a tab with user edits or recovery content is kept, and a clean restored
    duplicate is closed before the session listeners are attached, so the
    closed duplicate is not journaled or recorded as user-closed;
  - the tab that was active before restore is kept active when it still exists;
  - restored tabs keep their saved session keys, and any colliding pre-existing
    tab is moved to a fresh key before draft ids/listeners/state are attached.
- **Failure and retry paths.** A missing startup path reports an error while
  other startup paths and session tabs still open. A locked/unusable profile
  disables session recording with a visible notice, keeps startup files open,
  and still installs the close hooks/save prompts. Closing the window before
  deferred stages run cancels them without touching GTK objects.

## In-process startup profile

`startup::StartupProfile` records named marks with:

- `name`: stable phase name;
- `elapsed_ms`: milliseconds since the startup profile was created;
- `delta_ms`: milliseconds since the previous mark;
- `process_ms`: milliseconds since process creation on Linux
  (`/proc/self/stat` field 22 at 100 Hz plus `/proc/uptime`), or `null` when
  unavailable.

Typical marks are `start_window`, `shell_ready`, `recents_ready`,
`first_frame_ready`, `first_frame` (first deferred idle, after the first frame
opportunity), `wiring_ready`, `session_open_start`, `session_opened`,
`session_restore_start`, `session_restored`, and `complete` (plus `cancelled`
if the window closes early). `files_opened` and `presented` are recorded by
`startup::open_files_window`. The JSON includes `target_ms: 500` and
`meets_target` based on the `first_frame` mark's `process_ms` when available.

Enable it without changing the build:

```bash
# One JSON line on stderr:
RUSTPAD_STARTUP_PROFILE=1 ./target/release/rustpad /path/to/fixture.txt 2>startup-profile.log

# Or write JSON to a private file:
RUSTPAD_STARTUP_PROFILE_OUT="$PRIVATE_DIR/startup.json" \
  ./target/release/rustpad /path/to/fixture.txt
```

Run each launch with a fresh private `HOME`/`XDG_STATE_HOME` profile so session
restore has a deterministic state. Cold samples should evict the binary and
fixture with `posix_fadvise(POSIX_FADV_DONTNEED)` as the T079 runner does;
warm samples keep the page cache and still use a fresh profile per launch.

## Acceptance measurement: cold launch versus 500 ms

Use the infrastructure from `docs/performance/baseline.md` so host, display,
cache state and statistics match the baseline:

```bash
# Release build (coordinator runs Cargo):
#   cargo build --release -p rustpad-app --bin rustpad

# Cold and warm runs with the versioned recipe, on the same host:
python3 benchmarks/runner/run.py \
  --binary target/release/rustpad \
  --build-mode release \
  --fixture-name standard \
  --mode cold \
  --format markdown \
  --output-dir "$PRIVATE_DIR/cold-release"

python3 benchmarks/runner/run.py \
  --binary target/release/rustpad \
  --build-mode release \
  --fixture-name standard \
  --mode warm \
  --format markdown \
  --output-dir "$PRIVATE_DIR/warm-release"

# Baseline binary built from the same checkout before T085, with identical
# recipe/fixture on the same host:
python3 benchmarks/runner/run.py \
  --binary target/release/rustpad-baseline \
  --build-mode baseline \
  --fixture-name standard \
  --mode cold \
  --format markdown \
  --output-dir "$PRIVATE_DIR/cold-baseline"
```

`time_to_first_editable_frame_ms` (cold, p95) is the primary comparison for the
proposed 500 ms target; `launch_to_first_input_ms` (cold/warm p95), idle/peak
RSS and the raw `samples` arrays are recorded alongside it. The runner recipe's
older 2000/1500 ms targets remain in the recipe file; T085 reports the proposed
500 ms comparison explicitly rather than rewriting the baseline recipe here.
If p95 exceeds 500 ms, record the miss and attach the phase profile from the
same binary/launch to identify the dominant deferred or first-frame phase.

### Recorded startup samples

Coordinator fills this table from `report.json`/`baseline.md` emitted on the
Ubuntu host. Do not fill in estimates.

| Build | Mode | Fixture | Binary SHA-256 | Samples | `time_to_first_editable_frame_ms` p50 / p95 / max | `launch_to_first_input_ms` p50 / p95 / max | 500 ms target result | Host / display / cache note |
| --- | --- | --- | --- | ---: | --- | --- | --- | --- |
| baseline | cold | `standard` | TBD by coordinator | | | | pending capture | |
| T085 release | cold | `standard` | TBD by coordinator | | | | pending capture | |
| baseline | warm | `standard` | TBD by coordinator | | | | pending capture | |
| T085 release | warm | `standard` | TBD by coordinator | | | | pending capture | |

### Recorded in-process phase profiles

Capture at least one cold profile and one warm profile per build with
`RUSTPAD_STARTUP_PROFILE_OUT` (same fixture and private-profile setup):

| Build | Mode | `shell_ready` ms | `first_frame_ready` ms | `first_frame` process ms | `wiring_ready` ms | `session_opened` ms | `session_restored` ms | `complete` ms |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| baseline | cold | TBD by coordinator | TBD | TBD | TBD | TBD | TBD | TBD |
| T085 release | cold | TBD by coordinator | TBD | TBD | TBD | TBD | TBD | TBD |
| T085 release | warm | TBD by coordinator | TBD | TBD | TBD | TBD | TBD | TBD |

### Opening a path on startup verification

The acceptance run also launches with an explicit path (`/path/to/fixture.txt`)
and checks that after deferred stages complete:

1. the path's tab exists and is active (not replaced by a restored session tab);
2. its decoded text, encoding/EOL and language match a normal open;
3. a missing startup path reports an error while any valid startup path and
   restored tabs remain open;
4. syntax and formatter commands work immediately, before the first deferred
   idle runs.

These checks are automated by the registered tests below.

## Registered tests

All tests live in `crates/app/src/startup/mod.rs` and are named with the
lower-case `t085_` ticket prefix:

- `t085_startup_defers_wiring_and_session_after_first_frame` — real GTK shell
  and window: heavy wiring/session are absent before idle; startup path opens
  and stays active after deferred wiring, profile open and session restore;
  restored tabs appear; syntax/formatting work before and after deferred wiring.
- `t085_startup_formatter_and_syntax_work_before_deferred_stage` — exercises
  the real formatter dispatch and syntax toggle before the deferred stage runs,
  then verifies idempotent behavior after wiring is installed.
- `t085_startup_path_deduplicates_with_restored_session_and_keeps_edits` —
  regression test for deferred restore duplicating a startup path: an edited
  startup tab is kept, a clean restored duplicate is closed, active tab and
  persisted state are corrected.
- `t085_startup_clean_path_keeps_restored_tab_and_active` — a clean startup
  path yields to the restored session tab while remaining active and unique.
- `t085_startup_missing_path_reports_error_and_still_restores` — startup open
  failure remains visible and valid startup/restored files still open.
- `t085_startup_locked_profile_reports_notice_and_keeps_startup_file` — held
  profile lease failure path keeps session disabled with a visible notice,
  installs listeners and leaves the startup file usable.
- `t085_startup_window_closed_before_deferred_stages_cancels_cleanly` — window
  destruction before idle cancels stages and records cancellation without GTK
  after destroy.
- `t085_startup_profile_records_phases_and_target_shape` — phase ordering,
  delta sanity, JSON shape, 500 ms target field and target comparison.

## Integration note and handoff risk

This worker could not edit `crates/app/src/launch/mod.rs`. To activate the
deferred path in the binary, the coordinator/T091 must delegate the launch
entry point to this module, for example:

```rust
// crates/app/src/launch/mod.rs
pub fn main_window_at(window: &gtk::Window, session_root: Option<&Path>) -> Rc<Shell> {
    crate::startup::main_window_at(window, session_root)
}
```

or replace `launch::open_files`'s window creation/present sequence with
`crate::startup::open_files_window(app, files, session_root)`. Until that
delegation is applied, the binary still uses the synchronous pre-T085 path
even though the startup module and its tests are present. Existing tests that
call `launch::main_window_at` and pump the GTK context remain compatible with
the deferred stages because the stages run at idle priority and complete in
the existing pump loops.
