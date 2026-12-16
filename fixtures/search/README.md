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

## T042 Reference Corpus

`reference.json` is the repeatable v0.3 reference corpus with exact counts and
zero-based half-open UTF-8 byte offsets for:

- literal search (ASCII, case-insensitive, whole word, emoji, Turkish and
  dotted/dotless I, non-overlapping and CRLF offsets);
- PCRE2 regex search (named/optional captures, absolute group offsets,
  replacement expansion, zero-width scalar advancement, Unicode properties and
  multiline);
- selection search (document versus selection scopes and invalid boundaries);
- directory search (small tree, CRLF and UTF-16LE-BOM decoding, binary and
  invalid-encoding skipped inputs, symlink loop);
- open-tab search (document id plus revision identity with repeated labels);
- a changed-file and changed-tab stale snapshot case;
- the deterministic large-folder stress scenario.

`python3 fixtures/search/check_corpus.py` independently checks the small
examples using Python's Unicode/codec/regex behavior.

`python3 fixtures/search/generate_stress.py` reads `stress_generator` from
`reference.json` and creates the large stress tree in a fresh temporary
directory (or `--out DIR`). The Rust test performs the same deterministic
generation in a temporary directory and verifies exact counts, offsets,
binary/empty inputs, reproducibility and cleanup. Large generated trees are
never checked in; `fixtures/search/index.json` remains the v0.2 corpus.