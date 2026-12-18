# Performance limits

RustPad keeps the ordinary editable path for ordinary files and applies
bounded, cancellable paths to large documents, searches and background work.
All limits below are defaults; some are configurable in `settings.toml` under
`[performance]` (see [Preferences, shortcuts and toolbar](preferences.md)).

## Open and large-file policy

- **Large-file viewer threshold: 8 MiB** (`8,388,608` bytes, metadata size
  before a complete read). Files strictly larger open in a clearly labelled
  read-only virtualized viewer; files at or below the threshold keep the
  editable path. The threshold is configurable through
  `performance.large_file_threshold_bytes` / `PerformancePolicy`.
- **Synchronous editable open limit: 256 KiB.** Ordinary files larger than this
  and at or below 8 MiB load in the background with progress and a shared
  **Cancel** button. The background open service bounds max file size (32 MiB
  default), chunk size (64 KiB), in-flight operations (4) and handoff/progress
  queues.
- **Folder search file limit: 8 MiB** (`performance.search_max_file_bytes`).
  Larger files, binaries and unsupported encodings are skipped with
  diagnostics.
- **Bounded read window: 64 KiB** default (`performance.window_bytes`, range
  1..=4 MiB).
- **Background budgets**: 3 workers, 16 queued jobs and 4 MiB queued results by
  default (`max_workers`, `max_pending_jobs`, `max_queued_bytes`).
- **Configured user commands**: default 10,000 ms timeout and 1 MiB output per
  stream (`command_timeout_ms`, `max_output_bytes`), overridable per command.
  See [User commands](user-commands.md).
- **Extension calls**: default 2,000 ms timeout, maximum 30,000 ms, 64 KiB
  output. See [Extensions](extensions.md).

The status area shows loading/search progress, a single **Cancel** button that
stops background opens, searches and large-file work together, and the active
worker/queue/open/search/window budgets. When a watched file crosses the viewer
threshold, a clean tab switches to the read-only viewer after its size settles;
a tab with unsaved edits keeps its text and shows the file-change prompt.

## Large-file viewer

The viewer keeps only the visible lines in the GTK buffer: 40 viewport lines
plus 8 overscan lines by default (hard caps 10,000 and 1,024). It indexes
incrementally with bounded reads (256 KiB per step, 1 MiB indexing budget per
viewport render; sparse line/byte strides with at most 32,768 anchors). Each
rendered line is truncated at **32 KiB**; **Copy** is bounded to **8 MiB** and
reports the limit rather than allocating more. Copy preserves exact original
file bytes and offsets across read-window boundaries, including CRLF, lone CR,
missing final newline and UTF-8 scalars split across windows.

The viewer is strictly read-only: no editing, undo, save, Replace, split,
Follow Log, formatting or tool surface, and its contents are never journaled as
recovery drafts. It is restored with the session. Every File > Encoding command
(including Reopen with Encoding) is refused on a viewer tab. The viewer
supports UTF-8/UTF-8-BOM only; explicit single-byte or UTF-16 codecs are
refused for large files. NUL bytes are displayed as `␀` and copy exactly.

Large-file search streams 64 KiB windows with 128-hit batches (max 512) and
64 KiB query/match limits. Retained hits are capped at 10,000 hits / 4 MiB;
the true match count is still reported when retained hits are truncated.
Streaming-safe regex supports literals, `.`, classes, groups, alternation,
adjacent anchors/boundaries (`^`, `$`, `\A`, `\z`, `\Z`, `\b`, `\B`), inline
`(?i)`, `(?m)`, `(?s)`, Unicode properties/escapes and bounded `?`, `{m}`,
`{m,n}` repeats. Unbounded `*`, `+`, `{m,}`, lookaround, backreferences,
`\K`/`\R`/`\X`, verbs, empty-matching patterns and oversized queries/matches
are rejected with an explanation and never silently rewritten. A search over a
1 GB log is incremental, not instantaneous.

## Per-tab rendering budgets

Expensive rendering features pause automatically on large or pathological
content and restore for the next small document:

| Feature | Max document bytes | Max line bytes |
| --- | ---: | ---: |
| Syntax highlighting | 512 KiB | 16 KiB |
| Folding | 2 MiB | 8 KiB |
| Word wrap | 2 MiB | 16 KiB |
| Search match overlays | 1 MiB | 16 KiB |

## Follow Log limits

Follow Log retains the newest 5,000 lines and 1,000,000 bytes by default, polls
every 100 ms and reads in 64 KiB chunks. See [Log mode](log-mode.md).

## Recovery limits

Each draft keeps at most 10 revisions and 64 MiB (always retaining the newest
revision); saved revisions move into backups bounded to 50 entries and 256 MiB.
Folder replacement backups live under the private state directory. See
[Recovery and sessions](recovery.md).

## Measured v0.6 performance and roadmap

The v0.6 Ubuntu comparison is the baseline for follow-up performance work. On
that host at p95, cold startup was **2.77 s**, idle memory **132.3 MiB**, and
10 MB / 100 MB large-file opens painted first views in **2.15 s** / **2.98 s**.
Those values missed the proposed 500 ms startup, 80 MiB idle memory, 500 ms
10 MB and 2 s 100 MB targets; each miss is recorded in the
[Ubuntu comparison](../performance/performance-comparison.md) and
[verification notes](../performance/v0.6-verification.md). A 1 GB desktop audit
passed read-only open, navigation, exact cross-window copy, streamed search,
session restore, small-file draft recovery and NUL-byte handling.

Cold/warm measurement method and fixture recipes are documented in
[docs/performance/v0.6-verification.md](../performance/v0.6-verification.md).
Startup, memory and large-file rendering follow-ups remain roadmap work in
[docs/performance/roadmap.md](../performance/roadmap.md); no faster target is
claimed for v1.0.0 than the measured behavior above.
