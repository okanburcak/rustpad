# RustPad v1.0 release regression checklist

This checklist accompanies the automated release matrix in
`tests/release_matrix/mod.rs` (`crates/app/tests/t102_regression_matrix.rs`).
Run it before publishing a v1.0.0 candidate. Record the candidate commit,
package SHA-256 and Ubuntu version next to the checked boxes.

Automated matrix:

```bash
xvfb-run -a -s "-screen 0 1280x800x24" \
  cargo test --locked -p rustpad-app --test t102_regression_matrix -- \
  --test-threads=1
xvfb-run -a -s "-screen 0 1280x800x24" \
  cargo test --locked -p rustpad-app --test release_v10 -- \
  --test-threads=1
```

The manual pass has three required environments: **A. fresh profile**,
**B. existing profile**, and **C. clean Ubuntu desktop**. Exact commands and
expected outcomes are given for each step. A failed expectation is a release
blocker.

---

## A. Fresh profile

Use isolated XDG directories so no personal data is touched. Run from the
release checkout or with the packaged `rustpad` binary on `PATH`.

```bash
export QA=/tmp/rustpad-qa-fresh-$(id -u)
rm -rf "$QA" && mkdir -p "$QA"
export XDG_CONFIG_HOME="$QA/config"
export XDG_STATE_HOME="$QA/state"
export XDG_DATA_HOME="$QA/data"
export XDG_CACHE_HOME="$QA/cache"
export GSETTINGS_BACKEND=memory
```

1. **Start with no profile.**

   ```bash
   rustpad
   ```

   Expected: one mapped window titled `Untitled 1 - RustPad`, one blank
   editable focused tab, default light/dark-following theme, syntax
   highlighting enabled, and the compact toolbar showing New, Open, Save,
   Undo, Redo, Pretty-print and Validate. `$QA/state/rustpad/profile.lock`
   is created privately (`0600`); `$QA/config/rustpad/settings.toml` does
   **not** exist until preferences are deliberately saved.

2. **Base shortcuts, menus and toolbar work without customization.**
   Without using the pointer:
   - press `Ctrl+N`: expected `Untitled 2 - RustPad`, focused blank tab;
   - type `[1,2]`, press `Ctrl+Alt+F`: expected formatted multi-line JSON;
   - press `Ctrl+Alt+M`: expected `[1,2]`;
   - press `Ctrl+Alt+V`: expected status starts with `Valid`;
   - press `Ctrl+Z` / `Ctrl+Shift+Z`: expected one-step native undo/redo;
   - press `Ctrl+F`: expected Find dialog opens with query field focused;
     type text, press `Enter`, then `Escape`: expected match selected and
     focus returns to the editor;
   - press `Ctrl+Q` (all tabs clean): expected process exits cleanly.

   Expected: menus, toolbar buttons and shortcuts all invoke the same action
   once; no duplicate shortcut badges or missing action errors appear.

3. **Fresh profile persistence and validation.**
   - Open a JSON tab, make an edit, close the window and choose **Discard**:
     expected no prompt for clean tabs; session state updates in `$QA/state/rustpad`.
   - Write an invalid preferences file and start once:

     ```bash
     mkdir -p "$XDG_CONFIG_HOME/rustpad"
     printf 'version = 1\n[appearance\ntheme = "dark"\n' \
       > "$XDG_CONFIG_HOME/rustpad/settings.toml"
     cp "$XDG_CONFIG_HOME/rustpad/settings.toml" "$QA/bad-before.toml"
     rustpad
     ```

     Expected: the app starts with documented defaults despite the syntax
     error; `cmp "$QA/bad-before.toml" "$XDG_CONFIG_HOME/rustpad/settings.toml"`
     succeeds (the invalid file stays byte-identical) until the user
     deliberately saves a repair. After saving preferences deliberately,
     the file is valid versioned TOML (`version = 1`) and reloads without
     diagnostics.

