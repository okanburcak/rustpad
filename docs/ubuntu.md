# Building RustPad on Ubuntu

Use Ubuntu 24.04 LTS with stable Rust and Cargo. The build container selects
the toolchain. Workspace checks also use rustfmt and Clippy.

The contracts crate uses only the Rust standard library. Install
`build-essential` for the native linker. From the repository root,
`cargo build -p rustpad-contracts` builds the library and
`cargo test -p rustpad-contracts` runs its tests without a display.
Cargo resolves dependencies across the workspace, so an offline build
needs the workspace registry index and dependency cache prepared in advance.

The desktop build also needs `pkg-config`, `libgtk-4-dev` and
`libgtksourceview-5-dev`. Keep the 0.9 Rust bindings within the GTK 4.8
and GtkSourceView 5.6 API levels. The standalone prototype in `spikes/gtk`
is excluded from the workspace.

For headless integration tests install `xvfb` and `xauth`. Run
`xvfb-run -a cargo test --workspace -- --test-threads=1` to serialize GTK
tests on a virtual display.

## T025 verification record

The Ubuntu CI runner isolates XDG settings and uses an in-memory GSettings
backend. The release probe gets a temporary home and a separate configuration
directory. Its last stdout line must be a JSON object with all ten required
boolean results. A failed measurement or initialization returns a failure exit
code. The runner rejects missing results, non-boolean values and failed checks.

The probe presents the same GTK window as desktop launch. It checks style tags
on JSON, XML and Rust tokens, switches the language of one tab, edits and
reopens Turkish text, and cancels a dirty close. It also checks selection
formatting and undo in unnamed tabs, mixed XML content, and the line and
column of an invalid selection after non-ASCII text.

The T025 workspace tests additionally exercise GTK clipboard paste and the
registered shortcuts. They answer the real close and quit dialogs and check
the bytes written on Save. For partial failure, one file becomes a directory,
another gets an external edit while its tab stays clean, and a third has a
pending edit. Save All must report the blocked file, preserve its buffer,
leave the external edit intact and write the third file. Quit uses one decision
for all modified tabs. Cancelling a filename chooser stops the remaining batch
and leaves all tabs open.

### Local evidence on Ubuntu 24.04.5 LTS

- Standalone rustfmt checks passed for the workspace library roots, application
  binary and integration suites, and GTK spike entry point. Shell syntax and
  Git whitespace checks passed. The CI JSON parser accepted a complete success
  report and rejected empty, numeric and false results in isolation.
- No live desktop was attached. Xvfb failed to bind local display sockets
  and XOpenDisplay returned no display. The GTK and GtkSourceView development
  packages were unavailable through pkg-config. No release binary was present.
- Cargo checks belong to the coordinator. Compilation, Clippy, workspace and
  prototype tests, the prototype probe, the release self-test and independent
  keyboard/clipboard automation remain unverified. A physical desktop session
  and native Save As chooser interaction also remain unmeasured.
