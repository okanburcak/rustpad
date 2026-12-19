<p align="center">
  <img src="resources/desktop/io.github.rustpad.RustPad.svg" width="100" height="100" alt="RustPad icon">
</p>

<h1 align="center">RustPad</h1>

<p align="center"><strong>A native Ubuntu text editor with recovery, encodings, split views, customization and built-in developer tools.</strong></p>
<p align="center">v1.0.1 · Rust · GTK 4 · GtkSourceView 5 · Ubuntu 24.04 LTS amd64</p>
<p align="center">
  <a href="#what-you-can-do">Features</a> ·
  <a href="#build-and-install-on-ubuntu">Build and install</a> ·
  <a href="#keyboard-shortcuts">Keyboard shortcuts</a> ·
  <a href="#verification">Verification</a> ·
  <a href="docs/performance/roadmap.md">Performance roadmap</a> ·
  <a href="#current-limitations">Limitations</a>
</p>

<p align="center">
  <img src="docs/images/rustpad-v0.1.png" width="960" alt="RustPad with settings.json and workspace.xml open in tabs, showing syntax-highlighted JSON with line numbers">
</p>

## What changed in v1.0.1

The large-file viewer keeps the selected match when another widget takes X11 PRIMARY ownership. The latest search result is reported after its GTK frame is drawn. Navigation errors appear in the search bar.

## What changed in v1.0

RustPad v1.0 is the first Ubuntu release of the complete desktop editor. It
keeps every v0.1–v0.6 editing, recovery, encoding, search, formatting,
log-following, split-view and developer-tool feature and adds:

- **Versioned preferences.** `$XDG_CONFIG_HOME/rustpad/settings.toml` (or
  `~/.config/rustpad/settings.toml`) stores schema version 1 TOML. Loading is
  read-only: an invalid file stays byte-identical on disk until you
  deliberately save a repair, while compatible unknown fields and comments
  survive a deliberate save. The Preferences window previews theme, font,
  editor view, shortcut and toolbar changes live and cancels them reversibly.
  You can set the language for new tabs, choose which built-in formatters run,
  and opt into trimming trailing whitespace or adding a missing final newline
  when saving.
  Base shortcuts and the default toolbar stay usable on a fresh or partially
  migrated profile. See [Preferences](docs/user/preferences.md).
- **Custom shortcuts and toolbar.** Rebind, clear or reset actions with
  conflict and Ubuntu/GNOME desktop-reservation checks, and hide, reorder or
  reset toolbar buttons without removing menu or shortcut access. See
  [Keyboard shortcuts](docs/user/shortcuts.md).
- **Macros.** Record, name, save and replay supported built-in editor commands.
  One replay run is one Undo step; replay checks the active document, refuses
  read-only documents and the large-file viewer placeholder, and observes
  cancellation. See [Macros](docs/user/macros.md).
- **Configured user commands.** `[[tools.commands]]` entries launch only from
  the explicit Tools > User Commands action, pass every argument directly as
  one argv element without a shell, expand `{file}`/`{dir}` inside one
  argument, and bound output, runtime and cancellation. See
  [User commands](docs/user/user-commands.md).
- **Optional extension host.** Protocol 1.0 extensions are off by default and
  grant no capabilities until explicitly enabled. Capability checks, versioned
  commands, document revision checks and worker-thread timeouts/cancellation
  keep failures away from the GTK thread while all default functions remain
  intrinsic. See [Extensions](docs/user/extensions.md).
- **Ubuntu packaging and signed APT publishing.** Build a reproducible
  `rustpad_1.0.1_amd64.deb` with `/usr/bin/rustpad`, the desktop launcher,
  scalable icon, runtime dependencies and build identity; publish with
  `apt-ftparchive` and GnuPG into a flat repository with relative package
  paths and a scoped `Signed-By` key. Removing or purging the package preserves
  user preferences, sessions, drafts and documents. See
  [Installation on Ubuntu](docs/user/installation.md),
  [Packaging](docs/contributing/packaging.md) and the
  [v1.0.1 release evidence](docs/releases/v10.md).

## What changed in v0.6.0

RustPad v0.6 adds a bounded performance path for large documents while keeping
the existing editor path and all v0.1–v0.5 behavior for ordinary files. Files
above the default 8 MiB viewer threshold (measured from metadata before a
complete file read) open in a clearly labelled read-only virtualized viewer:
only the visible lines live in the GTK buffer, line jumps and scrolling use
bounded indexing work, Copy keeps exact original-file offsets across read
windows (including CRLF and UTF-8 scalar boundaries), and large files are kept
in the workspace/session state without ever entering the recovery journal.
The viewer has a cancellable streaming search bar with a documented bounded
query model; unsupported regex patterns are explained in the UI and never
silently rewritten. Open, startup paths, file drops, recent files and folder-panel opens use the
same file-size policy. Ordinary files over 256 KiB load in the background.
The status area shows progress and the active budgets. The shared Cancel
button stops background opens and searches and pauses viewer indexing. The v0.6 verification method,
fixture definitions, targets/misses and recorded evidence are in
[docs/performance/v0.6-verification.md](docs/performance/v0.6-verification.md).