4. **Keyboard-only navigation and dialogs.**
   Using only the keyboard: `F10` (or `Alt+F`) focuses the menu bar; arrow
   keys move through File/Edit/View/Tools/Help; `Enter` activates an item;
   `Escape` closes menus and dialogs; `Tab` cycles focusable controls without
   trapping focus; `Ctrl+F` focuses the Find query; `Ctrl+H` focuses Replace;
   `Ctrl+G` opens Go to Line with the entry focusable; invalid line input
   stays in the dialog with a clear message and `Escape` returns to the
   editor. Expected: every menu action is reachable without a pointer, focus
   is always visible on the active control, and Escape/close returns focus to
   the active editor.

5. **Scaling and display preferences.**
   - Press `Ctrl++` twice, `Ctrl+-` twice, then `Ctrl+0`: expected zoom
     levels follow 100 → 110 → 125 → 110 → 100 → 100, only the active tab
     changes, and text, selection, dirty state and undo history are unchanged.
   - Enable Word Wrap from View: expected only the active tab wraps; other
     tabs keep their wrap state; toggling never marks the document dirty.
   - Switch View → Theme → Light, Dark, Follow System and open Preview
     Themes: expected both tabs update immediately, previews show real
     contrasting style schemes without applying the preview, and text and
     undo history remain intact.
   - Run again with `GDK_SCALE=2` (or Ubuntu Settings display scale 200%):
     expected crisp text, no clipped toolbar/menu labels, usable dialogs and
     the same zoom behavior.

6. **Turkish input, search and encodings.**

   ```bash
   printf '\xef\xbb\xbfİstanbul ışık\r\nğüşıöç\r\n' \
     > "$QA/İstanbul notları.txt"
   printf 'ikinci dosya\n' > "$QA/ikinci dosya.txt"
   ```

   - Run `rustpad "$QA/İstanbul notları.txt" "$QA/ikinci dosya.txt"`.
     Expected: two tabs with both contents and Turkish file name titles; no
     shell or path quoting corruption.
   - In a new tab type `İstanbul'da ışık`, `IŞIK`, `İzmir`, `izmir` using the
     Turkish keyboard layout (or paste as input-method commit text). Expected:
     all characters displayed once; cursor/selection and save/reopen are
     byte-exact.
   - Find `İstanbul` (match case off): expected it matches `İstanbul`.
     Find `istanbul`: expected `No matches` (dotted `İ` does not fold to `i`).
     Find `ışık`: expected it matches lowercase `ışık` only, not `IŞIK`.
     Replace all `ışık` with `güneş` and Undo: expected exactly one undo step
     restores the original text.
   - Edit and save `İstanbul notları.txt`: expected UTF-8 BOM and CRLF bytes
     preserved exactly (`xxd "$QA/İstanbul notları.txt" | head` starts with
     `efbb bf` and contains `0d0a`).
   - Create and inspect explicit encodings:

     ```bash
     printf 'T\xfcrk\xe7e \xddzmir \xfd\xfe\xfdk\n' > "$QA/cp1254.txt"
     iconv -f WINDOWS-1254 -t UTF-8 "$QA/cp1254.txt"   # Türkçe İzmir ışık
     printf '\xff\xfe\x4d\x00\x65\x00\x72\x00\x68\x00\x61\x00\x62\x00\x61\x00\x20\x00\xdd\x00\x0a\x00' \
       > "$QA/utf16le.txt"
     printf 'a\r\nb\nc\rd' > "$QA/mixed.txt"
     ```

     Open `cp1254.txt` through **File → Encoding → Open with Encoding →
     Windows-1254**; automatic open alone must refuse it as invalid UTF-8.
     Edit (append `yeni satır`), save, reopen: expected byte-exact
     Windows-1254 output (`iconv -f WINDOWS-1254 -t UTF-8` shows the same
     text). Open `utf16le.txt` automatically, edit and save: expected BOM and
     UTF-16 LE encoding preserved (`xxd` starts `fffe`). Open `mixed.txt`,
     append `e\r\n` and save: expected exact bytes `a\r\nb\nc\rd` plus
     `e\r\n` (`cmp`/`xxd`), with every original line ending kept in place.
   - Open a UTF-8 file containing `😀`, choose **Save with Encoding →
     Windows-1254**: expected an error naming the unrepresentable character,
     no disk write, no buffer change, unchanged save encoding and intact
     undo history.

