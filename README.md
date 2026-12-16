<p align="center">
  <img src="resources/desktop/io.github.rustpad.RustPad.svg" width="100" height="100" alt="RustPad icon">
</p>

<h1 align="center">RustPad</h1>

<p align="center"><strong>A native Ubuntu text editor with built-in JSON/XML tools, project search and safe replace.</strong></p>
<p align="center">v0.3.0 · Rust · GTK 4 · GtkSourceView 5</p>
<p align="center">
  <a href="#what-you-can-do">Features</a> ·
  <a href="#build-and-install-on-ubuntu">Build and install</a> ·
  <a href="#keyboard-shortcuts">Keyboard shortcuts</a> ·
  <a href="#verification">Verification</a> ·
  <a href="#current-limitations">Limitations</a>
</p>

<p align="center">
  <img src="docs/images/rustpad-v0.1.png" width="960" alt="RustPad with settings.json and workspace.xml open in tabs, showing syntax-highlighted JSON with line numbers">
</p>

## What you can do

- **Work across files.** Open several files in tabs, drag to reorder them, and
  drop local files onto the tab bar. Line numbers, word wrap and zoom help with
  dense documents. Rectangular selections and multiple carets edit several
  ranges in one undo step; code folding, bookmarks, smart newline, line
  operations, syntax highlighting for JSON/XML/Rust and Light/Dark/Follow
  System themes (with a side-by-side preview) are built in.
- **Find in every scope.** The Find dialog (`Ctrl+F`), Replace dialog (`Ctrl+H`)
  and Find in Files (`Ctrl+Shift+F`) search the current **Selection**, the
  current **Document** (including modified buffers and untitled tabs), all
  **Open Tabs**, or a **Folder** tree. Find Next (`F3`) and Find Previous
  (`Shift+F3`) wrap inside the active scope. Literal search supports match
  case, whole word and Unicode-aware case folding: `I`/`i` match each other,
  while dotted `İ` and dotless `ı` match only themselves regardless of locale.
  Regex mode uses PCRE2 with UTF-8 and Unicode properties, named captures,
  multiline anchors and hard match, depth and heap work limits. Replacements
  expand `$0`, `$1`, `${1}`, `${name}`, `$name` and `$$`; invalid patterns or
  replacement templates are reported on the field and never edit a buffer.
- **Highlight matches and mark matching lines.** The active Find query paints
  every match in the current buffer with the `rustpad-search-match` overlay
  tag (visual only: text, dirty state and undo history are untouched) and
  refreshes as the query, options, scope or buffer change. **Edit > Mark All**
  (`win.search-mark-all`) reapplies all highlights, **Edit > Bookmark Matching
  Lines** (`win.search-bookmark-lines`) creates one search bookmark per line
  containing a match (deduplicated when a line has several matches), and
  **Edit > Clear Search Marks** (`win.search-clear-marks`) removes search
  overlays and search bookmarks. Search bookmarks are stored separately from
  manual bookmarks, so clearing search marks never removes user bookmarks, and
  buffer edits keep both overlays and search bookmark lines in sync. In
  **Selection** scope, highlights and search bookmarks are limited to the
  anchored selection, which follows edits; matches outside it are never marked.
- **Review before replacing.**
  - **Document and selection Replace All** are one undo transaction; text
    outside the selection is preserved.
  - **Open-tab Replace All** opens a per-tab preview with a checkbox for every
    matching tab. Cancelling leaves every buffer untouched; approving edits
    only the selected tabs; each modified tab has its own one-step undo.
    Tabs closed or edited after the search snapshot are skipped, and targets
    are identified by document id plus revision, never by display label.
  - **Folder Replace All** builds a read-only preview off the UI thread with
    per-file replacement counts and bounded before/after hunks. An explicit
    confirmation lets you choose individual files. Before each write the
    folder root identity, file device/inode, content fingerprint, encoding and
    open-buffer revision/dirty state are rechecked; changed, dirty, hard-linked,
    outside-root, binary, unsupported or oversized targets are skipped without
    modification. BOM, UTF-16 encodings, CRLF/CR/LF endings and permissions are
    preserved. Every changed file gets a verified original-byte backup in a
    private persistent state directory (`$XDG_STATE_HOME/rustpad/replace-backups`
    or `~/.local/state/rustpad/replace-backups`, mode `0700`) with an atomic
    `manifest.tsv`; the shell status and write reports show the backup location
    and per-file outcome, and backups can be restored from the manifest.
