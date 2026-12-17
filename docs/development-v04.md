# RustPad v0.4 session and file integration

Carry forward all existing behavior and tests, including precise search
revisions, undo, encoding checks and folder-replacement protection. Ask the
coordinator to reconcile shared wiring in a later wave. Use exactly the live
GTK window and product storage in the release tests. Prefix each ticket's
real Cargo tests with the lower-case ticket ID.

The verified session restore from the separate v0.1 branch is provided to
the state, journal, recovery and wiring tasks as local reference files under
.rustpad-reference/. Preserve the useful behavior of its private profile,
single-writer lease, atomic writes, fallback after a partial/corrupt session,
named and untitled tabs, active tab, caret, language and preservation of both
versions on conflicts. Carry forward relevant tests. Extend it to recover
confirmed snapshots after forced termination and retain bounded history.
Record tab and view state independently of the dirty text revisions. Persist
state during editing without blocking the GTK thread. Read old session state
on upgrade. Restore clean tabs only when their files are available and keep
recovery content until the user deliberately discards it.

Preserve exact bytes when a supported file is opened and saved unchanged.
Allow explicit decode or conversion, including Windows-1254, and report
unrepresentable input with no write and no damage to undo. Distinguish watch
events from self-saves. Check the current file again before writes, including
search replacement and Save As. Enforce read-only behavior for all mutating
paths including paste and Replace All. Share one document's watcher, journal
record and undo history across split views, with independent cursor and
scrolling. Keep log following cancellable and bounded while handling rotation
and incomplete UTF sequences.

Use release version 0.4.0. Update README.md with verified features, Ubuntu
installation, controls and current limitations. Record the measured journal
interval in the release notes. T066 must run real app tests named
t066_live_crash_recovery_and_conflicts, t066_live_encoding_roundtrip and
t066_live_split_readonly_and_watchers.

## T066 verification record

The workspace version is `0.4.0`. `tests/releases/v04/mod.rs` (run through
`crates/app/tests/release_v04.rs`) uses the real launch window
(`rustpad_app::launch::main_window_at`) and product filesystem storage
(`LocalFiles`) with temporary profiles:

- `t066_live_crash_recovery_and_conflicts` spawns a real helper process that
  edits a named file and an untitled tab in live tabs, waits for both journal
  snapshots to be confirmed, flushes workspace state and is killed with
  `SIGKILL`. A second launch recovers the correct draft text, opens the
  externally changed disk copy separately, restores the clean tab, keeps the
  recovery records until a deliberate save/discard, exercises a live dirty
  conflict (single prompt, blocked Save, both versions kept) and upgrades a
  v0.1 binary `session.v0` into restored, recovered and parked tabs without
  modifying the old file.
- `t066_live_encoding_roundtrip` exercises a Turkish UTF-8 file converted and
  saved as Windows-1254, explicit reopen with Windows-1254 byte for byte, a
  representable edit and save, unrepresentable emoji save/conversion failures
  with no write and intact undo, and unchanged UTF-8 BOM + CRLF bytes.
- `t066_live_open_and_restore_windows1254` verifies strict auto-detection still
  rejects a pre-existing Windows-1254 file, explicit decoding through
  `Shell::open_path_with_encoding` opens it cleanly, the persisted `TabState`
  encoding restores both a pre-existing and a RustPad-saved Windows-1254 tab in
  a fresh launch without parking, and an edit saves byte-exact Windows-1254.
- `t066_live_split_readonly_and_watchers` exercises shared split buffer, undo
  history, journal record and watcher with independent cursors/scrolling;
  read-only guards for both panes (paste, Replace All, Save, encoding
  conversion, read-only files on disk); self-save vs external watcher events;
  clean reload and dirty conflict; Save As target recheck; and followed-log
  incomplete UTF-8, pause/resume, rotation, retention bounds and stop.
- `t066_live_session_menu_actions` checks the live GTK menu model for the
  File > Encoding, File > Read-Only Mode, View > Split and Tools > Follow Log
  entries with their real targets and dispatches encoding, split, read-only
  and follow commands from those entries.
- `t066_profile_lease_competing_processes` races eight processes for the
  profile `profile.lock` advisory lease, asserts exactly one winner, verifies
  PID recording and refusal of a second writer, kills the holder with
  `SIGKILL`, and restores the lease from a fresh process without unlinking the
  stable lock file.
- `t066_background_split_tab_keeps_own_direction_and_divider_after_restart`
  (app session unit test) splits two tabs in different directions, gives the
  non-active tab a non-default divider position, restarts from the persisted
  profile state, and verifies both tabs keep their own direction and divider,
  including after showing the restored background tab.

The measured journal interval is recorded in
[docs/release-notes-v0.4.md](release-notes-v0.4.md) as
`T066 measured journal interval: 195 ms`: the measured live
edit-to-confirmed-snapshot interval is 195 ms against the configured
`JOURNAL_DEBOUNCE` of 120 ms, while
`t066_live_crash_recovery_and_conflicts` prints the live measurement and
enforces a 2000 ms ceiling (`T066_JOURNAL_INTERVAL_LIMIT_MS`). It was measured
on Ubuntu 24.04.5 LTS in a container with Rust stable, one test thread under
headless Xvfb (`xvfb-run -a`), a temporary private profile on local storage and
no physical display attached; verification is via the workspace tests and
`scripts/ci/check.sh`.
