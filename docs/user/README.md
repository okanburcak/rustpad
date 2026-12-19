# RustPad 1.0 user guide

RustPad is a native Ubuntu text editor built with GTK 4 and GtkSourceView 5.
Version 1.0.1 keeps the v0.6 editing, search, formatting, recovery, encoding,
log-following, split-view and developer-tool behavior and adds versioned
preferences, customizable shortcuts and toolbar, macros, configured user
commands, an optional extension host and Ubuntu packages.

This guide describes the installed editor.

## Guide map

- [Installation on Ubuntu](installation.md) — Ubuntu package, signed APT
  repository, `.deb`, build from source, desktop launcher and uninstall.
- [Preferences, shortcuts and toolbar](preferences.md) — `settings.toml`,
  preview/apply/cancel behavior, migration and the shortcut and toolbar model.
- [Menus](menus.md) — what every menu is for, including window-wide actions on
  a read-only large-file tab.
- [Keyboard shortcuts](shortcuts.md) — default bindings, dialog keys, selection
  controls and how to rebind or disable a shortcut.
- [Formatting and tools](formatting.md) — the built-in JSON and XML formatters
  and the developer tools.
- [Recovery and sessions](recovery.md) — private profile, crash-safe drafts,
  restoring a dirty tab, external conflicts, backups and data preservation.
- [Encodings and line endings](encodings.md) — supported codecs, explicit
  decoding, BOMs, line endings and encoding safety.
- [Log mode](log-mode.md) — Follow Log, pause/resume/stop, rotation and
  temporary log filtering.
- [Macros](macros.md) — record, name, save and replay supported editor
  commands.
- [User commands](user-commands.md) — explicit configured commands, argument
  passing, placeholders, timeouts and output bounds.
- [Extensions (optional)](extensions.md) — opt-in extension host, protocol 1.0,
  capabilities, messaging and isolation.
- [Performance limits](performance.md) — large-file viewer, rendering and
  background budgets, and measured v0.6 performance.
- [Known feature differences](differences.md) — platform scope, intentional
  limits and differences from other editors or releases.
- [Bundled dependency notices](notices.md) — Rust crates and system libraries
  used by the Ubuntu build.

## Quick answers

### Which formatters are enabled by default?

JSON and XML formatting, minification and validation are **built in and enabled
on a fresh profile**. They are not extensions. Use **Tools > Format JSON/XML**
(`Ctrl+Alt+F`), **Minify** (`Ctrl+Alt+M`) and **Validate** (`Ctrl+Alt+V`) on a
selection or the whole document. The settings keys are
`tools.json_formatter = true` and `tools.xml_formatter = true`. See
[Formatting and tools](formatting.md).

### How do I restore a dirty tab?

Relaunch RustPad with the same `$XDG_STATE_HOME/rustpad` profile (normally
`~/.local/state/rustpad`), accept the recovery prompt with **Restore** and then
save or **Discard** deliberately. Drafts remain in the journal until you save
or discard them. If the file also changed on disk, RustPad opens the current
disk copy and the recovered draft separately so neither is overwritten. See
[Recovery and sessions](recovery.md).

### Which features are optional?

Every default function—files, editing, search, formatting, tools, themes,
preferences, shortcuts, toolbar, macros and configured user commands—works
without any extension. Only the **extension host** is optional: the default
`ExtensionHostConfig` enables no extensions and grants no capabilities, and an
extension must be explicitly opted in and granted each capability. Configured
user commands are also opt-in configuration and run only from an explicit
editor action. See [Extensions](extensions.md), [User commands](user-commands.md)
and [Known feature differences](differences.md).

## Profiles and data locations

| Purpose | Location |
| --- | --- |
| Preferences | `$XDG_CONFIG_HOME/rustpad/settings.toml` or `~/.config/rustpad/settings.toml` (legacy `config.toml` is also read when `settings.toml` is absent) |
| Session, draft journal, backups, recents, folder-replace backups | `$XDG_STATE_HOME/rustpad` or `~/.local/state/rustpad` |

Empty or relative `XDG_CONFIG_HOME`/`XDG_STATE_HOME` values are ignored. The
session profile is private (mode `0700` for directories, `0600` for files) and
is never placed beside your documents. Removing or purging the package does not
delete these user files.
