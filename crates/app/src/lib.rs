//! RustPad application. Shell modules depend only on `ports`, which collects
//! the shared contracts, the editor interface and the storage interface.

pub mod documents;
pub mod launch;
pub mod ports;
pub mod shell;
pub mod tabs;
pub mod wiring;

pub mod appearance;
pub mod find_dialog;
pub mod replace_preview;
pub mod results;
pub mod recents;
pub mod encoding;
pub mod conflicts;
pub mod workspace;
