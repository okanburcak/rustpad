# RustPad 0.4.0 release notes

RustPad 0.4.0 is the session and file integration release. It keeps the
v0.1-v0.3 editor, search, formatting, highlighting, selection and safe folder
replacement behaviour and adds verified recovery, encoding, watcher, split and
read-only scenarios.

## Highlights

- **Private session profile.** `$XDG_STATE_HOME/rustpad` (or
  `$HOME/.local/state/rustpad`) stores the workspace state and crash-safe draft
  journal with a single-writer lease, private permissions and atomic writes.
  A second instance is told that session recording is disabled instead of
  writing into the same profile.
- **Crash recovery.** Confirmed journal snapshots survive forced termination
  (`SIGKILL`) and failed writes. Damaged or partial records are quarantined and
  recovery falls back to the newest valid revision. History is bounded by
  revision count and bytes; saved revisions move into bounded backups.
- **Tab and view state.** Tabs, order, active tab, caret/selection, scrolling,
  language choice, manual bookmarks and each tab's own split direction, divider
  position and pane views are recorded independently of dirty text revisions, so
  background split tabs restore with their own layout after restart. Clean tabs
  restore only when their files are available; unavailable clean tabs are parked
  and remembered.
- **Old session upgrade.** `session.v0`/`session.v1` sessions from v0.1 are read
  without modifying or deleting them. Legacy drafts are imported into the new
  journal, and legacy cursor/language choices are preserved.
- **Confirmed conflicts.** If a dirty file changed externally, the current disk
  copy opens clean and the recovered local text opens as a separate recovered
  tab, so neither version is overwritten. Recovery content stays in the journal
  until the document is saved or deliberately discarded.
- **Exact bytes and explicit encodings.** Supported files opened and saved
  unchanged preserve their exact bytes. Open with encoding decodes an unopened
  file with an explicitly chosen codec, Reopen with encoding reloads the
  current file, and Save with encoding converts on the next save. The codecs
  cover UTF-8 (with/without BOM), UTF-16 LE/BE (with/without BOM), Windows-1254
  (Turkish), Windows-1252, ISO-8859-9 and ISO-8859-1. Clean tabs record their
  encoding in the workspace state so a later launch restores Windows-1254 and
  other single-byte or BOM-less files with the same codec. BOM and line ending
  controls are explicit. Unrepresentable input (for example an emoji under
  Windows-1254) is reported with no write, no buffer edit and intact undo
  history.
- **Watchers and conflicts.** One polling watcher per document distinguishes
  editor self-saves from external changes. Clean files reload or follow a
  rename; dirty files, deletions and unreadable updates open one conflict
  prompt per document and keep both versions. Save, Save As and replacement
  writes recheck the current file before committing. Save As records an
  existing target by its exact bytes, so a confirmed overwrite of a
  Windows-1254 (or other non-UTF-8) file succeeds. If the target changes while
  the chooser is open, the write is blocked. That prompt offers no Reload and
  never rebinds the tab or touches its recovery record.
- **Split views.** Horizontal and vertical splits share one buffer, undo
  history, watcher, encoding state and journal record, while each pane keeps
  its own cursor, selection and scrolling. Focus stays on a visible pane after
  splitting, tab switches and dialog actions.
- **Recents and folder workspace.** Recent files, Reopen Closed File
  (`Ctrl+Shift+T`) and Clear/Remove Missing Recent Files are available from the
  File menu and persist in the profile. The Folder Panel exposes refresh,
  reveal-active-file, hidden-files and open-folder actions in the View menu;
  the chosen root is saved in the workspace state and restored on launch.
- **Read-only enforcement.** Read-only documents disable every view and refuse
  mutation through typing, paste, cut, undo/redo, formatting, encoding
  conversion, line-ending/BOM changes, Save, Save As, Replace/Replace All per
  document and open-tab replacement. Folder replacement also skips open
  read-only tabs and filesystem read-only targets.
- **Log following.** Follow Log is read-only, bounded by lines and bytes,
  cancellable with Pause/Resume/Stop, holds incomplete UTF-8 sequences across
  writes without replacing them, and resets cleanly on rotation, truncation or
  atomic replacement. Following a tab with unsaved changes is refused so the
  draft, its undo history and its journal record are kept, and the read-only
  toggle cannot switch off a followed tab's guard. Stop Following keeps the
  shown text as an editable frozen snapshot. If that view matches the whole
  file, the tab stays attached to the file. Otherwise (a trimmed tail, or a
  log that grew or rotated), the snapshot becomes an unsaved untitled tab that
  is no longer linked to the log, its watcher or its saved baseline. Save then
  asks for a new file name and can no longer replace the full log with the
  retained tail. After a crash, the snapshot is recovered as an untitled draft.