- **Results you can trust.** Search hits stream into the results panel in
  bounded batches with progress and Cancel. Repeated basenames are
  disambiguated for display while full paths or document versions stay the row
  identity. Activating a row opens the file or switches tab and selects the
  exact UTF-8 byte range; hits whose file changed or whose document revision
  was edited are marked stale and never redirected. A cancelled search cannot
  publish into the next panel.
- **Format where you're editing.** Pretty-print, minify or validate JSON and XML
  in the selection or the whole tab, including untitled tabs. One Undo reverses
  a formatting edit. Invalid input stays intact and RustPad reports its line
  and column. JSON literal tokens and XML mixed content are preserved.
- **Save with confidence.** RustPad preserves supported byte-order marks and
  line endings, uses atomic file replacement, and offers Save, Discard or
  Cancel when closing with unsaved changes. Save All reports failed files and
  keeps their buffers dirty.

## Build and install on Ubuntu

These steps target **Ubuntu 24.04 LTS**. They work on a system where `cargo` is
not installed yet.

1. Install the native build dependencies:

   ```bash
   sudo apt update
   sudo apt install build-essential pkg-config libgtk-4-dev libgtksourceview-5-dev curl git
   ```

2. Install the official stable Rust toolchain if `cargo` is missing. Follow the
   official instructions at
   [rust-lang.org/tools/install](https://www.rust-lang.org/tools/install):

   ```bash
   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
   source "$HOME/.cargo/env"
   cargo --version
   ```

   `source "$HOME/.cargo/env"` adds `$HOME/.cargo/bin` to the current shell's
   `PATH`; a newly opened terminal also loads it from your shell profile. If
   `cargo` is still not found, run `export PATH="$HOME/.cargo/bin:$PATH"`.

3. Clone and build the release binary:

   ```bash
   git clone https://github.com/okanburcak/rustpad.git
   cd rustpad
   cargo build --locked --release --bin rustpad
   ```

4. Optional: install the executable on your `PATH`. The desktop entry uses
   `Exec=rustpad %F`, so `rustpad` must be found on `PATH`:

   ```bash
   install -Dm755 target/release/rustpad "$HOME/.local/bin/rustpad"
   # Make sure $HOME/.local/bin is on PATH (Ubuntu login sessions normally add it).
   # Alternatively: sudo install -Dm755 target/release/rustpad /usr/local/bin/rustpad
   ```

5. Install the supplied icon and application-menu shortcut from the checked-in
   resources:

   ```bash
   install -Dm644 resources/desktop/io.github.rustpad.RustPad.svg \
     "$HOME/.local/share/icons/hicolor/scalable/apps/io.github.rustpad.RustPad.svg"
   install -Dm644 resources/desktop/io.github.rustpad.RustPad.desktop \
     "$HOME/.local/share/applications/io.github.rustpad.RustPad.desktop"
   ```

   The icon is `resources/desktop/io.github.rustpad.RustPad.svg`, installed
   under the theme name `io.github.rustpad.RustPad`. The menu shortcut
   `io.github.rustpad.RustPad.desktop` appears as **RustPad** in Ubuntu's
   application menu, opens files passed to it (`%F`), and registers text,
   JSON and XML MIME types.

You can also run `./target/release/rustpad` directly. Pass file paths to open
them in tabs, quoting names containing spaces:

```bash
./target/release/rustpad "İstanbul notes.txt" settings.json
```

More Ubuntu build notes and headless test details are in
[docs/ubuntu.md](docs/ubuntu.md).

## Keyboard shortcuts

The shortcut column reflects the shell command registry and native text-view
bindings. `win.<action>` is the shared action used by menus, toolbar buttons
and key shortcuts.

### Search

| Action | Shortcut |
| --- | --- |
| Find… (`win.find`) | `Ctrl+F` |
| Find Next (`win.find-next`) | `F3` |
| Find Previous (`win.find-previous`) | `Shift+F3` |
| Replace… (`win.replace`) | `Ctrl+H` |
| Find in Files… (`win.find-in-files`) | `Ctrl+Shift+F` |
| Mark All (`win.search-mark-all`) | Edit menu (no default shortcut) |
| Bookmark Matching Lines (`win.search-bookmark-lines`) | Edit menu (no default shortcut) |
| Clear Search Marks (`win.search-clear-marks`) | Edit menu (no default shortcut) |

Inside the Find dialog: `Enter`/`F3` finds next, `Shift+Enter`/`Shift+F3`
finds previous, `Alt+Enter` finds all, `Ctrl+Alt+Enter` (or `Ctrl+Enter` in the
replacement field) replaces all, `Alt+R` toggles regex, `Alt+C` match case,
`Alt+W` whole word, `Alt+M` multiline, `Alt+S` cycles scope, `Up`/`Down` recall
history, `Ctrl+Shift+Delete` clears history, and `Escape` closes the dialog and
returns focus to the editor.

### Editor and window

| Action | Shortcut |
| --- | --- |
| New tab | `Ctrl+N` |
| Open files | `Ctrl+O` |
| Save | `Ctrl+S` |
| Save As | `Ctrl+Shift+S` |
| Close tab | `Ctrl+W` |
| Quit | `Ctrl+Q` |
| Undo / Redo | `Ctrl+Z` / `Ctrl+Shift+Z` (native text view) |
| Cut / Copy / Paste / Select All | `Ctrl+X` / `Ctrl+C` / `Ctrl+V` / `Ctrl+A` (native) |
| Indent / Outdent | `Ctrl+]` / `Ctrl+[` |
| Toggle comment | `Ctrl+/` |
| Duplicate line | `Ctrl+Shift+D` |
| Move line up / down | `Ctrl+Shift+Up` / `Ctrl+Shift+Down` |
| Add caret above / below | `Ctrl+Alt+Up` / `Ctrl+Alt+Down` |
| Remove caret | `Ctrl+Alt+R` |
| Rectangular (column) select | `Alt`+left-drag with the mouse, or `Ctrl+Alt+Shift+Arrow` keys as the keyboard fallback |
| Toggle fold | `Ctrl+.` |
| Toggle bracket matching | `Ctrl+Alt+B` |
| Toggle whitespace | `Ctrl+Alt+W` |
| Toggle bookmark | `Ctrl+F2` |
| Next / previous bookmark | `Ctrl+F3` / `Ctrl+Shift+F3` |
| Pretty-print JSON/XML | `Ctrl+Alt+F` |
| Minify JSON/XML | `Ctrl+Alt+M` |
| Validate JSON/XML | `Ctrl+Alt+V` |
| Toggle syntax highlighting | `Ctrl+Alt+H` |
| Zoom in / out / reset | `Ctrl++` / `Ctrl+-` / `Ctrl+0` |

## Verification

RustPad v0.3.0 keeps the v0.1 and v0.2 release suites and adds T051 live
release tests in [tests/releases/v03/mod.rs](tests/releases/v03/mod.rs), run
through `crates/app/tests/release_v03.rs`:

- `t051_live_selection_and_regex` — real shell shortcuts, selection-scoped
  literal navigation, regex Replace All with captures and one-step undo,
  invalid pattern/replacement field errors and Escape focus restore.
- `t051_live_open_tab_snapshots` — searches modified saved/unnamed buffers
  across open tabs, shows grouped results, jumps to a match in the right tab,
  marks edited tabs stale without revealing them, and reruns Document scope.
- `t051_live_open_tab_replacement_preview` — cancelling the per-tab preview
  changes no buffer; approving only two of three tabs edits just those tabs;
  each modified tab undoes independently.
- `t051_live_find_in_files` — nested-folder Find in Files, binary skip
  reporting, exact hit activation, invalid regex error and missing-folder
  error status.
- `t051_live_folder_replace_safety` — regex preview with expanded captures,
  cancel without writes, per-file deselection, stale on-disk and dirty-tab
  skips, CRLF/BOM preservation, private backup directory, status and report
  totals, manifest recovery and exact original-byte restoration.
- `t051_live_single_match_wraparound` — repeated F3 and Shift+F3 wrap to the
  only literal or zero-width regex match instead of reporting no matches.
- `t051_live_search_marks_actions` — Find All highlights matches with the overlay tag,
  the three Edit search-mark commands are registered and handled, matching
  lines are bookmarked, edits refresh overlays/bookmarks, query and scope
  changes refresh or clear them, and Clear Search Marks leaves text untouched.
- `t051_live_selection_scoped_search_marks` — with only the middle of three
  matching lines selected in Selection scope, Find All, Mark All and Bookmark
  Matching Lines never highlight or bookmark the lines outside the selection,
  also after an edit moves the scope; manual bookmarks stay separate.

The T042/T050 reference corpus under [fixtures/search/](fixtures/search/) is
verified without modifying checked-in fixtures; large stress trees are generated
only in temporary directories. The earlier T047 preview, T048 safe folder
writer and T044 open-tab model unit tests remain in the workspace. The full
pipeline is [scripts/ci/check.sh](scripts/ci/check.sh) (also run by
[.github/workflows/ci.yml](.github/workflows/ci.yml)): formatting, Clippy with
warnings denied, workspace tests under Xvfb, release build, the `--self-test`
probe and the GTK prototype probe.

```bash
sudo apt install xvfb xauth dbus-x11
bash scripts/ci/check.sh
```

Headless GTK tests validate widgets, buffers, marks, tags, style schemes,
actions, confirmations, real temporary-folder storage and undo behaviour on the
dedicated GTK thread. They are not a physical desktop session.

## Current limitations

- Xvfb tests do not cover physical desktop pointer automation, compositor
  behaviour, native input-method (IME) preedit/commit interaction, or the
  native Save As file chooser. Those still need hands-on testing on a real
  desktop.
- Find results and the results panel update on explicit actions (Find
  Next/Previous/All, Replace); typing in the dialog refreshes in-buffer match
  overlays, but the results panel itself is still populated only when an
  explicit search action runs. Search-created line bookmarks are kept
  separately from manual bookmarks and do not yet have their own navigation
  shortcut.
- Folder search and preview use the default walker policy from the UI: hidden
  files are excluded, symlinked directories are not followed, duplicate paths
  are removed, and files larger than 8 MiB (or binary/invalid-encoding files)
  are skipped with diagnostics. Filter controls for those options are not
  exposed in the dialog.
- Folder Replace All is a disk operation with backups, not part of the per-tab
  in-memory undo history. Restoring backups is available through the manifest
  and `rustpad_search::replace_files` API/tests; there is no in-app Restore
  button yet. Files open with unsaved changes and hard-linked files are always
  skipped, and symlink targets outside the selected root are refused.
- Open-tab Replace All review selects whole tabs (all planned edits in that tab)
  rather than individual matches within a tab.
- Regex matching is PCRE2 with UTF-8/Unicode properties and enforced work
  limits; a pathological pattern reports a work-limit error (or is excluded
  from a folder preview) rather than running without bound. Multi-scalar
  literal case folds such as `ß`/`ss` are not applied.

See [docs/ubuntu.md](docs/ubuntu.md), [docs/selection.md](docs/selection.md),
[fixtures/search/README.md](fixtures/search/README.md) and
[docs/engine.md](docs/engine.md) for implementation and verification details.
