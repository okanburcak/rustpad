//! RustPad application. Shell modules depend only on `ports`, which collects
//! the shared contracts, the editor interface and the storage interface.

pub mod documents;
pub mod launch;
pub mod ports;
pub mod shell;
pub mod tabs;
pub mod wiring;

pub mod appearance;
pub mod conflicts;
pub mod encoding;
pub mod extensions;
pub mod find_dialog;
pub mod recents;
pub mod replace_preview;
pub mod results;
pub mod session;
pub mod workspace;

/// The T063 edit-permission policy (explicit, viewer and filesystem
/// restrictions). The same source is compiled here so every tab uses it
/// without adding a new crate edge to the locked dependency graph.
#[path = "../../document/src/readonly/mod.rs"]
pub mod readonly;

// Compile the v0.4 live release suite into the library test target as well as
// the integration test target, so both `cargo test --lib` and
// `cargo test --workspace` run the T066 app tests under their exact names.
#[cfg(test)]
#[allow(unused_extern_crates)]
extern crate self as rustpad_app;

#[cfg(test)]
include!("../../../tests/releases/v04/mod.rs");

#[cfg(test)]
mod release_v05 {
    use crate as rustpad_app;
    include!("../../../tests/releases/v05/mod.rs");
}

#[cfg(test)]
mod release_v06 {
    use crate as rustpad_app;
    include!("../../../tests/releases/v06/mod.rs");
}

#[cfg(test)]
mod release_v10 {
    use crate as rustpad_app;
    include!("../../../tests/releases/v10/mod.rs");
}
pub mod jobs;
pub mod jobs_ui;
pub mod keymap;
pub mod preferences;
pub mod startup;
pub mod theme_editor;
