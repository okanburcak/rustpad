# Search Interface Fixtures (T037)

These fixtures describe the search-and-replace contract for RustPad v0.2's
upcoming search interface (T037). Each fixture in `index.json` defines:

- `text` — the buffer content
- `query` — the search string
- `case_sensitive` — whether the search is case-sensitive
- `expected_matches` — sorted list of `[start_byte, end_byte)` ranges
- `find_next_from_byte` — zero-based byte offset to start `find-next` from
- `expected_caret` — byte offset of the caret after `find-next`

Optional fields:
- `replace` — replacement for the current/first match; `expected_replace` shows the result
- `replace_all` — replacement applied to every match; `expected_replace` shows the result  
- `replace_selection` — replace within a selection (range + replacement)
- `undo_restores` — true if the operation produces exactly one undo step

## Headless Limitations

The `headless_limitation` fixture documents what the headless `MemoryEngine`
cannot verify. A live `GtkSourceView` is needed for:

- Find-bar widget rendering
- Incremental search (type-ahead) highlighting
- Search overlay scrim and navigation controls

Xvfb exercises live widgets, buffers, actions, and style schemes on the shared
GTK thread, but it is not a physical desktop session and does not cover
physical pointer automation, compositor behavior, or native input-method
preedit/commit interaction. Do not claim those physical desktop or native IME
paths from Xvfb tests. T037 should implement the live UI and verify the
headless-testable parts under Xvfb.