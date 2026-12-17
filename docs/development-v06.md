# RustPad v0.6 performance and large files

Keep the existing editor path for ordinary files, including all prior
search, formatting, session recovery and tool behavior. Use real registered
Rust tests named with the lower-case ticket ID. T079 and T084 can write
their registered tests in benchmarks/runner/tests.rs and
benchmarks/fixtures/tests.rs. Those tests should exercise the implemented
command on a small fixture, including failure paths. Put benchmark recipes
and methods in Git and generate documents in a private temporary directory.

Ordinary async open must bind completion to the original tab and its open
operation, reject stale or closed targets and report decoder errors without
destroying current buffers. Bound work and in-flight results. Use the same
decoded document, file identity, EOL, encoding and save semantics as normal
open. Cancel or detach workers at close, and keep GTK objects on the main
thread. A worker opening an arbitrary path should inspect the opened
descriptor and avoid blocking on a swapped-in pipe or device.

For live files, use bounded descriptor reads and identity checks. Test
replacement and truncation between windows and reject stale search and line
results. Handle UTF-8 crossing windows, CRLF and missing final newline
without selecting incorrect bytes. Keep lines and matches in original file
offsets. Bound memory by bytes, even for one multi-megabyte line. Expose a
clear read-only viewer for large files and avoid creating a full GTK buffer
or storing a large-file copy in the journal. Make resource budgets visible.
Support scrolling, line jumps, cross-window copy and cancelable search with
a documented supported query model. Explain unsupported regex patterns in
the UI, and never silently search a different pattern.

T091 wires real Open and startup path handling, budgets, progress,
cancellation, large-file viewing and search. Check small-file behavior
after large-file work. Add t091_live_async_open_cancellation, t091_live_large_view_navigation_and_copy,
t091_live_large_search_jump_and_cancellation and
t091_live_edit_budgets_restore_small_file tests. Compare baseline and release
builds on the same host and
publish measured samples and fixture definitions in docs/performance.
Measure cold and warm runs separately and call out target misses. Update
the README for v0.6.0 with viewer limits, user workflows and installation.
