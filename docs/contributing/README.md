# RustPad contributor guide

This guide covers building, testing, packaging and documenting RustPad 1.0.0 on
Ubuntu. It complements the [user guide](../user/README.md) and the engineering
records in [docs/engine.md](../engine.md) and the other files under `docs/`.

## Start here

- [Ubuntu development](ubuntu-development.md) — prerequisites, build commands,
  workspace tests under Xvfb, self-test, CI script, benchmarks and test rules.
- [Architecture and invariants](architecture.md) — workspace crates, profile
  and settings formats, extension/macro/user-command boundaries, and where
  focused tests are registered.
- [Packaging and signed APT publishing](packaging.md) — repeatable `.deb`
  build, desktop launcher, local staging with a disposable signing key,
  approval rules for public publication and data preservation.

The user-facing guide source lives in [docs/user/](../user/README.md). The
focused documentation checks live in [docs/user/tests.rs](../user/tests.rs) and
are registered by `crates/app/tests/t101_guides.rs`; they verify that required
topics, default formatters, dirty-tab recovery and optional features are
documented, and that every relative link and referenced repository path/command
resolves.

## Development ground rules

- Keep Ubuntu 24.04 LTS support and the GTK 4.8 / GtkSourceView 5.6 API floor.
  Use the pinned `gtk4 = 0.9.7` and `sourceview5 = 0.9.1` crates already in
  `Cargo.lock`; do not add custom Cargo config, toolchain pins or build scripts.
- Preserve all earlier behavior and tests (v0.1–v0.6). Do not remove tests or
  weaken acceptance checks.
- Names of new registered Rust tests begin with the lowercase ticket id and an
  underscore (for example `t101_...`), and exercise the real code path or real
  GTK window rather than mock substitutes.
- Run GTK tests through the shared `gtk_thread` helper on one test thread.
  Xvfb coverage is not advertised as physical desktop, compositor pointer or
  native IME coverage.
- Never store user content, crash drafts, credentials or private keys in the
  source tree, build artifacts or workflow logs.
- Preserve exact file bytes (BOMs, line endings, missing final newline) unless
  the user explicitly converts them. Reject stale revisions and never edit
  read-only documents or the large-file viewer placeholder.
- Keep default functions intrinsic. Extensions are optional, opt-in and
  capability-gated; user commands run only from an explicit action and pass
  each argument directly to the process API.

## Documentation expectations

- Update the matching page in [docs/user/](../user/README.md) or this directory
  when behavior, defaults, limits, menu/shortcut reachability or packaging
  commands change.
- Every relative link and referenced repository path or script in these guides
  must exist. The `t101_*` tests in `docs/user/tests.rs` parse markdown links
  and repository-relative paths/commands and fail if a reference is broken.
- State measured numbers and known misses honestly, with the environment and
  method. Record optional features, default-formatter settings, recovery steps,
  profile locations, data preservation on uninstall and bundled dependency
  notices explicitly.
