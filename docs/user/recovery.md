# Recovery and sessions

RustPad keeps a private per-user profile at `$XDG_STATE_HOME/rustpad` or, when
`XDG_STATE_HOME` is unset/empty/relative, `~/.local/state/rustpad`. Directories
are mode `0700`, files are mode `0600`, and the profile is never created beside
your documents. It contains:

- `workspace.state` — current tab order, active tab, per-view cursor, selection,
  scroll, language choice, bookmarks, split direction and divider, folder root
  and current window geometry where recorded;
- `workspace.state.prev` — previous complete snapshot, replaced only by a
  verified current snapshot;
- `workspace.corrupt-<n>` — bounded archives of damaged snapshots (at most 8);
- `session.v0` / `session.v1` — v0.1 sessions, read on upgrade and never
  modified or deleted;
- `journal/drafts/` — crash-safe dirty-text revisions;
- `journal/backups/` — bounded history of revisions superseded by a save;
- `replace-backups/` — private folder replacement backups with `manifest.tsv`;
- `recent-files` — bounded recent-file list (10 entries).

The profile uses a single-writer lease (`profile.lock`). Launching a second
instance shows a notice and continues without session recording for that
window; it does not write into the active profile.

## Restoring a dirty tab

Background writers persist dirty text separately from tab/view state without
blocking the GTK thread. A snapshot returns as written only after the record,
directory entry and checksum are durable (temporary file, `fsync`, rename,
directory `fsync`).

1. After a crash, forced termination or normal restart, launch RustPad with the
   same profile.
2. RustPad reads the workspace state and journal independently and joins them.
   A draft with no matching tab record (for example if the state was lost) is
   still offered, never hidden.
3. Accept the recovery prompt with **Restore** to open the recovered text.
   Choose **Later** to leave the draft untouched and be offered it again on the
   next launch, or **Discard** to delete that recovery content deliberately.
4. Save the restored tab to checkpoint it, or close it and choose **Discard** to
   remove its journal record.

Restoring does not delete journal records: recovery content stays on disk until
the document is saved or you deliberately discard it.

After an external file change, RustPad opens **both** versions: the current
disk file as a clean tab and the recovered draft
as a separate recovered tab, so neither is overwritten. Missing originals or
unreadable files are also offered as recovery-only tabs. A clean tab whose file
is unavailable is parked and remembered until the file returns or you dismiss
it; tabs that were moved nearby are followed by file identity when found.

Damaged or torn journal records never hide an older valid revision. The newest
valid revision is offered and damaged records are renamed to `*.corrupt` and
kept. Journal retention is bounded to 10 revisions and 64 MiB per draft, always
keeping the newest revision; saved revisions move into bounded backups (50
backups, 256 MiB maximum).

Clean tabs restore only when their files are available. Named and untitled
tabs, active tab, caret, selection, scroll, language, bookmarks and each tab's
own split direction, divider and pane views restore. Large files are kept in
the workspace/session state without their contents ever entering the recovery
journal. A stopped Follow Log snapshot that differs from the whole log is
recovered as an untitled draft, never as the log file (see [Log mode](log-mode.md)).

## External changes and conflicts

One shared watcher per document distinguishes editor self-saves from external
modifications, follows clean renames and auto-reloads clean external edits.
Dirty tabs, deletions and unreadable updates keep both versions behind one
conflict prompt per document with **Compare**, **Keep Local**, **Reload Disk**
or **Cancel**. Save, Save As and replacement paths recheck the current file
before writing; a changed or appeared target is blocked instead of overwritten.

## Folder replacement backups

Folder Replace All writes a verified original-byte backup for every changed file
under `$XDG_STATE_HOME/rustpad/replace-backups` (or
`~/.local/state/rustpad/replace-backups`, mode `0700`) with an atomic
`manifest.tsv`. The status and write reports show the backup location and each
file outcome. Restoring backups is available through the manifest and the
`rustpad_search::replace_files` API/tests; there is no in-app Restore button
yet.

## Upgrade and uninstall safety

v0.1 session files are read and migrated in memory/import without changing the
old files. Session state is versioned; damaged snapshots salvage readable
records and complete from the previous snapshot so a tab survives if either
copy holds it.

Removing or purging the Ubuntu package does **not** delete `~/.local/state/rustpad`
or `~/.config/rustpad`; unsaved drafts, preferences and backups stay available
if you reinstall. Delete those directories yourself only when you deliberately
want to erase user data.