When a watched file crosses the viewer threshold, RustPad waits for its size to settle before switching a clean tab to the read-only viewer. A tab with unsaved edits keeps its text and shows the file-change dialog. Use **Reload** in the large-file viewer if the source changes after opening.

The v0.5.1 fixes remain: diff source links select the requested line after GTK
finishes switching tabs (rechecking the revision before applying the
selection), and text tools keep replacement text selected on X11.

## What you can do

- **Open very large files safely.** Files above the configurable viewer
  threshold (8 MiB default) open read-only in a virtualized viewer that shows
  only the visible viewport. Scroll, use **Edit > Go to Line…** (`Ctrl+G`) or
  the bounded search bar; **Copy** returns exact original bytes across
  read-window boundaries, and **Find/Find Next/Find Previous** route to the
  viewer. Large-file search supports literal queries (match case optional) and
  bounded regular expressions (literals, `.`, classes, groups, alternation,
  anchors, `\b`, bounded `?`/`{m,n}` repeats); unbounded `*`, `+`, `{m,}`,
  lookaround, backreferences, `\K`/`\R`/`\X`, verbs and empty-matching
  patterns are rejected with a reason instead of being rewritten. Large-file tabs
  are restored with the session. The viewer keeps a bounded GTK buffer for the
  visible text and the recovery journal stores no viewer contents.
  Ordinary small files open in the editable buffer.
- **See background work and budgets.** The status area shows loading/search
  progress, a single **Cancel** button that stops background opens, searches
  and large-file work together, and the active worker/queue/open/search/window
  budgets. Per-tab rendering budgets pause syntax highlighting, folding, word
  wrap and match overlays on large or pathological content and restore them
  automatically for the next small document.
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
- **Use the developer tools.** The **Tools** menu adds SQL format/minify/validate
  (preserving comments, quotes and placeholders), sort/clean lines with their
  original line endings, Base64 and URL component/form encoding and strict
  decoding, Unix timestamp conversion, UUID v4 generation and copy-only batches,
  a read-only JSON tree with duplicate-key occurrence navigation and per-node
  expand/collapse controls, a read-only tab diff and external-change comparison
  driven by one immutable change model with Previous/Next change navigation and
  revision-checked source links, a temporary numbered log-filter preview with
  match tags reachable from **Tools > Follow Log**, local unverified JWT
  inspection, and asynchronous streaming SHA-256 / CRC-32 checksums with
  explicit **Editor text (UTF-8 bytes)** versus **Raw file bytes** labels.
  Every tool works from the selection when present (otherwise the document),
  preserves untouched bytes and line endings, reports validation errors without
  editing, and applies a reversible edit as one native Undo step. Read-only
  tools stay available on protected documents; mutating tools refuse them.
  Parameterized choices (URL mode, checksum algorithm/input mode, timestamp
  direction/unit/fixed offset, UUID batch) are available from **Tools > Tool
  Options** and the visible **Tools > Timestamp Options…** window. Raw-file
  hashing streams on a worker thread and discards a result if its requested
  document was closed or rebound to another path. Generic read-only output
  previews clear their buffer on close, so a later reopening starts fresh.
- **Inspect tokens and digests locally.** JWT inspection is entirely local and
  read-only: it labels every decoded view **Unverified**, never verifies or
  trusts signatures, and keeps the token and decoded contents out of logs,
  telemetry, document edits, navigation history, session state and files.
  Checksum results use published test vectors and never write files.
- **Save with confidence.** RustPad preserves supported byte-order marks and
  line endings, uses atomic file replacement, and offers Save, Discard or
  Cancel when closing with unsaved changes. Save All reports failed files and
  keeps their buffers dirty. **File > Reopen Closed File** (`Ctrl+Shift+T`)
  reopens the most recently closed file, and **File > Open Recent** lists
  recent files with **Clear Recent Files** and **Remove Missing Recent Files**
  commands; the recent list persists in the private profile.
- **Browse a folder workspace.** The **Folder Panel** shows a lazy,
  bounded folder tree beside the tabs, with refresh, reveal-active-file,
  hidden-file toggle and open-in-tab actions. **View > Open Folder…** changes
  the panel root through a native folder chooser. **View > Folder Panel**
  hides or shows the whole sidebar. RustPad restores the folder and panel
  visibility on the next launch.
- **Recover your session.** RustPad keeps a private session profile
  (`$XDG_STATE_HOME/rustpad` or `~/.local/state/rustpad`) with a single-writer
  lease, atomic workspace state and a crash-safe draft journal. Background
  writers persist tab/view state separately from dirty text revisions without
  blocking the GTK thread. Confirmed snapshots survive forced termination and
  damaged records fall back to the newest valid revision while keeping damaged
  bytes quarantined. History is bounded by revisions/bytes and saved revisions
  move into bounded backups. Named and untitled tabs, active tab, caret,
  selection, scroll, language, bookmarks and each tab's own split direction,
  divider position and pane views restore; clean tabs
  restore only when their files are available, while unavailable clean tabs
  are parked and remembered. v0.1 sessions are read on upgrade without changing
  the old file. If a dirty file changed externally, both the current disk copy
  and the recovered draft open and recovery content stays until saved or
  deliberately discarded (closing a recovered dirty tab and choosing Discard
  removes its journal record).
