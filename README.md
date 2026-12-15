<p align="center">
  <img src="resources/desktop/io.github.rustpad.RustPad.svg" width="100" height="100" alt="RustPad icon">
</p>

<h1 align="center">RustPad</h1>

<p align="center"><strong>A native Ubuntu text editor with built-in JSON and XML tools.</strong></p>
<p align="center">v0.1 · Rust · GTK 4 · GtkSourceView 5</p>
<p align="center">
  <a href="#build-and-run">Build and run</a> ·
  <a href="#keyboard-shortcuts">Keyboard shortcuts</a> ·
  <a href="#verification">Verification</a>
</p>

<p align="center">
  <img src="docs/images/rustpad-v0.1.png" width="960" alt="RustPad with settings.json and workspace.xml open in tabs, showing syntax-highlighted JSON with line numbers">
</p>

## What you can do

- **Work across files.** Open several files in tabs, drag to reorder them, and drop local files onto the tab bar. Line numbers, word wrap, and zoom help with dense documents.
- **Format where you’re editing.** Pretty-print, minify, or validate JSON and XML in the selection or the whole tab, including untitled tabs. One Undo reverses a formatting edit. Invalid input stays intact and RustPad reports its line and column.
- **Control highlighting.** RustPad detects languages automatically and lets you choose a language or plain text for a single tab.
- **Save with confidence.** RustPad preserves supported byte-order marks and line endings, uses atomic file replacement, and offers Save, Discard, or Cancel when closing with unsaved changes.

## Build and run

On **Ubuntu 24.04 LTS**, install the system libraries and use a stable Rust toolchain.

```bash
sudo apt install build-essential pkg-config libgtk-4-dev libgtksourceview-5-dev
git clone https://github.com/okanburcak/rustpad.git
cd rustpad
cargo build --locked --release --bin rustpad
./target/release/rustpad
```

Pass paths to open them in tabs. Quote names containing spaces.

```bash
./target/release/rustpad "İstanbul notes.txt" settings.json
```

## Keyboard shortcuts

| Action | Shortcut |
| --- | --- |
| New tab | `Ctrl+N` |
| Open files | `Ctrl+O` |
| Save | `Ctrl+S` |
| Save As | `Ctrl+Shift+S` |
| Undo | `Ctrl+Z` |
| Pretty-print JSON or XML | `Ctrl+Alt+F` |
| Minify JSON or XML | `Ctrl+Alt+M` |
| Validate JSON or XML | `Ctrl+Alt+V` |

## Verification

The [verified v0.1 revision](https://github.com/okanburcak/rustpad/commit/8484d268987bc6cc9594510aa7d12174b81495d1) passed 268 workspace tests, two prototype tests, Clippy with warnings denied, and a release build on Ubuntu. The executable passed its self-test and a separate Xvfb keyboard and clipboard check. Physical desktop appearance, keyboard layouts, and the native Save As chooser still need hands-on testing.

```bash
sudo apt install xvfb xauth dbus-x11
xvfb-run -a dbus-run-session -- ./target/release/rustpad --self-test
```

See the [build notes](docs/ubuntu.md), [editor architecture](docs/engine.md), and [Ubuntu CI workflow](.github/workflows/ci.yml) for more detail.
