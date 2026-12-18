# Encodings and line endings

RustPad decodes text strictly and preserves exact bytes when a file is opened
and saved unchanged. Supported codecs:

- UTF-8 (with or without BOM);
- UTF-16 LE and UTF-16 BE (with or without BOM);
- Windows-1254 (Turkish);
- Windows-1252 (Western);
- ISO-8859-9 (Latin-5 Turkish);
- ISO-8859-1 (Latin-1).

Canonical labels used in settings/session state are `utf-8`, `utf-8-bom`,
`utf-16le`, `utf-16le-bom`, `utf-16be`, `utf-16be-bom`, `windows-1254`,
`windows-1252`, `iso-8859-9` and `iso-8859-1`.

## Detection and explicit decoding

Automatic detection only recognizes a leading byte-order mark (UTF-8, UTF-16
LE or UTF-16 BE) and otherwise reads as UTF-8. No heuristic silently
reinterprets a file. Open a BOM-less Windows-1254 or other legacy file with
**File > Encoding > Open with Encoding > Windows-1254** (or the matching
encoding). Clean tabs remember their encoding in the session state, so
explicitly decoded Windows-1254 and other single-byte/BOM-less files restore
without parking.

Decoding is strict: invalid byte sequences, odd UTF-16 lengths, unpaired
surrogates and undefined single-byte code points are reported with their byte
offset. RustPad never silently inserts replacement characters.

## Menu commands

All are under **File > Encoding**:

- **Open with Encoding** — decode an unopened file with the chosen codec.
- **Reopen with Encoding** — reload the current file from disk with the chosen
  codec. If the tab has unsaved edits you confirm first; unsaved edits are
  discarded only after confirmation.
- **Save with Encoding** — keep the current text and undo history, and write
  the chosen encoding on the next save. Unrepresentable text is rejected up
  front, reporting every offending character, with no write, no buffer change
  and no damage to undo history.
- **Byte Order Mark > With BOM / Without BOM** — switch the BOM variant of a
  Unicode encoding for the next save. Single-byte encodings have no BOM.
- **Line Endings > Unix (LF) / Windows (CRLF)** — rewrite every line break as
  one undoable edit after confirmation when the tab has unsaved edits.

The status area shows the active encoding (and `old → new (on save)` while a
conversion is pending) and the detected line ending. Clean tabs record their
encoding so restart preserves it.

## Exact byte preservation

- BOMs are stored as file metadata, not as editor text, and written back on
  save.
- Line endings are data: `\r\n`, lone `\r`, `\n`, mixed endings and a missing
  final newline are kept in place unless you explicitly convert them. New lines
  in mixed files use LF.
- Encoding conversion rejects output that would reopen as a different encoding
  (for example a U+FEFF written without a BOM), preventing silent corruption.
- **Unrepresentable input** (for example an emoji under Windows-1254) reports
  every offending character and produces no bytes, no write and no edit.

## NUL characters and large files

An editable GtkTextBuffer cannot hold U+0000. Ordinary sync and async opens,
watched reloads, conflict reloads and Reopen with Encoding reject decoded text
containing NUL with a clear status while leaving the original file and current
tab intact; UTF-16 files whose raw bytes contain zero bytes decode normally
because the check runs on decoded text.

UTF-8 files larger than the large-file viewer threshold use the read-only
viewer, which displays NUL as `␀` and copies the original NUL bytes exactly.
The large-file viewer supports UTF-8/UTF-8-BOM only; explicit single-byte or
UTF-16 codecs are refused for large files rather than reading the file into the
hidden editor placeholder. See [Performance limits](performance.md).
