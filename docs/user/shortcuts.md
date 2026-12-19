# Keyboard shortcuts

The shortcut column reflects the shell command registry and native text-view
bindings. `win.<action>` is the shared action used by menus, toolbar buttons
and key shortcuts. Overrides are configured in `[keyboard.shortcuts]`; see
[Preferences, shortcuts and toolbar](preferences.md).

## Search

| Action | Shortcut |
| --- | --- |
| Find… (`win.find`) | `Ctrl+F` |
| Find Next (`win.find-next`) | `F3` |
| Find Previous (`win.find-previous`) | `Shift+F3` |
| Replace… (`win.replace`) | `Ctrl+H` |
| Find in Files… (`win.find-in-files`) | `Ctrl+Shift+F` |
| Go to Line… (`win.goto-line`) | `Ctrl+G` |
| Mark All (`win.search-mark-all`) | Edit menu (no default shortcut) |
| Bookmark Matching Lines (`win.search-bookmark-lines`) | Edit menu (no default shortcut) |
| Clear Search Marks (`win.search-clear-marks`) | Edit menu (no default shortcut) |

Inside the Find dialog: `Enter`/`F3` finds next, `Shift+Enter`/`Shift+F3`
finds previous, `Alt+Enter` finds all, `Ctrl+Alt+Enter` (or `Ctrl+Enter` in
the replacement field) replaces all, `Alt+R` toggles regex, `Alt+C` match case,
`Alt+W` whole word, `Alt+M` multiline, `Alt+S` cycles scope, `Up`/`Down` recall
history, `Ctrl+Shift+Delete` clears history, and `Escape` closes the dialog and
returns focus to the editor.

## Editor and window

| Action | Shortcut |
| --- | --- |
| New tab | `Ctrl+N` |
| Open files | `Ctrl+O` |
| Save | `Ctrl+S` |
| Save As | `Ctrl+Shift+S` |
| Close tab | `Ctrl+W` |
| Reopen Closed File | `Ctrl+Shift+T` |
| Quit | `Ctrl+Q` |
| Undo / Redo | `Ctrl+Z` / `Ctrl+Shift+Z` (native text view) |
| Cut / Copy / Paste / Select All | `Ctrl+X` / `Ctrl+C` / `Ctrl+V` / `Ctrl+A` (native) |
| Indent / Outdent | `Ctrl+]` / `Ctrl+[` |
| Toggle comment | `Ctrl+/` |
| Duplicate line | `Ctrl+Shift+D` |
| Move line up / down | `Ctrl+Shift+Up` / `Ctrl+Shift+Down` |
| Add caret above / below | `Ctrl+Alt+Up` / `Ctrl+Alt+Down` |
| Remove caret | `Ctrl+Alt+R` |
| Rectangular (column) select | `Alt`+left-drag with the mouse, or `Ctrl+Alt+Shift+Arrow` keys |
| Toggle fold | `Ctrl+.` |
| Toggle bracket matching | `Ctrl+Alt+B` |
| Toggle whitespace | `Ctrl+Alt+W` |
| Toggle bookmark | `Ctrl+F2` |
| Next / previous bookmark | `Ctrl+F3` / `Ctrl+Shift+F3` |
| Toggle syntax highlighting | `Ctrl+Alt+H` |
| Zoom in / out / reset | `Ctrl++` / `Ctrl+-` / `Ctrl+0` |

## Developer tools

The original v0.1 formatter actions remain first in the Tools menu with their
existing shortcuts.

| Action (`win.<action>`) | Shortcut | Behavior |
| --- | --- | --- |
| Format JSON/XML (`pretty-print`) | `Ctrl+Alt+F` | Format JSON or XML in the selection or whole document |
| Minify JSON/XML (`minify`) | `Ctrl+Alt+M` | Minify JSON or XML |
| Validate JSON/XML (`validate`) | `Ctrl+Alt+V` | Validate without editing |
| Format SQL (`sql-format`) | `Ctrl+Alt+S` | Pretty-print SQL tokens; preserves comments, quotes, placeholders and BOM |
| Minify SQL (`sql-minify`) | `Ctrl+Alt+Shift+S` | Compact SQL while keeping comments safe |
| Validate SQL (`sql-validate`) | `Ctrl+Alt+Shift+V` | Tokenize and balance-check SQL without editing |
| Sort Lines Ascending / Descending | `Ctrl+Alt+A` / `Ctrl+Alt+Shift+A` | Stable content sort; line endings keep their positions |
| Remove Duplicate Lines / Remove Empty Lines | Tools menu | Keep the first occurrence / drop empty and whitespace-only lines |
| Encode / Decode Base64 | `Ctrl+Alt+E` / `Ctrl+Alt+Shift+E` | Canonical padded Base64; rejects invalid syntax, binary and non-UTF-8 output |
| URL Encode / Decode | `Ctrl+Alt+U` / `Ctrl+Alt+Y`, `Ctrl+Alt+Shift+U` / `Ctrl+Alt+Shift+Y` | Strict RFC 3986 component and form modes |
| Epoch to Timestamp / Timestamp to Epoch | `Ctrl+Alt+Shift+C` / `Ctrl+Alt+Shift+T` | UTC conversion; ambiguity reports both units and opens Timestamp Options |
| Insert UUID / Copy UUID | `Ctrl+Alt+G` / `Ctrl+Alt+Shift+G` | UUID v4; insert is one Undo, copy never edits |
| Checksum Editor SHA-256 / CRC-32 | `Ctrl+Alt+K` / `Ctrl+Alt+Shift+K` | Hash exact UTF-8 bytes of the selection or document |
| Checksum Raw File SHA-256 / CRC-32 | `Ctrl+Alt+J` / `Ctrl+Alt+Shift+J` | Stream the current file's raw bytes read-only |
| Inspect JWT (`jwt-inspect`) | `Ctrl+Alt+I` | Local, read-only, explicitly **Unverified** inspection |
| JSON Tree (`json-tree`) | `Ctrl+Alt+P` | Read-only tree preview with duplicate-key numbering |
| Compare Tabs (`diff-tabs`) | `Ctrl+Alt+Shift+N` | Read-only line comparison of current and next tab |
| Compare with External Change | `Ctrl+Alt+Shift+D` | Compare against a retained external version |
| Filter Log (`filter-log`) | `Ctrl+Alt+Shift+L` | Temporary numbered filtered-log preview |

Parameterized choices live under **Tools > Tool Options** and **Tools >
Timestamp Options…**; see [Formatting and tools](formatting.md).

## Customizing shortcuts

Add overrides under `[keyboard.shortcuts]` in `settings.toml`, or use the
Preferences window to preview and apply a custom keymap. Missing actions keep
the base registry shortcut; `""` disables a shortcut. The base shortcuts remain
usable on a fresh or partially migrated profile. Conflicts, invalid
accelerators and desktop-reserved chords are rejected with an explanation.
To give a built-in editor chord such as `Ctrl+Z` to another action, first
clear or rebind its current action. An unassigned `Return` still inserts
a newline after you move or clear the Smart Newline shortcut.

## Selection controls

- **Alt + left drag** — rectangular selection.
- **Ctrl + left click** — add a caret.
- **Ctrl+Alt+Up / Ctrl+Alt+Down** — add a caret above/below.
- **Ctrl+Alt+R** — remove the caret containing the primary caret.
- **Ctrl+Alt+Shift+Arrow keys** — keyboard rectangular selection.
- **Escape**, an ordinary click, movement keys or **Select All** end the
  special selection.

Typing, deletion and clipboard operations on live ranges are one native buffer
user action, so one Undo restores the document.
