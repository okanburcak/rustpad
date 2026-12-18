# Log mode

RustPad has two related log workflows: **Follow Log** for a live growing UTF-8
log file, and **Filter Log** for a temporary, numbered, read-only preview.

## Follow Log

Open a log file in a tab, then use **Tools > Follow Log**:

- **Follow Log** (`win.follow-log`) — attach read-only following to the current
  file.
- **Pause Following** (`win.follow-pause`) — freeze the displayed text while the
  bounded follower continues tracking the file.
- **Resume Following** (`win.follow-resume`) — apply the latest bounded snapshot
  and resume auto-scroll to the end.
- **Stop Following** (`win.follow-stop`) — release the watcher and turn the
  shown text into an editable snapshot.
- **Filter Log…** (`win.filter-log`) — open the temporary filter preview from
  the followed snapshot.

Following is refused while the tab has unsaved changes, so the draft, undo
history and journal record stay intact. **File > Read-Only Mode** cannot make a
followed tab editable until following is stopped.

The follower polls the file (default interval 100 ms) and reads new data in
64 KiB chunks. It is bounded to the newest 5,000 lines and 1,000,000 bytes by
default, trimming from a valid UTF-8 boundary. An incomplete multibyte UTF-8
sequence split across writes is held until the remaining bytes arrive rather
than shown as a broken glyph. It resets cleanly on creation, rotation (atomic
replace or rename rotation), truncation or in-place rewrite, verifying the
file identity and already-consumed prefix. Scrolling up automatically locks
auto-scroll while the text still updates; scrolling back to the bottom resumes
auto-scroll unless you explicitly paused.

### Stopping a followed log

Stop Following keeps the shown text as an editable frozen snapshot:

- If the view still matches the whole file (for example a short stationary
  log that was not trimmed or rotated), the tab stays attached to its file.
- If it differs (a trimmed tail of a long log, or a log that grew or rotated
  while followed), the snapshot becomes an unsaved untitled tab no longer linked
  to the log, its watcher or its saved baseline. **Save** asks for a new file
  name, so the original log is never overwritten with a partial tail. After a
  crash, that snapshot recovers as an untitled draft, not as the log file.

## Filter Log

**Tools > Filter Log…** (also under **Tools > Follow Log > Filter Log…**) opens
a temporary numbered preview of the followed log or current document snapshot:

- Include patterns are OR-ed: a line is visible when it matches at least one
  include pattern, or when there are no include patterns. Exclude patterns hide
  a line when any matches. Empty patterns are ignored.
- Each pattern is a literal substring or a PCRE2 regular expression, with
  optional Unicode-aware case-insensitive matching. Matching is per logical
  source line without its line ending, so `^` and `$` anchor a line naturally.
  PCRE2 work limits apply.
- Visible matching lines carry match tags; source line numbers are shown in the
  numbered preview. Absolute source offsets and byte ranges are preserved.
- Filtering never edits the source. Invalid regex, cancellation or a PCRE2 work
  limit leaves the previous source, active filter, result and tags intact.
  Clearing removes tags and restores the source rows.
- Appends, rotation/retention trims and clear operations recompute or restore
  from the preserved snapshot; the filter is temporary and is not written into
  the followed file.
