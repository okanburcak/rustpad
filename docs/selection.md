# Rectangular and multiple-caret selection (T036)

RustPad v0.2 connects the shared `rustpad_editor::columns` rectangle geometry
and `rustpad_editor::multicaret::SourceCarets` adapter to each live editor
tab. Production wiring installs one `SelectionController` per tab for both
existing and newly created tabs; the controller is owned by its tab and is
dropped when the tab closes. No global strong reference retains closed
buffers.

## Selection controls

- **Alt + left mouse drag** — create or extend a rectangular selection. The
  drag uses GTK's text-view coordinate conversion and the shared `columns`
  module, so ragged lines clamp per row, tabs use the shared 4-column visual
  width, and every resulting range is a valid UTF-8 scalar-boundary range.
  A normal drag without Alt is left entirely to GtkTextView.
- **Ctrl + left click** — add a caret at the clicked character boundary.
- **Ctrl+Alt+Up / Ctrl+Alt+Down** (`win.add-caret-above`,
  `win.add-caret-below`) — add a caret (or repeat a single-line selection's
  visual columns) on the line above/below the primary caret.
- **Ctrl+Alt+R** (`win.remove-caret`) — remove the caret containing the
  primary insertion caret; the last caret is kept.
- **Clear Extra Carets** (`win.clear-carets`) — drop extra carets and any
  rectangular selection, keeping the native GTK selection.
- **Ctrl+Alt+Shift+Arrow keys** (`win.rect-select-up`,
  `win.rect-select-down`, `win.rect-select-left`, `win.rect-select-right`) —
  an accessible keyboard way to create and extend a rectangular selection.
  From a bare caret, the first horizontal step selects one column; the first
  vertical step starts a one-column block, and repeated steps extend the
  rectangle. Left/right resize the visual columns.
- **Escape**, an ordinary click, an arrow/Home/End/Page movement, or
  **Select All** ends the special selection and clears stale marks and overlay
  ranges.

## Editing and undo

While a special selection is active, printable characters, Return, Tab,
Backspace, Delete, Ctrl+C/X/V, and the Copy/Cut/Paste menu actions operate on
the active tab's live ranges. Clipboard paste distributes one line per caret
when the clipboard line count matches the caret count, otherwise it pastes the
whole text at every caret. Rectangular copy uses the shared tab-expanded,
padded column clipboard helper. Every operation is applied inside one native
buffer user action, so exactly one Undo restores the document.

A visible `rustpad-selection-overlay` text tag highlights the live ranges in
the view. It is view-only metadata and is never written to the file. Fold
state, bookmarks, and the overlay are likewise not part of the saved source.
Buffer changes from native typing, undo, or redo refresh the marks and clear
stale ranges when carets merge or the special selection ends.

When no special selection is active, the key and pointer controllers return
GTK's normal propagation. Return is wired to the advertised Edit > Smart
Newline action (preserving indentation and adding a closing bracket after an
opener); other native typing, the active GtkTextView input method, native
clipboard shortcuts, standard drag selection, and single-caret undo behavior
are unchanged. Typing, deletion, and clipboard operations on live ranges stay
in one native buffer user action, so one Undo restores the document.

Fold gutters expose a visible fold-control column in the left gutter; a
marker is drawn only on fold-header lines and shows an expanded or collapsed
glyph matching the live fold state. Only fold-header lines toggle on a gutter
click, and clicks below the document or on non-header lines do nothing.
Bookmark navigation reveals its destination line by scrolling the active view.
Neither fold state nor bookmark state is written to saved source.

## Theme preview

Choose **View → Theme → Preview Themes** to compare light and dark on the
same sample source. Each preview uses its own non-editable source buffer. Previewing
does not edit open documents and does not change the applied theme preference;
the user applies a choice through the existing theme actions, which continue
to update every open tab.

## Test coverage and limits

Release tests in `tests/releases/v02/mod.rs` drive a real open `Shell` window
through its window actions and the live selection controller for rectangular
editing, multiple-caret typing, line moves, folding, bookmarks, and theme
preview/switching. Focused tests live in the corresponding editor, appearance,
and wiring/selection modules.

Search input fixtures and their expected byte ranges live in
`fixtures/search/index.json` with usage and headless notes in
`fixtures/search/README.md`; they describe the T037 search/replace contract
without claiming a search UI exists yet.

Tests run under Xvfb through the shared `gtk_thread` helper. Xvfb verifies
widgets, buffer text, marks, tags, style schemes, actions, and undo behavior,
but it is not a physical desktop session. It does not measure desktop-pointer
automation, compositor behavior, or native input-method preedit/commit
interaction. Do not treat Xvfb passes as coverage of those physical desktop
or native IME paths. The existing `--self-test` and X11 acceptance behavior
remain available for the full release gate.
