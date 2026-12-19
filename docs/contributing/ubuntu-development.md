# Ubuntu development

RustPad is developed on **Ubuntu 24.04 LTS** with stable Rust and Cargo. The
workspace builds with standard crates.io dependencies; GTK and GtkSourceView
development packages come from Ubuntu.

## Prerequisites

Install the native build and test tools:

```bash
sudo apt update
sudo apt install build-essential pkg-config libgtk-4-dev libgtksourceview-5-dev \
  libxtst6 curl git xvfb xauth dbus-x11
```

If `cargo` is missing, install the official stable Rust toolchain, include
`rustfmt` and `clippy`, and add Cargo to the current shell:

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"
cargo --version
```

Workspace checks also need `python3` (the CI script parses JSON and uses it for
the release probe). An offline build needs the workspace registry index and
dependency cache prepared in advance; Cargo resolves dependencies across the
workspace.

## Build and run

From the repository root:

```bash
cargo build --locked --release --bin rustpad
```

Run the binary with one or more files (quote paths with spaces or Turkish
characters):

```bash
./target/release/rustpad "İstanbul notes.txt" settings.json
```

The contracts crate is standard-library-only and builds without GTK:

```bash
cargo build -p rustpad-contracts
cargo test -p rustpad-contracts
```

The GTK prototype in `spikes/gtk` is a separate, excluded Cargo package. Its
tests and finite `--probe` mode are part of the full CI script.

## Tests and checks

Run the full pipeline (formatting, Clippy with warnings denied, workspace tests
under Xvfb, release build, `--self-test` probe, GUI harness and GTK prototype
tests/probe):

```bash
bash scripts/ci/check.sh
```

The script isolates XDG profile directories, uses
`GSETTINGS_BACKEND=memory`, runs GTK tests under `xvfb-run` with
`dbus-run-session`, and can skip slow self-test/probe stages with
`RUSTPAD_SKIP_SLOW=1` during local iteration. For direct workspace test runs:

```bash
xvfb-run -a cargo test --locked --workspace -- --test-threads=1
```

Useful focused commands:

```bash
cargo fmt --all -- --check
cargo clippy --locked --workspace -- -D warnings
cargo test --locked -p rustpad-app --test release_v06 -- --test-threads=1
cargo test --locked -p rustpad-app --test release_v10 -- --test-threads=1
cargo test --locked -p rustpad-app --test t100_package -- --test-threads=1
cargo test --locked -p rustpad-app --test t101_guides -- --test-threads=1
./target/release/rustpad --self-test
```

`--self-test` expects an initialized display (run it under Xvfb) and a fresh
profile; its final stdout line is a JSON object whose required boolean checks
(`json_highlight`, `xml_highlight`, `rust_highlight`, `language_override`,
`selection_undo`, `xml_mixed_content`, `error_location`, `two_tabs`,
`save_reopen`, `dirty_cancel`) must all be true. A failure returns a nonzero exit
code.

The full CI script is also used by `.github/workflows/ci.yml`. The startup
profile can be captured with `RUSTPAD_STARTUP_PROFILE=1` or
`RUSTPAD_STARTUP_PROFILE_OUT=<path>`; see
[docs/performance/startup.md](../performance/startup.md). Benchmark recipes and
the v0.6 comparison method are in
[docs/performance/v0.6-verification.md](../performance/v0.6-verification.md)
and [benchmarks/runner/README.md](../../benchmarks/runner/README.md); generated
fixtures belong in private temporary directories, never the repository.

## Test rules

- Every ticket adds at least one meaningful registered Rust test prefixed with
  its lowercase ticket id and underscore (`t101_...`).
- Use the real app/GTK window and real filesystem storage for integration
  behavior, not a mock replacement. Headless doubles are for module tests.
- Run all GTK work on the dedicated GTK thread (`gtk_thread::run`) and serialize
  GTK tests (`--test-threads=1`).
- Tests must finish unattended, avoid hardcoded pass flags and not depend on a
  physical desktop. Do not remove earlier tests.
- Keep runtime/rerun-safe tests isolated in fresh private temporary profiles; a
  failed save or recovery test must leave no stray files outside its temp dir.

## Documentation checks

The user and contributor guides are verified by registered tests in
`docs/user/tests.rs` (registered from `crates/app/tests/t101_guides.rs`):

```bash
cargo test --locked -p rustpad-app --test t101_guides -- --test-threads=1
```

Those tests check markdown links, repository-relative paths and commands,
required topic coverage, default formatter registration/settings, optional
feature identification and a real dirty-draft recovery path plus settings
preservation behavior. Update the tests alongside guide changes.

## Headless limits

Xvfb tests validate widget, buffer, mark, tag, style-scheme, action, undo and
storage behavior. They do not cover physical desktop pointer automation,
compositor behavior, native input-method preedit/commit interaction or the
native Save As chooser. Keep the documented limitation notes accurate when
reporting verification evidence.