7. **Cancellation.**

   ```bash
   truncate -s 16M "$QA/çok büyük.log"
   ```

   - Open the large file through the Open dialog or launch argument; while
     the status area shows loading progress, click **Cancel** (or activate
     the same action via keyboard focus). Expected: loading stops, the
     progress bar clears to 0 and hides, status reports cancelled background
     work, the provisional tab is removed, and existing tabs/buffers are
     unchanged.
   - Reopen a small file after cancelling: expected it opens normally.
   - Start a large-file search in the viewer and press Cancel: expected the
     search stops, retains no stale hits, and the viewer remains read-only.

8. **Recovery and disk failures.**
   - Open a named file and an untitled tab, type unsaved Turkish text in both,
     wait at least 2 seconds (journal debounce is 120 ms), then `kill -9` the
     `rustpad` process. Relaunch with the same `QA` profile: expected both
     dirty tabs restored with exact text; the named file's on-disk bytes are
     unchanged; journal records remain until Save or deliberate Discard.
   - Save the recovered named tab: expected exact bytes on disk and its
     recovery record retired. Close the untitled recovered tab and choose
     **Discard**: expected its journal draft removed; choosing **Cancel**
     keeps the tab and draft.
   - With a dirty tab, fill or make the profile journal unavailable (for
     example make `$XDG_STATE_HOME/rustpad/journal` a read-only/non-directory
     path) and close the window: expected a visible warning and the
     Save/Discard/Cancel prompt instead of silent data loss. Fix permissions
     and retry Save: expected the file is written and the tab becomes clean.
   - Open a file, edit it, replace the path with a directory, and Save:
     expected a visible `Could not save` error, buffer stays dirty with the
     edited text, target directory untouched, and no temporary files left.
     Remove the directory and Save again: expected the same retry succeeds.

9. **Prolonged use.**
   - Repeat at least 50 edit → Save → Undo → Redo → Save cycles on a Turkish
     JSON/text file, occasionally formatting and undoing new tabs and closing
     them. Expected: saved bytes match the editor after every save, no lost
     edits, no temporary files in the document folder or profile, and the
     session recovers a clean file with the saved text and cursor after
     restart.
   - Keep the app open for a 30-minute session with repeated search,
     formatting, tab creation/close and file updates: expected responsive UI,
     no unbounded memory growth in `ps -o rss= -p PID`, and no accumulation of
     stale recovery drafts for saved closed documents.

---

## B. Existing profile

Use an existing profile produced by a previous RustPad release (for example
v0.6.0/v0.5.x, or a profile prepared as follows) before upgrading to v1.0.0.

```bash
export QA=/tmp/rustpad-qa-existing-$(id -u)
rm -rf "$QA" && mkdir -p "$QA/config/rustpad" "$QA/state/rustpad" \
  "$QA/docs" "$QA/data" "$QA/cache"
export XDG_CONFIG_HOME="$QA/config"
export XDG_STATE_HOME="$QA/state"
export XDG_DATA_HOME="$QA/data"
export XDG_CACHE_HOME="$QA/cache"
export GSETTINGS_BACKEND=memory
printf 'eski içerik İstanbul\n' > "$QA/docs/eski notlar.txt"
```

1. **Prepare an existing settings profile.**

   ```bash
   cat > "$XDG_CONFIG_HOME/rustpad/settings.toml" <<'EOF'
   # keep this existing comment
   version = 1
   future_root = "stay"
   [editor]
   syntax_highlighting = true
   tab_size = 2
   word_wrap = true
   [appearance]
   theme = "dark" # keep theme comment
   font_size = 16
   toolbar_actions = ["new-tab", "open", "save", "pretty-print", "validate"]
   [keyboard.shortcuts]
   save = "<Control><Shift><Alt>s"
   [future_table]
   answer = 42
   EOF
   cp "$XDG_CONFIG_HOME/rustpad/settings.toml" "$QA/settings-before.toml"
   ```

   - Start `rustpad`. Expected: starts cleanly with dark theme, tab size 2,
     word wrap, the stored toolbar list and custom Save shortcut; base
     shortcuts for New/Open/Quit/Find/Format remain usable, and the toolbar
     remains usable for every listed action.
   - Change a preference and save deliberately. Expected: `version = 1`,
     comment and all unknown fields (`future_root`, `[future_table]`,
     inline comments) remain in the file; only known fields change.
   - Clear the Save shortcut, save, restart: expected Save is absent from
     keyboard but still reachable from the menu and toolbar. Reset shortcuts:
     expected base defaults return in one step and the stored overrides map
     becomes empty.

