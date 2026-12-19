# Bundled dependency notices

RustPad is built from Rust crates pinned in `Cargo.lock` and dynamically uses
the Ubuntu GTK 4 / GtkSourceView 5 stack. This page summarizes the third-party
components so reviewers and distributors can identify them. It is a notice
summary, not a replacement for the full license texts shipped with each
upstream crate and system package.

## Rust crates linked into the release binary

Direct third-party Rust dependencies in `Cargo.lock` (workspace crates are
`rustpad-*` and are not third-party):

| Crate | Version | Used for | Upstream license summary |
| --- | --- | --- | --- |
| `gtk4` / `gdk4` / `gsk4` / `gio` / `glib` / `pango` / `cairo-rs` / `graphene-rs` | 0.9.x / 0.20.x | GTK 4, GIO, GLib, Pango, Cairo and Graphene bindings | MIT |
| `sourceview5` / `sourceview5-sys` | 0.9.x | GtkSourceView 5 bindings | MIT |
| `serde` / `serde_json` | 1.0.x | Extension and manifest JSON messaging | MIT OR Apache-2.0 |
| `toml_edit` | 0.22.x | Versioned settings parsing/rendering preserving unknown fields | MIT OR Apache-2.0 |
| `pcre2-sys` | 0.2.x | Raw PCRE2 bindings with match/depth/heap limits | Unlicense OR MIT for the binding; bundled PCRE2 uses BSD-3-Clause |
| `base64` | 0.22.x | Base64 tool | MIT OR Apache-2.0 |
| `crc32fast` | 1.5.x | CRC-32 checksum tool | MIT OR Apache-2.0 |
| `sha2` | 0.10.x | SHA-256 checksum tool | MIT OR Apache-2.0 |
| `uuid` | 1.29.x | System-random UUID v4 generation | Apache-2.0 OR MIT |
| `libc` | 0.2.x | Unix process-group polling/termination for user commands | MIT OR Apache-2.0 |

Transitive Rust crates pinned in `Cargo.lock` (for example `bitflags`,
`cfg-if`, `digest`, `generic-array`, `getrandom`, `indexmap`, `itoa`, `memchr`,
`proc-macro2`, `quote`, `smallvec`, `syn`, `toml`, `unicode-ident` and
similar build/support crates, plus target-specific `windows-*`/`wasm-*` entries
that are not linked on Ubuntu) carry their own upstream license terms; consult
the crate metadata and license files in the Cargo registry cache for the exact
texts. They are MIT, Apache-2.0, BSD-3-Clause, Unicode-3.0, Zlib or Unlicense
licensed upstream. No third-party Rust crate source is modified by RustPad.

## System libraries and runtime packages

The Ubuntu package depends on the distribution's shared libraries rather than
bundling them:

- **GTK 4** (`libgtk-4-1`) and **GtkSourceView 5** (`libgtksourceview-5-0`),
  together with their GLib, GIO, GObject, Pango, Cairo, GdkPixbuf, HarfBuzz,
  fontconfig and related desktop dependencies. GTK and GtkSourceView are
  distributed under LGPL-2.1-or-later by their upstream projects.
- **PCRE2** is compiled through `pcre2-sys`; PCRE2's BSD
  notice applies to the regex engine.
- Standard Ubuntu C library/runtime components (glibc, X11/Wayland libraries on
  a desktop session) are supplied by the operating system, not inside the
  RustPad package.

## Bundled resources

- `resources/desktop/io.github.rustpad.RustPad.svg` and
  `resources/desktop/io.github.rustpad.RustPad.desktop` are RustPad's launcher
  icon and desktop entry.
- `resources/themes/` contains the built-in RustPad light and dark style
  definitions; `resources/shell/shell.css` contains shell styling.
- GtkSourceView language definition files (*.lang) are discovered from the
  installed GtkSourceView data directory; they are not vendored in this
  repository.

RustPad runs editing, formatting and recovery locally. Configured commands
and enabled extensions run with your account’s operating-system permissions,
including its access to the network. The extension protocol’s capabilities
control the editor data and operations that RustPad exposes to the extension.
