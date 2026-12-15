# T002 · GTK4 and GtkSourceView 5

The excluded package opens two editable panes on one document. Run its binary
without arguments for the interactive demo. Try the toolbar actions individually
from Reset, then Undo. Move the insertion point between panes and type Turkish
text. The toolbar uses fixed examples so each operation is repeatable.

Under Xvfb the same binary accepts `--probe`. It presents the window, checks
the actual widgets, prints measurements and exits with `RUSTPAD_PROBE_OK`
only after all assertions pass. A missing display, missing Linux RSS data or
failed assertion terminates the process unsuccessfully. The two Rust tests
belong to the standalone manifest and need no display.

## Decision

Use the shared SourceBuffer for ordinary single-selection editing provisionally.
Independent simultaneous selections and interactive multi-caret typing remain
blockers for that design. These are implementation findings and expected checks.
No runtime results were collected in this checkout. The coordinator runs the
standalone package separately from workspace tests.

| Feature | Support and probe observation to verify | Decision or limitation |
|---|---|---|
| Folding | GTK invisible tag hides row two while full text still includes it | Implement range discovery and gutter controls separately. Both panes share tag visibility. |
| Multiple carets | Reverse-order inserts prefix three rows in one action | Batch workaround only. Secondary caret rendering, IME handling and motion need an adapter. |
| Column selection | Replace scalar columns 2–3 across three lines, skipping short rows | Fixed rectangle workaround. Tabs, combining marks and wide glyphs need layout hit testing for visual rectangles. |
| Independent splits | Separate scroll adjustments move independently. Moving the native cursor in one changes the other. A saved mark restores position. | Native scrolling works by design. Store anchor and cursor marks per pane for focus switching. This alone cannot show independent active selections. |
| Grouped undo | One native undo restores the entire sample after each multi-range action | Use one buffer history with begin/end user action. Reset replaces the document outside this history. |
| Regex replacement | Rust regex matches ASCII digit runs after Turkish text. GTK edits replace each run with # and undo together. | Workaround uses byte-to-scalar conversion. Native SearchContext and capture expansion untested. Recounting prefixes is expensive for dense matches. |
| Turkish input | TextView insert-at-cursor commits İıŞşĞğÜüÖöÇç verbatim | Native Unicode path. Physical layout, dead keys and IME preedit need desktop testing. |
| Long JSON | One 1 MiB JSON array containing a single string, no wrapping | Check first-character insertion. Layout cost with highlighting enabled remains unknown. |
| 10 MiB file equivalent | 10,240 JSON lines, 10,485,760 bytes | Read the 10MiB row for set_text_ms, rss_kib and median/max input microseconds. Pending execution. |
| 100 MiB file equivalent | 102,400 JSON lines, 104,857,600 bytes | Same metrics on the 100MiB row. Pending execution. Do not infer a safe file limit yet. |

Fixtures are generated in memory to isolate editing from disk I/O. Both views
are attached with highlighting disabled. Load timing covers buffer assignment
and cursor placement. RSS is process-wide VmRSS after releasing the source
string and allowing GTK to process events. Compare with baseline_rss_kib,
allowing for allocator retention across cases. It is not peak memory.
Latency covers eleven synchronous TextView insertions of ş at offset zero,
each followed by an untimed check, deletion and event processing. The median
and maximum exclude keyboard dispatch and subsequent frame presentation.

## Alternative adapter

If independent selections are mandatory or the large-buffer measurements
are unacceptable, keep GTK for the shell and use a rope-backed document with
a GTK DrawingArea and Pango layout per visible viewport. Keep one revision,
edit transaction log and undo history per document. Each pane owns byte-range
selections, folds and scroll state. Map pointer hits through Pango to UTF-8
boundaries, route committed text through GtkIMContext, and apply nonoverlapping
ranges in descending order as one revision. Transform other panes’ anchors
through each edit. Cache visible line layouts and invalidate changed ranges.
Recheck accessibility, clipboard, bidirectional text, IME and the same large
fixtures before switching. This fallback requires separate implementation.