2. **Existing settings errors and migration.**
   - Replace `settings.toml` with a legacy flat unversioned file and launch:
     expected settings migrate in memory (`tab_size`, theme, formatters and
     shortcut overrides applied), the file itself is byte-identical until a
     deliberate Save writes `version = 1` while preserving unknown legacy keys.
   - Replace `settings.toml` with malformed TOML (or invalid UTF-8) and
     launch: expected startup succeeds with documented defaults; the file is
     untouched; Save repairs it only when the user chooses to save.
   - Put a newer `version = 7` with unknown fields, launch, change a known
     value and save: expected `version = 7` is not downgraded and unknown
     fields survive.

3. **Existing sessions and drafts from an older release.**
   - Launch the previous release (or RustPad v0.6) with the same `QA` profile,
     open `eski notlar.txt` and a second file with spaces/Turkish in the name,
     edit both without saving, add an untitled scratch tab, wait at least 2
     seconds, then quit (or force-kill) leaving dirty drafts in the profile.
   - Upgrade/start the v1.0 candidate with the same profile. Expected: saved
     tabs and dirty drafts restore with exact text, Turkish encoding and
     cursor/selection; the v0.1/v0.2 session files are read without modifying
     them; unavailable clean files are parked and reported rather than
     crashing; draft records stay until saved or explicitly discarded.
   - Save one recovered draft and deliberately discard another: expected the
     saved file gets exact bytes and only the discarded draft disappears.
   - Overwrite a watched file externally while its tab is clean and while
     another dirty tab exists: expected clean tab reloads; dirty tab keeps
     both versions behind one conflict dialog (`Compare`, `Keep Local`,
     `Reload Disk`, `Cancel`); no external version is overwritten.

4. **Preferences apply, preview, cancel and restart.**
   - Open preferences; preview Light/Dark theme, font size, toolbar actions
     and shortcut changes. Expected previews are visible immediately and are
     reversible with Cancel; open documents, undo history and selection remain
     unchanged.
   - Cancel: expected the applied theme/shortcuts/toolbar and
     `settings.toml` remain as before. Apply and Save: expected changes take
     effect interactively and after restart.
   - Enter invalid values (font size outside 6..=72, unknown theme, desktop
     reserved shortcut `Ctrl+Alt+T`, conflicting shortcut): expected clear
     field/diagnostic messages, no silent invalid write, and previous values
     remain usable.

5. **Macros and configured user commands with an existing profile.**
   - Record a macro containing supported editor commands (for example
     format/minify/line cleanup), save it with a Turkish name, replay it on
     a JSON tab: expected one Undo reverses the entire replay; replay on a
     read-only tab or after switching active documents is refused without
     edits; cancel during a multi-repetition replay keeps only completed runs
     undoable.
   - Configure a user command with arguments containing spaces, `$HOME`,
     `;`, quotes and Turkish text, for example program `/usr/bin/printf`
     with arguments `["%s\n", "$HOME; touch /tmp/rustpad-must-not-exist", "Türkçe"]`.
     Invoke it through the explicit editor action: expected literal output,
     `/tmp/rustpad-must-not-exist` is **not** created, timeout and output
     bounds are enforced, cancellation stops it, failure shows status, and
     restarting/opening files never launches it automatically.
   - Keep extensions disabled (default): expected every built-in function to
     work. If an optional test extension is installed, explicitly enable it,
     verify capability checks and revision checks reject stale/unauthorized
     edits, then disable it; expected built-ins remain intact and extension
     failures/timeouts never block the UI.

6. **Upgrade install over the existing profile (Ubuntu package).**
   - If the previous package is installed, keep the profile and user files,
     then upgrade through APT (see section C for the signed repository
     command): expected `dpkg -s rustpad` reports 1.0.0, the new binary opens
     the preserved profile, drafts/recents/workspace/user files are intact,
     and the old package's files are replaced cleanly with no duplicate menu
     entries or leftover temporary `.deb` files.