## Verification

The v0.4 release suite is `tests/releases/v04/mod.rs`, run through
`crates/app/tests/release_v04.rs`. It uses the real launch window and product
filesystem storage on a temporary profile and runs these live tests:

- `t066_live_crash_recovery_and_conflicts` — clean-install child process with
  two dirty tabs is killed after confirmed journal snapshots; a changed file is
  recovered as both a clean disk tab and a separate dirty recovered tab; a
  forced v0.1 session upgrade imports legacy drafts, restores clean files and
  parks missing ones; live conflict prompts and pre-write rechecks preserve
  both versions; recovery records remain until save or deliberate discard.
- `t066_live_encoding_roundtrip` — Turkish Windows-1254 conversion, save and
  explicit reopen are byte-exact; representable edits keep the encoding;
  unrepresentable emoji saves and conversions fail with no write and intact
  undo; UTF-8 BOM + CRLF + Turkish text round-trips unchanged.
- `t066_live_open_and_restore_windows1254` — a pre-existing Windows-1254 file
  is rejected by strict UTF-8 auto-detection and opened through the explicit
  codec, a RustPad-saved Windows-1254 tab is flushed at quit, and a fresh live
  launch restores both clean tabs with their encoding instead of parking them;
  an edit then saves byte-exact Windows-1254 output.
- `t066_live_split_readonly_and_watchers` — split panes share buffer, undo and
  journal identity while cursors and scrolling stay independent; read-only
  blocks paste, Replace All, Save and encoding conversion in all panes; clean
  external reloads, self-save suppression, dirty conflicts, read-only files,
  Save As race rechecks and followed-log rotation/incomplete UTF-8/bounds/stop
  all run against live widgets and real files.
- `t066_live_stopped_log_does_not_overwrite_source` (in
  `tests/releases/v04/follow_save.rs`) — a stationary 5200-line log is
  followed beyond the line budget and stopped through the real actions.
  Ordinary Save leaves the log byte-for-byte unchanged. The detached snapshot
  is journaled without the log path and saves only to a new file. An untrimmed
  short log stays attached after stopping.

The v0.1-v0.3 release suites, the T064 recovery race suite and all unit tests
remain enabled. Run the complete pipeline with:

```bash
sudo apt install xvfb xauth dbus-x11
bash scripts/ci/check.sh
```

## Recovery timing

The background journal writer coalesces edits using
`rustpad_app::session::JOURNAL_DEBOUNCE = 120 ms`. T066 measures the live
interval from the final edit until `Journal::recover()` reports the new text
durable and prints `T066 measured journal interval: 195 ms`. The measured
interval is enforced by a 2000 ms ceiling (`T066_JOURNAL_INTERVAL_LIMIT_MS`).

Recorded measured result from the live `t066_live_crash_recovery_and_conflicts`
child window:

```text
T066 measured journal interval: 195 ms (configured debounce 120 ms)
```

- **Measured journal interval:** `195 ms` (edit-to-confirmed-snapshot) with the
  120 ms configured debounce and a 2000 ms test gate.
- **Measurement environment:** Ubuntu 24.04.5 LTS container, Rust stable, one
  test thread under headless Xvfb (`xvfb-run -a`), temporary private profile on
  a local filesystem, no physical desktop attached.

## Known limitations

- Xvfb validates real GTK widgets, buffers, actions, dialogs and temporary
  files, but not physical desktop pointer automation, compositor behaviour,
  native IME preedit/commit or the native file chooser. Those remain hands-on
  checks on a real Ubuntu desktop.
- Encoding, split-view, read-only, folder-workspace and log-follow commands
  are available from the File, View and Tools menus. Only Reopen Closed File
  has a default keyboard shortcut (`Ctrl+Shift+T`); the rest have none yet.
- File opening still uses exact BOM/UTF-8 auto-detection and never guesses a
  single-byte codec. Open a clean Windows-1254 (or other BOM-less) file through
  **File > Encoding > Open with Encoding > Windows-1254** or
  `Shell::open_path_with_encoding`; clean tabs then remember that encoding, and
  dirty/recovered drafts also record their encoding and restore with it.
- Session recovery content is retained until save or deliberate discard.
  There is no separate recovery manager UI for browsing older journal
  revisions/backups; the bounded history and backups remain available in the
  private profile.
- Folder Replace All remains a disk operation with verified backups rather than
  part of in-memory undo; there is no in-app Restore Backups button yet.
