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
