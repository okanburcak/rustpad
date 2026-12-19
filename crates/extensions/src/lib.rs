//! RustPad extensions support.
pub mod api;
pub mod host;

// Re-exported for the GTK application wiring so it can build and inspect
// extension arguments without adding a second direct serde_json dependency to
// the app crate.
pub use serde_json;