---

## C. Clean Ubuntu desktop (Ubuntu 24.04 LTS amd64)

Use a clean Ubuntu 24.04 LTS virtual machine or disposable container/desktop
session with a non-root user `qa`. Unless a step says networking is disabled,
no network is required for the local signed repository. Record the package
SHA-256 and the repository `InRelease` verification output.

1. **Verify signed APT metadata and install.**
   - Obtain the candidate `.deb` (or the local staged repository built by
     `scripts/package-deb/publish-apt.sh` with a scoped `Signed-By` key).
     Expected local signing produces a flat repository with relative package
     paths and an `InRelease` that `apt` accepts with the scoped key.
   - Install the repository key and source using an explicitly scoped
     `Signed-By` file:

     ```bash
     # Example paths; replace with the staged repository paths.
     sudo install -Dm644 /tmp/rustpad-repo/rustpad-archive-keyring.gpg \
       /usr/share/keyrings/rustpad-archive-keyring.gpg
     sudo tee /etc/apt/sources.list.d/rustpad.sources >/dev/null <<'EOF'
     Types: deb
     URIs: file:/tmp/rustpad-repo
     Suites: ./
     Signed-By: /usr/share/keyrings/rustpad-archive-keyring.gpg
     EOF
     sudo apt-get update
     apt-cache policy rustpad
     sudo apt-get install -y rustpad
     ```

     Expected: `apt-get update` verifies `InRelease` with no `NO_PUBKEY` or
     untrusted-key warning; `apt-cache policy rustpad` shows candidate
     `1.0.0` from the RustPad repository; `dpkg -s rustpad` shows status
     `install ok installed` and dependencies (`libgtk-4-1`,
     `libgtksourceview-5-0`); an untrusted/omitted key must fail verification
     (negative check).
   - Verify package contents:

     ```bash
     command -v rustpad
     dpkg -L rustpad | grep -E 'rustpad$|RustPad.desktop|RustPad.svg'
     desktop-file-validate /usr/share/applications/io.github.rustpad.RustPad.desktop
     ```

     Expected: executable on `PATH`, desktop entry includes
     `Exec=rustpad %F`, icon installed under the hicolor theme, and the
     package embeds the verified release binary byte-for-byte.

2. **Fresh desktop profile, menu launch and multiple files.**
   - As user `qa` with a brand new account/profile (no
     `~/.config/rustpad` or `~/.local/state/rustpad`), log in to the Ubuntu
     desktop. Open the Activities/application menu, find **RustPad**, launch
     it by keyboard/mouse. Expected: window maps with correct icon/title,
     blank focused `Untitled 1`, default toolbar and highlighting, and no
     terminal window.
   - Create two files, one with spaces and Turkish characters:

     ```bash
     mkdir -p "$HOME/Documents/qa"
     printf 'Merhaba İstanbul ğüşıöç\n' > "$HOME/Documents/qa/İstanbul notları.txt"
     printf '{"ok":true}\n' > "$HOME/Documents/qa/settings.json"
     ```

     From a terminal launch `rustpad "$HOME/Documents/qa/İstanbul notları.txt" "$HOME/Documents/qa/settings.json"`:
     expected two tabs, exact titles/content and no path-encoding errors. Also
     open both through the desktop file (`gtk-launch io.github.rustpad.RustPad <file1> <file2>`
     or file-manager selection → Open With RustPad): expected the same two
     tabs and a single process/window per launch.
   - From the menu/terminal open a missing path together with a valid file:
     expected the valid file opens and the missing path is reported in the
     status area without losing the valid tab.