- **Keep exact bytes and choose encodings.** Files opened and saved unchanged
  preserve exact bytes, including BOMs, CRLF/CR/LF/mixed endings and missing
  final newlines. Explicit controls support UTF-8, UTF-16 LE/BE, Windows-1254
  (Turkish), Windows-1252, ISO-8859-9 and ISO-8859-1. Open with encoding
  decodes an unopened file with a chosen codec; Reopen with encoding reloads
  the current file; Save with encoding converts on the next save; BOM and
  line-ending commands are separate. Clean tabs remember their encoding in the
  session state so Windows-1254 and other BOM-less files restore without
  parking. Unrepresentable input is reported with every offending character, no
  write, no buffer change and no damage to undo history.
- **Trust external changes.** One shared watcher per document distinguishes
  editor self-saves from external modifications, follows clean renames and
  auto-reloads clean external edits. Dirty tabs, deletions and unreadable
  updates keep both versions behind one conflict prompt per document
  (Compare, Keep Local, Reload Disk or Cancel). Save, Save As and replacement
  paths recheck the current file before writing; a changed or appeared target
  is blocked instead of overwritten. Read-only documents refuse every mutating
  path including paste, cut, undo/redo, formatting, encoding conversion,
  Save/Save As, per-document Replace All, open-tab Replace All and folder
  replacement, and read-only files on disk open guarded.
- **Use split views and follow logs.** Horizontal and vertical splits show one
  document in two panes with a shared buffer, undo history, watcher, encoding
  state and journal record, while each pane keeps its own cursor, selection and
  scrolling. Follow Log opens a read-only live view that is bounded by lines
  and bytes, cancellable with Pause/Resume/Stop, holds incomplete UTF-8
  sequences until completed instead of showing replacement characters, and
  resets cleanly on rotation, truncation or atomic replacement. Following is
  refused while the tab has unsaved changes, and File > Read-Only Mode cannot
  make a followed tab editable until following is stopped. Stop Following
  keeps the shown text as an editable frozen snapshot. If that view still
  matches the whole file, the tab stays attached to the file. If it differs
  (for example, only the newest lines of a long log were kept, or the log grew
  or rotated), the snapshot becomes an unsaved untitled tab that is no longer
  linked to the log or its watcher. Save asks for a new file name, so the
  original log is never overwritten with a partial tail. After a crash, the
  snapshot is recovered as an untitled draft, not as the log file.

## Build and install on Ubuntu

### Install the Ubuntu package (v1.0.1)

