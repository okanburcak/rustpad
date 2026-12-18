# Formatting and tools

## Default formatters: JSON and XML

JSON and XML formatting, minification and validation are built into RustPad and
enabled on a fresh profile:

| Action | Shortcut | Settings key |
| --- | --- | --- |
| **Tools > Format JSON/XML** (`win.pretty-print`) | `Ctrl+Alt+F` | `tools.json_formatter`, `tools.xml_formatter` |
| **Tools > Minify** (`win.minify`) | `Ctrl+Alt+M` | same |
| **Tools > Validate** (`win.validate`) | `Ctrl+Alt+V` | same |

The formatter registration point maps JSON to `JsonFormatter` and XML to
`XmlFormatter`; Rust and plain text have no built-in formatter. Both defaults
are `true` in `settings.toml`:

```toml
[tools]
json_formatter = true
xml_formatter = true
```

Behavior:

- A non-empty selection is formatted; otherwise the whole document is used,
  including untitled tabs. Surrounding text outside the selection is untouched.
- Routing first honors a deliberate JSON/XML choice, then recognizes the
  target text, then uses the tab's language hint when the text is ambiguous;
  otherwise it asks JSON or XML. Plain unrecognized text is reported as
  unsupported.
- JSON literals and strings are preserved byte for byte; XML mixed content is
  preserved and external entities are never resolved.
- Invalid input is left intact and reports its line and column in document
  coordinates.
- Successful edits are one native Undo step with a revision check. Validation
  never edits. BOMs, surrounding whitespace and line endings are preserved;
  single-line content adopts the document's line ending.

## Other formatting and text tools

| Tool | Behavior and bounds |
| --- | --- |
| **SQL** format/minify/validate | Token-safe formatting; preserves comments, quotes, identifiers, dollar-quoted bodies, placeholders, operators and BOM. Input is bounded to 4 MiB. MySQL `#` comments, `DELIMITER`, psql meta-commands and braces are rejected with a diagnostic rather than guessed. |
| **Lines** sort/deduplicate/remove-blank | Stable ascending/descending sort, duplicate removal and empty/whitespace-only line removal. Selections expand to whole touched lines; untouched prefix/suffix bytes, mixed line endings, final-newline state and a leading BOM stay in place. |
| **Base64** encode/decode | Canonical padded standard Base64. Invalid syntax, binary control bytes and non-UTF-8 output are distinct errors; nothing is inserted lossily. |
| **URL** encode/decode | Strict RFC 3986 component and form modes. Component encodes space as `%20` and plus as `%2B`; form uses `+` for space and `%2B` for plus. |
| **Timestamps** | Unix epoch ↔ RFC 3339 with seconds/millisecond precision, UTC conversion, explicit ambiguity/missing-offset diagnostics and 64-byte input bound. **Tools > Timestamp Options…** exposes direction, unit and UTC or fixed `±HH:MM` offset. Ambiguous integers report both units instead of guessing. |
| **UUID v4** | Generated from system randomness. Inserting a batch is one revision-guarded edit and one Undo (batch limit 10,000); copy-only works on read-only documents and never edits. |
| **JSON tree** | Read-only snapshot preview with duplicate keys numbered by occurrence, source locations, per-row expand/collapse toggles and revision-checked source selection. |
| **Diff** | One immutable change model backs Compare Tabs and Compare with External Change. Previous/Next change navigation and revision-checked source links; large diffs are bounded by line/cell limits (200,000 lines / 4,000,000 cells default). |
| **Log filter** | Temporary numbered preview with literal or PCRE2 include/exclude patterns and highlighted match tags. Never edits the followed source; invalid patterns keep the previous result. See [Log mode](log-mode.md). |
| **JWT inspection** | Local, read-only, always labelled **Unverified — decoded locally; signature not checked**. Token and decoded contents stay out of logs, telemetry, edits, history, session state and files. Bounds: 64 KiB token, 48 KiB segment/decoded data, JSON depth 32. |
| **Checksums** | SHA-256 and CRC-32. Results clearly label **Editor text (UTF-8 bytes)** versus **Raw file bytes** (streamed read-only on a worker thread). A completion for a closed or path-changed document is discarded. |

Every tool respects the selection when present and otherwise uses the document,
preserves untouched bytes and line endings, reports validation errors without
editing, and applies an approved edit as one native Undo step. Read-only tools
remain available on protected documents; every mutating tool refuses a
read-only or followed document without changing text, revision, undo history or
disk.

## Tools on the large-file viewer

The read-only large-file viewer has no formatting or mutating tool surface.
Raw-file checksums stream the real file descriptor and remain available; editor
text formatting and editing actions are refused rather than run on the hidden
empty placeholder buffer. See [Performance limits](performance.md).
