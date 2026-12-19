# Preferences, shortcuts and toolbar

RustPad stores preferences in a versioned TOML file:

- `$XDG_CONFIG_HOME/rustpad/settings.toml` when `XDG_CONFIG_HOME` is set to an
  absolute path;
- otherwise `$HOME/.config/rustpad/settings.toml`;
- when that file is absent, a legacy `config.toml` beside it is read.

The schema version is `1`. The documented default template is also the file
written on the first deliberate save, so every supported key and its default
are visible in the file.

## Loading, repairing and preserving unknown fields

Loading is read-only and never prevents startup:

- A missing file uses the documented defaults and writes nothing.
- Malformed TOML or an unreadable file reports a diagnostic and uses defaults in
  memory. **The invalid file stays on disk byte for byte unchanged until you
  deliberately save a repaired copy.**
- Valid TOML with an invalid known value keeps the valid fields, substitutes
  the documented default for the bad field and reports a diagnostic.
- A missing or older version is migrated in memory.
- A file from a newer schema version keeps its version and unknown data;
  known fields are still read best-effort.

When you deliberately save preferences, RustPad starts from the parsed original
document and updates only known fields. Compatible unknown top-level keys,
unknown keys inside known sections, unknown tables and comments are preserved.
Saving is atomic (temporary file, flush, sync, rename). Invalid known values in
the current in-memory settings are replaced with defaults on that save.

## Sections and defaults

### `[editor]`

| Key | Default | Allowed values / meaning |
| --- | --- | --- |
| `syntax_highlighting` | `true` | Syntax highlighting for JSON, XML and Rust |
| `show_line_numbers` | `true` | Line-number gutter |
| `word_wrap` | `false` | Soft-wrap long lines |
| `tab_size` | `4` | `1..=16` columns |
| `insert_spaces` | `true` | Indent with spaces instead of tabs |
| `auto_indent` | `true` | Continue indentation on new lines |
| `smart_home` | `true` | Home moves to first non-whitespace character |
| `show_whitespace` | `false` | Draw whitespace markers |
| `highlight_current_line` | `true` | Highlight the caret line |
| `bracket_matching` | `true` | Bracket matching |
| `trim_trailing_whitespace_on_save` | `false` | Trim trailing spaces/tabs on save |
| `ensure_final_newline` | `false` | Add a final newline to nonempty text if it is missing |
| `default_language` | `"auto"` | Language for new untitled tabs after Apply: `auto`, `plain`, `json`, `xml` or `rust` |

### `[appearance]`

| Key | Default | Meaning |
| --- | --- | --- |
| `theme` | `"follow-system"` | `light`, `dark` or `follow-system` |
| `font_family` | `"Monospace"` | Non-empty editor font family (up to 128 characters) |
| `font_size` | `13` | `6..=72` points |
| `show_toolbar` | `true` | Show the compact toolbar |
| `toolbar_actions` | `["new-tab", "open", "save", "undo", "redo", "pretty-print", "validate"]` | Ordered built-in action names; an empty list hides buttons |

### `[tools]`

| Key | Default | Meaning |
| --- | --- | --- |
| `json_formatter` | `true` | Built-in JSON formatter enabled |
| `xml_formatter` | `true` | Built-in XML formatter enabled |
| `_` (optional) | none | `[[tools.commands]]` configured user commands; see [User commands](user-commands.md) |

### `[keyboard.shortcuts]`

A table of `action = accelerator` overrides, for example:

```toml
[keyboard.shortcuts]
save = "Ctrl+Shift+S"
"close-tab" = ""
```

Actions that are not listed keep their base shortcut in the command registry.
An empty string explicitly disables an action's shortcut. Human-readable forms
such as `Ctrl+Shift+S` and GTK forms such as `<Control><Shift>s` are accepted;
invalid accelerators, conflicts with another action and Ubuntu/GNOME-reserved
combinations (Super, Alt+F4, Alt+Tab, Alt+F2, Ctrl+Alt+Delete, Ctrl+Alt+T/L/D,
Ctrl+Alt+Left/Right/Page Up/Page Down, Ctrl+Alt+F1–F12, Print) are rejected
with an explanation.
Built-in editing chords remain with the text view until you explicitly clear
or rebind their actions. If you rebind Smart Newline, an otherwise unassigned
`Return` in the editor still inserts a newline.

On a fresh or partially migrated profile the base shortcuts from the command
registry remain usable even when the shortcut table is absent or only partly
populated. Invalid, conflicting, reserved or unknown saved overrides are
skipped with notices while valid overrides still apply; unknown future action
keys are preserved on save.

### `[performance]`

See [Performance limits](performance.md) for the defaults and meaning of
`large_file_threshold_bytes`, `search_max_file_bytes`, `window_bytes`,
`command_timeout_ms`, `max_output_bytes`, `max_workers`, `max_pending_jobs` and
`max_queued_bytes`.
Viewer, search and scheduler settings apply when RustPad restarts. The
large-file threshold is capped at the editor's 32 MiB background-open limit.
The user-command timeout and output defaults apply after saving Preferences.

## Custom themes

The Appearance page includes a custom theme TOML editor and controls that use
the versioned custom theme schema (`version = 1`, `id`, `name`, `base = "light"`
or `"dark"`, plus `[editor]` and `[syntax]` colour overrides):

- **Preview Custom Theme** validates the editor text and shows an isolated
  preview without changing the active theme, open documents or saved files.
- **Apply Custom Theme** validates and applies the theme to all open editor
  tabs and saves it to `theme.toml` in the same profile directory as
  `settings.toml` (for example `$XDG_CONFIG_HOME/rustpad/theme.toml`). A saved
  custom theme is restored on restart. Applying a theme does not edit document
  text or mark documents dirty. Invalid TOML or a failed profile write reports
  the error and leaves the active theme and any existing `theme.toml` intact.
- **Import TOML…** opens a local TOML file into the editor without applying or
  saving it; use Preview Custom Theme or Apply Custom Theme afterwards.
- **Export Theme…** saves the active custom theme, or the built-in palette when
  no custom theme is active, to a file you choose without changing active state.
- **Restore Built-in Theme** removes the profile `theme.toml` override and
  restores the built-in theme currently selected in the Theme list. It does not
  write `settings.toml`; use **Apply** to persist a changed built-in selection.
  If the saved override cannot be removed, the active custom theme remains.

Apply Custom Theme and Restore Built-in Theme are explicit committed custom
theme operations. The Preferences **Apply** and **Cancel** buttons keep their
normal behavior for the settings draft and uncommitted previews; Cancel leaves
`settings.toml` untouched.

## Reversible previews

The Preferences window previews view, shortcut and toolbar changes before they
are committed:

- View previews apply the proposed theme, font and editor appearance without
  overwriting the saved preference.
- Shortcut previews show the proposed keymap and its conflicts.
- Toolbar previews show the proposed visibility and action order.
- **Apply** commits the previewed values; **Cancel** restores the state that
  was active before the preview, including the applied theme, shortcuts and
  toolbar. Cancelling leaves `settings.toml` untouched.

Preferences and other window-wide actions stay reachable while a read-only
large-file tab is active. Changing preferences does not edit that tab, and
document actions still refuse to run against the viewer's editor placeholder.