3. **Clean Ubuntu desktop checks for v1.0 user workflows.**
   - **Keyboard-only navigation:** disconnect/ignore the pointer; launch
     from Activities with `Super`, type `RustPad`, `Enter`; perform New/Open
     via shortcuts, close tab (`Ctrl+W`), quit (`Ctrl+Q`), use menus via
     `F10`/arrows, and complete Find/Replace/Go to Line with keyboard only.
     Expected: every action reachable, focus visible, Escape restores editor
     focus, no pointer-only requirement.
   - **Scaling:** test Ubuntu Settings display scale 100% and 200% (or
     `GDK_SCALE=2`), plus `Ctrl++`/`Ctrl+-`/`Ctrl+0` and Word Wrap. Expected:
     readable text, no clipped controls, per-tab zoom independent, and no
     document dirtying.
   - **Turkish input:** switch to Turkish keyboard layout, type `ğüşıöç
     İIıi` and `İstanbul'da ışık` in an untitled tab, save to a Turkish-named
     file, reopen and search with Find (`İstanbul` matches, `istanbul` does
     not, `ışık` does not match `IŞIK`). Expected: exact Unicode, cursor and
     selection behavior, and one-step Undo for Replace All.
   - **Mixed encodings:** open a UTF-8 BOM + CRLF file, a Windows-1254 file
     via **Open with Encoding**, and a UTF-16 LE BOM file; edit/save each and
     verify bytes with `xxd`/`iconv`; attempt Windows-1254 conversion on an
     emoji document (must refuse with no write and intact undo).
   - **Recovery:** edit a file and an untitled tab, wait for journal
     confirmation, kill the `rustpad` process, relaunch from the desktop
     menu. Expected both drafts restored with exact text, disk file
     unchanged, Save/Discard decisions honored; external conflict shows one
     prompt keeping both versions.
   - **Disk failures:** with an editable copy, test a read-only target file,
     a target replaced by a directory, and an unwritable profile/journal.
     Expected visible error/warning, no partial overwrite, buffer stays dirty,
     retry succeeds after fixing the target/profile.
   - **Cancellation:** open a large (`>8 MiB`) file and cancel the background
     open through the shared button; search the large viewer and cancel.
     Expected progress clears, no stale tab/hits arrive, existing tabs stay
     intact, and a normal file opens afterward.
   - **Prolonged use:** perform 50 edit/save/undo/redo cycles, open/close
     several tabs, leave the editor idle for a few minutes, then restart.
     Expected exact saved bytes, responsive UI, no temporary files, no
     leftover drafts for clean closed files, and bounded RSS (`ps -o rss=`
     stable within normal allocator variation).

4. **Existing-profile upgrade on the clean desktop.**
   - Install a previous package (`1.0.0~rc1` or the prior release available
     in the repository), create a saved note, an unsaved dirty draft, and a
     marker file outside the profile; wait for journal confirmation. Then
     upgrade:

     ```bash
     sudo apt-get update
     sudo apt-get install --only-upgrade -y rustpad
     dpkg-query -W -f='${Version}\n' rustpad
     ```

     Expected: version reports the new candidate (1.0.0), the existing tab
     workspace and dirty draft recover on launch, the saved note and marker
     file are byte-unchanged, menu/icon entries update without duplicates and
     no settings/session file is deleted or reset.

5. **Removal and purge preserve user data.**
   - With saved files, a dirty draft, preferences and recent files present:

     ```bash
     sudo apt-get remove -y rustpad
     test ! -e /usr/bin/rustpad
     sha256sum "$HOME/Documents/qa/İstanbul notları.txt"
     test -d "$HOME/.config/rustpad" -o -d "$HOME/.local/state/rustpad"
     sudo apt-get purge -y rustpad
     test ! -e /usr/share/applications/io.github.rustpad.RustPad.desktop
     test -f "$HOME/Documents/qa/İstanbul notları.txt"
     ```

     Expected: `apt-get remove` removes the binary, launcher and icon;
     `purge` removes package configuration/system metadata but does **not**
     delete user documents, `~/.config/rustpad` preferences, or
     `~/.local/state/rustpad` session/draft data. Reinstall the package and
     launch: expected the prior profile/workspace is still available and no
     temporary/partial package files remain.

6. **Publish/upgrade check (repository opt-in only).**
   - When the repository has opted in to signed publication, publish a newer
     test release and run `sudo apt-get update && sudo apt-get upgrade -y`;
     expected APT verifies signed metadata with the scoped RustPad key and
     upgrades cleanly while preserving every user file/profile entry above.
     If publication is not enabled, confirm the public workflow remains
     disabled and no signing key/private material appears in the source tree,
     build artifacts or workflow logs.