The release package is verified on Ubuntu 24.04 LTS (amd64). Download
`rustpad_1.0.1_amd64.deb` and `SHA256SUMS` into the same directory from the
[RustPad v1.0.1 release](https://github.com/okanburcak/rustpad/releases/tag/v1.0.1):

```bash
sudo apt update
sha256sum --ignore-missing -c SHA256SUMS && sudo apt install ./rustpad_1.0.1_amd64.deb
```

APT installs `/usr/bin/rustpad`, the `io.github.rustpad.RustPad` application
menu entry, its scalable icon and the runtime dependencies (`libgtk-4-1` and
`libgtksourceview-5-0`). Launch **RustPad** from the Ubuntu application menu or
open files from a terminal; paths with spaces and Turkish characters work:

```bash
rustpad "İstanbul notes.txt" settings.json
```

APT upgrades replace the program, launcher and icon while preserving
preferences, sessions, drafts and documents. Removal and purge also keep your
user data.

```bash
sudo apt remove rustpad    # removes the program and launcher
sudo apt purge rustpad     # also removes package metadata; user data stays
```

Publishing a signed APT repository is optional. For package installation
and signed repository setup, see [docs/user/installation.md](docs/user/installation.md),
[docs/contributing/packaging.md](docs/contributing/packaging.md) and
[docs/development-apt.md](docs/development-apt.md). The desktop entry and icon
are also available in `resources/desktop/` for manual installs.

### Build from source

These steps target **Ubuntu 24.04 LTS**. They work on a system where `cargo` is
not installed yet.

1. Install the native build dependencies:

   ```bash
   sudo apt update
   sudo apt install build-essential pkg-config libgtk-4-dev libgtksourceview-5-dev libxtst6 curl git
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
   git clone --branch v1.0.1 https://github.com/okanburcak/rustpad.git
   cd rustpad
   cargo build --locked --release --bin rustpad
   ```

   To build the Ubuntu package from that verified executable:

   ```bash
   scripts/package-deb/build.sh --binary target/release/rustpad --version 1.0.1 --output-dir dist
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

### Developer tools

The original v0.1 formatter actions remain in the first Tools section with
their existing shortcuts. Additional tools are grouped below them.

| Action (`win.<action>`) | Shortcut | Behavior |
| --- | --- | --- |
| Format JSON/XML (`pretty-print`) | `Ctrl+Alt+F` | Format JSON or XML in the selection or whole document |
| Minify JSON/XML (`minify`) | `Ctrl+Alt+M` | Minify JSON or XML |
| Validate JSON/XML (`validate`) | `Ctrl+Alt+V` | Validate without editing |
| Format SQL (`sql-format`) | `Ctrl+Alt+S` | Pretty-print SQL tokens; preserves comments, quotes, placeholders and BOM |
| Minify SQL (`sql-minify`) | `Ctrl+Alt+Shift+S` | Compact SQL while keeping comments safe |
| Validate SQL (`sql-validate`) | `Ctrl+Alt+Shift+V` | Tokenize and balance-check SQL without editing |
| Sort Lines Ascending / Descending (`sort-lines-ascending`, `sort-lines-descending`) | `Ctrl+Alt+A` / `Ctrl+Alt+Shift+A` | Stable content sort; line endings keep their positions |
| Remove Duplicate Lines (`remove-duplicate-lines`) | Tools menu | Keep the first occurrence of each line |
| Remove Empty Lines (`remove-blank-lines`) | Tools menu | Remove empty and whitespace-only lines |
| Encode / Decode Base64 (`base64-encode`, `base64-decode`) | `Ctrl+Alt+E` / `Ctrl+Alt+Shift+E` | Canonical padded Base64; rejects invalid syntax, binary and non-UTF-8 output |
| URL Encode / Decode (`url-encode-component`, `url-encode-form`, `url-decode-component`, `url-decode-form`) | `Ctrl+Alt+U` / `Ctrl+Alt+Y` and `Ctrl+Alt+Shift+U` / `Ctrl+Alt+Shift+Y` | Strict RFC 3986 component and form modes; literal plus/space stay distinct |
| Epoch to Timestamp / Timestamp to Epoch (`timestamp-epoch-to-timestamp`, `timestamp-timestamp-to-epoch`) | `Ctrl+Alt+Shift+C` / `Ctrl+Alt+Shift+T` | UTC conversion; ambiguity reports both units and opens the visible timestamp options, never guessing |
| Timestamp Options (`timestamp-options`) | Tools menu | Visible direction, explicit seconds/milliseconds unit, UTC or fixed `±HH:MM` offset controls; invalid offsets and `AmbiguousUnit` never edit |
| Insert UUID / Copy UUID (`uuid-insert`, `uuid-copy`) | `Ctrl+Alt+G` / `Ctrl+Alt+Shift+G` | Crate system-random UUID v4; insert is one Undo, copy never edits |
| Checksum Editor SHA-256 / CRC-32 (`checksum-editor-sha256`, `checksum-editor-crc32`) | `Ctrl+Alt+K` / `Ctrl+Alt+Shift+K` | Hash exact UTF-8 bytes of the selection or document; label says **Editor text (UTF-8 bytes)** |
| Checksum Raw File SHA-256 / CRC-32 (`checksum-file-sha256`, `checksum-file-crc32`) | `Ctrl+Alt+J` / `Ctrl+Alt+Shift+J` | Stream the current file's bytes read-only off the GTK thread; label says **Raw file bytes**; stale document/path completions are discarded |
| Inspect JWT (`jwt-inspect`) | `Ctrl+Alt+I` | Local, read-only, explicitly **Unverified** header/payload inspection; signature not checked; closing the preview clears its buffer |
| JSON Tree (`json-tree`) | `Ctrl+Alt+P` | Read-only tree preview; duplicate keys are numbered, expandable nested nodes have real toggle controls, and clicking a row selects that exact source occurrence |
| Compare Tabs (`diff-tabs`) | `Ctrl+Alt+Shift+N` | Read-only side-by-side line comparison of the current tab and the next open tab with Previous/Next change controls and source line links |
| Compare with External Change (`compare-external`) | `Ctrl+Alt+Shift+D` | Read-only line diff against the retained external version of a pending conflict; only live document sources are linked and stale revisions are rejected |
| Filter Log (`filter-log`) | `Ctrl+Alt+Shift+L` | Temporary numbered preview with include/exclude literal or PCRE2 patterns and highlighted match tags; also under **Tools > Follow Log** while following |

The **Tools > Tool Options** submenu exposes parameterized commands for URL
encoding/decoding modes (`win.url-encode::component`, `::form`, etc.), checksum
input/algorithm choices (`win.checksum::text-sha256`, `::file-crc32`, etc.),
explicit timestamp conversions (`win.timestamp-convert::epoch-seconds-utc`,
timestamps in milliseconds, fixed-offset forms such as
`epoch:seconds:+03:00` and `timestamp:auto:-05:30`), and UUID batches
(`win.uuid-batch::insert-5`, `::copy-5`, or a direct target such as
`insert:4:simple:comma-space`). The separate **Tools > Timestamp Options…**
window exposes the same explicit unit and fixed-offset choices as visible
controls.

Examples:

```text
JSON tree:        {"tag":"a","tag":"b"}          -> rows "tag" (1 of 2), "tag" (2 of 2)
URL component:    a b+c & d                      -> a%20b%2Bc%20%26%20d
URL form:         a b+c & d                      -> a+b%2Bc+%26+d
Base64:           "abc"                          -> "YWJj"
Timestamp:        1700000000.500 (seconds UTC)   -> 2023-11-14T22:13:20.500Z
Timestamp fixed:  1700000000 (seconds +03:00)    -> 2023-11-15T01:13:20+03:00
SHA-256("abc"):   ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad
CRC-32("abc"):    352441c2
UUID batch:       4 simple UUIDs comma+space     -> one Undo restores the original text
```

### Session, encodings, views and files

These commands are available from the menu bar using the same `win.*` actions
(except Reopen Closed File, they have no default keyboard accelerators yet):

| Menu path | Action | Behavior |
| --- | --- | --- |
| **File > Reopen Closed File** | `win.reopen-closed` | Reopen the most recently closed available file (also `Ctrl+Shift+T`) |
| **File > Open Recent >** file name | `win.recent-file-<n>` | Open the nth recent file and move it to the front of the list |
| **File > Clear Recent Files** | `win.clear-recents` | Clear the persisted recent-file list |
| **File > Remove Missing Recent Files** | `win.remove-missing-recents` | Forget recent entries whose files are unavailable |
| **View > Folder Panel** | `win.workspace-toggle` | Hide or show the folder workspace panel |
| **View > Open Folder…** | `win.workspace-open-folder` | Choose and persist a new root folder for the folder panel |
| **View > Refresh Folder** / **Reveal Active File** / **Toggle Hidden Files** | `win.workspace-refresh` / `win.workspace-reveal-active` / `win.workspace-toggle-hidden` | Reload the tree, select the active tab's file, or show dot-files |
| **File > Encoding > Open with Encoding >** encoding (`UTF-8`, `UTF-16 LE/BE`, `Windows-1254`, `Windows-1252`, `ISO-8859-9`, `ISO-8859-1`) | `win.open-with-encoding` (string encoding) | Choose and open a file with the selected codec |
| **File > Encoding > Reopen with Encoding >** encoding (`UTF-8`, `UTF-16 LE/BE`, `Windows-1254`, `Windows-1252`, `ISO-8859-9`, `ISO-8859-1`) | `win.reopen-with-encoding` (string encoding) | Reload the current file from disk with the chosen codec |
| **File > Encoding > Save with Encoding >** encoding | `win.convert-encoding` (string: `windows-1254`, `utf-8`, ...) | Set the save encoding for the current document; refuses unrepresentable text |
| **File > Encoding > Byte Order Mark >** **With BOM** / **Without BOM** | `win.set-bom` (`on`/`off`) | Add or remove a Unicode BOM for the next save |
| **File > Encoding > Line Endings >** **Unix (LF)** / **Windows (CRLF)** | `win.set-line-ending` (`lf`/`crlf`) | Convert line endings as one undoable edit |
| **File > Read-Only Mode** | `win.toggle-read-only` | Toggle the read-only guard for all views of the document |
| **Edit > Go to Line…** | `win.goto-line` (`Ctrl+G`) | Move to a line in an ordinary document, or bounded-scroll a large-file viewer into the requested line. A rejected entry (not a number, zero or past the end) is explained in the dialog and stays focused and fully selected, unchanged, for correction |
| **Large-file viewer search bar** | buttons / `Ctrl+F`, `F3`, `Shift+F3` | Bounded literal or supported regex search over the read-only file, Next/Previous jump in original byte offsets, and Cancel stops the worker; Replace is refused in the read-only viewer |
| **View > Split >** **Split Horizontally** / **Split Vertically** | `win.split-horizontal` / `win.split-vertical` | Open two independent views of the current document |
| **View > Split >** **Close Split** / **Close Pane** | `win.close-split` / `win.close-pane` | Close the split or focused pane |
| **Tools > Follow Log >** **Follow Log** / **Pause Following** / **Resume Following** / **Stop Following** / **Filter Log…** | `win.follow-log` / `win.follow-pause` / `win.follow-resume` / `win.follow-stop` / `win.filter-log` | Follow the current log file read-only, pause/resume/stop, or open the temporary read-only Filter Log preview from the followed snapshot; stopping on a partial or changed view leaves an untitled snapshot that needs Save As |

## Verification

RustPad v0.6.0 keeps the v0.1–v0.5 release suites and adds the T091 live
performance/large-file tests in [tests/releases/v06/mod.rs](tests/releases/v06/mod.rs),
run through `crates/app/tests/release_v06.rs` and the library test target:

- `t091_live_async_open_cancellation` — cancels an in-flight ordinary async
  open with the shared Cancel and checks progress cleanup, counters and
  placeholder removal; opens a small file with exact CRLF/UTF-8 content;
  checks a decoder error preserves existing buffers; closes a tab while its
  open is in flight without a late update.
- `t091_live_large_view_navigation_and_copy` — drives launch/file-drop through
  the policy before a complete read, verifies the read-only virtualized viewer
  and bounded GTK buffer, uses Go to Line through the real action/dialog with
  bounded indexing work, copies an exact cross-window CRLF/UTF-8 selection in
  original offsets, routes Select All, and opens/restores a default-threshold
  large session tab without journaling its contents.
- `t091_live_large_search_jump_and_cancellation` — rejects and explains an
  unsupported regex before reading, completes a literal streaming search over
  small windows with original-offset hits, routes Find/Next/Previous to the
  viewer, cancels through both viewer and shared Cancel buttons, and discards
  stale hits after file replacement.
- `t091_live_edit_budgets_restore_small_file` — checks paused rendering/edit
  budgets and read-only refusal on an ordinary large file, verifies the next
  small JSON file restores editable defaults, formatting and one-step Undo,
  and verifies small-file defaults and search after large-viewer work with no
  disk changes.

Additional fix-21 regressions reject decoded U+0000 in the sync and async
editable open paths, watched reload conflicts and their dialogs, Reopen with
Encoding, and recovery reads without losing unsaved text or changing the
original bytes; UTF-16 files whose raw bytes contain zero bytes still open
because the check runs on decoded text.

RustPad v1.0.1 keeps those v0.1–v0.6 release suites and adds the T103 live
v1.0 suite in [tests/releases/v10/mod.rs](tests/releases/v10/mod.rs): live
preferences preview/cancel/apply/restart, theme/shortcut/toolbar previews,
macro replay and configured user commands, extension enable/invoke/disable
with capability and revision checks, and the normal deferred startup path.
The release regression matrix in
[tests/release_matrix/mod.rs](tests/release_matrix/mod.rs) and the manual
[release-regression checklist](docs/qa/release-regression-checklist.md) cover a
fresh profile, an existing profile and a clean Ubuntu desktop install/upgrade/
removal. Release evidence, build identity, package checksum recording and
known limits are in [docs/releases/v10.md](docs/releases/v10.md).

The [Ubuntu benchmark comparison](docs/performance/performance-comparison.md)
records cold and warm timings, memory use, which candidate launches use the
asynchronous editable path or the read-only viewer, and which targets the
release met. The [verification notes](docs/performance/v0.6-verification.md)
describe the fixtures, the `benchmarks/runner/compare.py` formatter and how to
repeat the measurements. Startup, memory and large-file rendering follow-ups
remain roadmap work in [docs/performance/roadmap.md](docs/performance/roadmap.md);
RustPad v1.0.1 does not claim faster measured targets than v0.6.

RustPad v0.5.1 keeps the v0.1–v0.4 release suites and adds the T078 live
developer-tools tests in [tests/releases/v05/mod.rs](tests/releases/v05/mod.rs),
run through `crates/app/tests/release_v05.rs` and the library test target:

- `t078_live_source_previews` — opens the real JSON tree with duplicate keys
  and navigates to the exact occurrence through the revision-checked model,
  checks stale/invalid-document safety, compares two tabs read-only, drives the
  external-change comparison action and conflict dialog with the shared
  immutable diff model, and filters a followed log from the Follow Log menu
  entry while preserving the source and rejecting invalid regex without loss.
- `t078_live_reversible_text_tools` — exercises SQL format/minify/validate,
  line sorting/deduplication/blank removal, Base64 and URL component/form
  encode/decode, timestamp conversion (including ambiguity diagnostics), and
  UUID insertion/copy; verifies selection scope, untouched context and line
  endings, invalid/binary/non-UTF-8 rejection, focus, and one Undo per edit.
- `t078_live_local_token_and_checksum_tools` — inspects a synthetic JWT
  locally as unverified without changing text, selection, undo state or disk,
  checks that token/decoded contents stay out of the private profile, and
  verifies published SHA-256/CRC-32 vectors, selection scope and explicit
  editor-text versus raw-file-bytes labels.
- `t078_live_tools_menu_and_permissions` — reaches every tool and parameterized
  option from the real Tools/Follow Log menus, verifies unique shortcut
  triggers and unchanged v0.1/native bindings, confirms default highlighting
  and JSON formatting are unchanged, keeps read-only tools available on
  protected documents while mutating tools refuse without edits, and checks
  that no unexpected document files are written.
- `t078_live_json_tree_expands_nested_nodes` — expands nested tree rows through
  the real toggle buttons, checks expandable scalar rows have no toggle, and
  clicks an expanded nested item to select its exact source range without
  editing or changing the document revision.
- `t078_live_diff_navigation_links_source` — drives the real Previous/Next
  change controls over the immutable diff model, follows left/right source
  links to the exact source line ranges, and verifies stale revisions and
  closed tabs reject source jumps without changing selection, text or revision.
- `t078_live_log_filter_highlights_matches` — applies a filter with multibyte
  and CRLF log lines, checks the actual GTK match tags against
  `FilteredLog::numbered_highlights`, confirms invalid regex preserves the
  previous text/tags, clearing removes tags, and the source stays unchanged.
- `t078_live_timestamp_offset_and_units` — checks that an ambiguous epoch
  reports both units and opens the visible controls, selects seconds or
  milliseconds and a fixed UTC offset, rejects an invalid offset, converts a
  naive timestamp with the selected offset, and verifies one-step Undo.
- `t078_live_diff_keeps_large_previews_bounded` — pages through a 420-line diff
  and follows a source link after jumping to a distant change.
- `t078_live_output_preview_clears_on_close` — inspects a synthetic JWT, closes
  the generic read-only preview, verifies its buffer is empty and no output is
  retained, then reopens the same viewer with a UUID copy and checks only fresh
  content appears.

The v0.4 release suite remains in [tests/releases/v04/mod.rs](tests/releases/v04/mod.rs)
and [tests/releases/v04/follow_save.rs](tests/releases/v04/follow_save.rs),
run through `crates/app/tests/release_v04.rs`:

T066

- `t066_live_crash_recovery_and_conflicts` — starts a real child window on a
  fresh private profile, edits two dirty tabs through live buffers, waits for
  confirmed journal snapshots, kills the child (`SIGKILL`), then restarts the
  live window with an externally changed file. The current disk copy opens
  clean while the recovered local draft opens separately, an untitled draft and
  clean tab restore, recovery records remain until the draft is saved/discarded,
  a live dirty conflict keeps both versions and blocks Save, and a v0.1 binary
  session upgrades into recovered and parked tabs without modifying the old
  file. It measures the live journal interval (120 ms configured debounce;
  measured 195 ms on Ubuntu 24.04.5 LTS under headless Xvfb; test gate at most
  2000 ms).
- `t066_live_encoding_roundtrip` — converts and saves a Turkish document as
  Windows-1254, reopens it explicitly byte for byte, proves a representable
  edit keeps the encoding, reports an unrepresentable emoji with no write and
  intact undo for both save and conversion, and preserves UTF-8 BOM + CRLF
  bytes unchanged.
- `t066_live_open_and_restore_windows1254` — rejects a pre-existing Windows-1254
  file under strict UTF-8 auto-detection, opens it through the explicit codec,
  restores both it and a RustPad-saved Windows-1254 tab in a fresh launch with
  the recorded encoding (not parked), and saves an edit byte-exact.
- `t066_live_split_readonly_and_watchers` — verifies split panes share one
  buffer/undo history/watcher/journal record with independent cursor and
  scrolling, enforces read-only for paste/Replace All/Save/encoding conversion
  in all panes and for read-only files on disk, distinguishes self-saves from
  external clean reloads and dirty conflicts, rechecks Save As targets, and
  follows a log with incomplete UTF-8, pause/resume, rotation, bounded
  retention and cancellable stop.
- `t066_live_stopped_log_does_not_overwrite_source` — follows a stationary
  5200-line log beyond the retained line budget, stops through the real
  actions, and proves that ordinary Save cannot write the retained tail over
  the log (its bytes stay identical). The detached snapshot is journaled
  without the log path, and it can be saved deliberately to a new file. A
  stopped view of a short log that was not trimmed stays attached to its file.
  The test is in [tests/releases/v04/follow_save.rs](tests/releases/v04/follow_save.rs).

The earlier T051 v0.3 release tests remain in
[tests/releases/v03/mod.rs](tests/releases/v03/mod.rs), run through
`crates/app/tests/release_v03.rs`:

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
only in temporary directories. The T064 recovery race suite, T065 session and
file integration tests, earlier T047 preview, T048 safe folder writer and T044
open-tab model unit tests remain in the workspace. The full pipeline is
[scripts/ci/check.sh](scripts/ci/check.sh) (also run by
[.github/workflows/ci.yml](.github/workflows/ci.yml)): formatting, Clippy with
warnings denied, workspace tests under Xvfb, release build, the `--self-test`
probe and the GTK prototype probe. Release details and the recorded journal
interval are in [docs/release-notes-v0.5.md](docs/release-notes-v0.5.md) and
[docs/release-notes-v0.4.md](docs/release-notes-v0.4.md).

```bash
sudo apt install xvfb xauth dbus-x11 libxtst6
bash scripts/ci/check.sh
```

Headless GTK tests validate widgets, buffers, marks, tags, style schemes,
actions, confirmations, real temporary-folder storage and undo behaviour on the
dedicated GTK thread. They are not a physical desktop session.

## Current limitations

- **Large-file viewer limits.** The viewer is strictly read-only: it has no
  editing, undo, save, Replace, split, Follow Log, formatting or tool surface,
  and large files are never journaled as recovery drafts. The default viewer
  threshold is 8 MiB (configurable through `PerformancePolicy`); files at or
  below it keep the ordinary editor path. Every File > Encoding command
  (including Reopen with Encoding) is refused on a large-file viewer tab with a
  clear error instead of reading the file into the hidden editor placeholder;
  the viewer and its streaming search support UTF-8/UTF-8-BOM only, and
  explicit single-byte or UTF-16 codecs are refused for large files. Displayed lines are
  truncated at the render-line byte budget (32 KiB default) and Copy is bounded
  by the copy budget (8 MiB default), so selecting the whole of a huge file
  reports the limit instead of allocating it. Go to Line and scrolling into the
  unindexed part of a very large file use bounded indexing work and paint the
  target once incremental indexing reaches it; indexing a 1 GB log is
  incremental, not instantaneous. Unsupported regex features (unbounded `*`,
  `+`, `{m,}`, lookaround, backreferences, `\K`/`\R`/`\X`, verbs, empty-match
  patterns) are shown as errors in the search bar and are never rewritten.
  Large-file search retains a bounded subset of hits (count and byte budgets)
  and reports when the retained list is truncated while still reporting the
  true match count. The [Ubuntu comparison](docs/performance/performance-comparison.md)
  identifies each missed startup, memory or file-open target.
- **NUL (U+0000) in editable documents.** An editable GtkTextBuffer cannot
  hold U+0000. Ordinary sync and async opens, watched external reloads,
  conflict reloads and Reopen with Encoding reject decoded text containing NUL
  with a clear status while leaving the original file and current tab intact;
  raw zero bytes in UTF-16 data are decoded text and open normally. UTF-8 files
  above the viewer threshold use the read-only viewer, which displays NUL as
  `␀` and copies the original NUL bytes exactly.
- **Files that grow past the viewer threshold while open.** The file watcher
  checks the size before reading a changed file. If a clean editor tab's file
  is appended to, rotated or replaced and ends up above the threshold, the tab
  switches to the read-only viewer. If the tab has unsaved edits, your text is
  kept. The conflict prompt then reports the size instead of showing the disk
  text, because RustPad never reads that version to compare it. Keep Local
  keeps your text without reading the file. A plain Save stays blocked while
  the unread large file is on disk, so use Save As to keep your text in another
  file. Reload from Disk discards your edits and opens the file in the viewer.
  When the file shrinks back below the threshold, the ordinary reload and
  conflict handling resumes.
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
- Encoding, split-view, read-only, folder-workspace and log-follow commands
  are available from the **File > Encoding**, **File > Read-Only Mode**,
  **View > Split**, **View > Folder Panel / Open Folder…** and **Tools >
  Follow Log** menus; apart from **File > Reopen Closed File** (`Ctrl+Shift+T`)
  they do not have default keyboard shortcuts yet. Folder search and replace
  still starts from the dialog's folder scope rather than a separate command.
- Developer tools work on immutable UTF-8 snapshots and bounded work limits.
  SQL formatting is deliberately token-safe and conservative rather than a
  full dialect parser; it rejects ambiguous dialect constructs (MySQL `#`
  comments, `DELIMITER`, psql meta-commands, braces) with a diagnostic.
  Timestamp conversion menu actions default to UTC and auto unit detection;
  an ambiguous integer reports both renderings and opens the visible
  **Timestamp Options** controls instead of guessing, and the controls accept
  explicit seconds/milliseconds plus a fixed `±HH:MM` offset parsed by
  `UtcOffset::parse`. Timestamps without an offset are interpreted as UTC by
  the timestamp-to-epoch menu action (or use the selected fixed offset in the
  controls), while the pure tools API still reports missing-offset ambiguity.
  JWT inspection is local decoding only — signatures are never verified and
  the view is always labelled **Unverified**; closing the preview clears its
  buffer. Checksum file actions stream raw bytes read-only on a worker thread
  and do not hash unsaved editor text as if it were disk bytes; a completion
  for a closed or path-changed document is discarded. **Compare Tabs**
  compares the current tab with the next open tab and provides change
  navigation plus revision-checked source links. Very large diffs are marked
  approximate by the existing cell/line bounds. The JSON tree preview expands
  and collapses individual container rows but has no separate expand-all
  control; **Filter Log** is a temporary preview whose match tags never edit
  the followed view. Read-only tools remain available on protected documents,
  while every mutating tool refuses a read-only or followed document.
- Auto-detection deliberately does not guess single-byte codecs: a clean
  Windows-1254 (or other BOM-less) file is opened explicitly with **File >
  Encoding > Open with Encoding > Windows-1254** (or
  `Shell::open_path_with_encoding`). Clean tabs then restore with that recorded
  encoding; dirty or recovered drafts also record and restore their encoding.
- Recovery content is kept until the document is saved or deliberately
  discarded. There is no separate in-app browser for older bounded journal
  revisions or backups; those stay in the private profile.
- The session profile is single-writer. Launching a second instance shows a
  notice and continues without session recording for that window.

See [docs/ubuntu.md](docs/ubuntu.md),
[docs/performance/v0.6-verification.md](docs/performance/v0.6-verification.md),
[docs/release-notes-v0.5.md](docs/release-notes-v0.5.md),
[docs/release-notes-v0.4.md](docs/release-notes-v0.4.md),
[docs/selection.md](docs/selection.md),
[fixtures/search/README.md](fixtures/search/README.md) and
[docs/engine.md](docs/engine.md) for implementation and verification details.
