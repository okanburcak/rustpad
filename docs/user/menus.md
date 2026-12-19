# Menus

RustPad's menu bar has **File**, **Edit**, **View**, **Tools** and **Help**.
Menus, toolbar buttons and keyboard shortcuts invoke the same `win.<action>`
handler, so an action runs once and its label, availability and tooltip stay
consistent. v1.0 also provides window-wide **Preferences**, **Macros**,
**User Commands** and **Extensions** controls; the default functions remain
built in and do not depend on extensions.

## File

- **New** (`Ctrl+N`), **Open…** (`Ctrl+O`), **Save** (`Ctrl+S`), **Save As…**
  (`Ctrl+Shift+S`), **Save All**, **Close Tab** (`Ctrl+W`), **Quit**
  (`Ctrl+Q`).
- The **×** on each document tab closes that tab. Unsaved changes prompt you
  to save, discard, or cancel.
- **Reopen Closed File** (`Ctrl+Shift+T`), **Open Recent** (bounded to 10
  entries), **Clear Recent Files**, **Remove Missing Recent Files**.
- **Encoding**:
  - **Open with Encoding** — decode an unopened file with an explicit codec;
  - **Reopen with Encoding** — reload the current file with an explicit codec;
  - **Save with Encoding** — convert on the next save;
  - **Byte Order Mark** — **With BOM** / **Without BOM**;
  - **Line Endings** — **Unix (LF)** / **Windows (CRLF)**.
- **Read-Only Mode** — guard every view of the current document against
  mutation.

Save, Save As and replacement writes recheck the target before writing; a
changed target is blocked instead of overwritten. Save All reports failed files
and keeps their buffers dirty.

## Edit

- Native **Undo** (`Ctrl+Z`), **Redo** (`Ctrl+Shift+Z`), **Cut**, **Copy**,
  **Paste**, **Select All**, plus **Smart Newline** (`Return`).
- Indent/outdent (`Ctrl+]` / `Ctrl+[`) and toggle comment (`Ctrl+/`).
- Line operations: duplicate line, move line up/down.
- Selection and multiple carets: add caret above/below, remove caret, clear
  extra carets, rectangular selection actions.
- Search: **Find…** (`Ctrl+F`), **Find Next** (`F3`), **Find Previous**
  (`Shift+F3`), **Replace…** (`Ctrl+H`), **Find in Files…** (`Ctrl+Shift+F`),
  **Go to Line…** (`Ctrl+G`), **Mark All**, **Bookmark Matching Lines**,
  **Clear Search Marks**.
## View

- Theme choices (**Light**, **Dark**, **Follow System**) and **Preview Themes**
  (a side-by-side sample preview that does not change open documents or the
  saved preference).
- Syntax highlighting toggle, language menu, whitespace toggle, bracket
  matching toggle.
- Folding: toggle fold, fold all, unfold all.
- Bookmarks: toggle, next, previous, clear.
- Word wrap, zoom in/out/reset.
- **Folder Panel** hides or shows the full sidebar and remembers its visibility
  after restart. **Open Folder…** chooses its root. The menu also offers refresh,
  reveal active file, and toggle hidden files.
- **Split**: split horizontally, split vertically, close split, close pane.

Split panes share one buffer, undo history, watcher, encoding state and journal
record while keeping independent cursor, selection and scrolling.

## Tools

- Built-in formatter actions first: **Format JSON/XML** (`Ctrl+Alt+F`),
  **Minify** (`Ctrl+Alt+M`), **Validate** (`Ctrl+Alt+V`).
- SQL format/minify/validate, line sort/deduplicate/remove-blank, Base64 and URL
  component/form encode/decode, timestamp conversion and **Timestamp
  Options…**, UUID insert/copy and batches, checksums, **Inspect JWT
  (Unverified)**, **JSON Tree**, **Compare Tabs**, **Compare with External
  Change**, **Filter Log…**, and **Tool Options** for parameterized choices.
- **Follow Log**: follow the current log read-only, pause, resume, stop, or
  open **Filter Log…** from the followed snapshot. See [Log mode](log-mode.md).
- **Macros**: record, save and replay supported commands. Each run is one Undo
  step and respects the active document, read-only mode and cancellation.
  See [Macros](macros.md).
- v1.0 **User Commands**: each configured `[[tools.commands]]` entry is
  available through an explicit action. It is never run by opening, loading,
  formatting or inspecting a document. See [User commands](user-commands.md).
- Extensions may add commands in their own namespace when explicitly enabled,
  but cannot shadow built-in Tools entries. See [Extensions](extensions.md).

## Help

- **About RustPad**.

## Window-wide controls and the large-file viewer

Preferences, extension management and other window-wide actions remain
reachable while a read-only large-file viewer tab is active. That viewer has
no editing, undo, save, split, Follow Log, formatting or tool surface. Document
actions refuse to operate on the viewer's hidden editor placeholder, while
read-only viewer actions (copy, find, go to line, raw-file checksums, open,
close, quit, theme, preferences and extension controls) remain available.
