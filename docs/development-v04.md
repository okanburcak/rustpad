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
