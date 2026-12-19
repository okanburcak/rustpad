# Installation on Ubuntu

RustPad 1.0.1 targets **Ubuntu 24.04 LTS (amd64)** with GTK 4.8 or newer and
GtkSourceView 5.6 APIs. The runtime packages are `libgtk-4-1` and
`libgtksourceview-5-0`; the build needs `pkg-config`, `libgtk-4-dev` and
`libgtksourceview-5-dev`.

## Install the Ubuntu package

Download `rustpad_1.0.1_amd64.deb` and `SHA256SUMS` from the
[v1.0.1 GitHub Release](https://github.com/okanburcak/rustpad/releases/tag/v1.0.1)
into the same directory. Check the download and install it with APT:

```bash
sha256sum --ignore-missing -c SHA256SUMS && sudo apt install ./rustpad_1.0.1_amd64.deb
```

APT installs the required runtime libraries, `/usr/bin/rustpad`, the application
menu entry and its icon. Open **RustPad** from the Ubuntu application menu or
run it with files from a terminal:

```bash
rustpad "İstanbul notes.txt" settings.json
```

To check the installed desktop entry from a terminal, run
`gtk-launch io.github.rustpad.RustPad`.

Package upgrades replace the installed files and keep your profiles and drafts.

## Signed APT repository

The RustPad APT repository is a signed repository whose metadata is verified by
APT. Its suite and component are recorded by the publisher and its `.sources`
file scopes the RustPad key with `Signed-By=` (the signed metadata uses an
`InRelease` file, and package `Filename` entries are relative to the repository
root). Follow the repository's published `rustpad.sources` and keyring
instructions for the repository URL; after installing them:

```bash
sudo apt update
sudo apt install rustpad
```

Public publication stays disabled until the repository opts in to signed
publication. The repository setup, key placement, staging checks and local
publisher commands used to produce it are described in the
[packaging contributor guide](../contributing/packaging.md) and in
[docs/development-apt.md](../development-apt.md).

## Build from source

These steps work on Ubuntu 24.04 LTS even when `cargo` is not installed yet.

1. Install native dependencies, test tools and Git:

   ```bash
   sudo apt update
   sudo apt install build-essential pkg-config libgtk-4-dev libgtksourceview-5-dev \
     libxtst6 curl git xvfb xauth dbus-x11
   ```

2. Install the official stable Rust toolchain if `cargo` is missing:

   ```bash
   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
   source "$HOME/.cargo/env"
   cargo --version
   ```

   If a new shell still cannot find `cargo`, add `$HOME/.cargo/bin` to `PATH`.

3. Clone the source and build the release binary:

   ```bash
   git clone https://github.com/okanburcak/rustpad.git
   cd rustpad
   git checkout v1.0.1
   cargo build --locked --release --bin rustpad
   ```

4. Install the executable on `PATH`:

   ```bash
   install -Dm755 target/release/rustpad "$HOME/.local/bin/rustpad"
   ```

   Alternatively install it system-wide with
   `sudo install -Dm755 target/release/rustpad /usr/local/bin/rustpad`.

5. Install the desktop entry and icon from the checked-in resources:

   ```bash
   install -Dm644 resources/desktop/io.github.rustpad.RustPad.svg \
     "$HOME/.local/share/icons/hicolor/scalable/apps/io.github.rustpad.RustPad.svg"
   install -Dm644 resources/desktop/io.github.rustpad.RustPad.desktop \
     "$HOME/.local/share/applications/io.github.rustpad.RustPad.desktop"
   ```

More build and headless-test details are in [docs/ubuntu.md](../ubuntu.md) and
the [Ubuntu development guide](../contributing/ubuntu-development.md).

## Upgrade, uninstall and user data

Upgrade through APT or by replacing the binary; the session and preferences
profiles remain compatible with v0.1–v0.6 data (legacy v0.1 sessions are read
without modifying them).

Remove the program without touching user data:

```bash
sudo apt remove rustpad
```

or, for a packaged install:

```bash
sudo apt purge rustpad
```

Manual installs can remove the installed binary, desktop entry and icon:

```bash
rm -f "$HOME/.local/bin/rustpad"
rm -f "$HOME/.local/share/applications/io.github.rustpad.RustPad.desktop"
rm -f "$HOME/.local/share/icons/hicolor/scalable/apps/io.github.rustpad.RustPad.svg"
```

**User data is preserved on removal and purge.** RustPad never stores your
documents in the package tree. Preferences remain in `~/.config/rustpad` (or
`$XDG_CONFIG_HOME/rustpad`) and sessions, recovery drafts, recent files and
replace backups remain in `~/.local/state/rustpad` (or `$XDG_STATE_HOME/rustpad`).
Delete those directories yourself only if you deliberately want to discard
preferences or recovery history.
