//! T098 preferences dialog, settings controller and toolbar editor.
//!
//! * [`model`] provides the transactional [`PreferencesSession`] layered on
//!   the versioned TOML settings crate.  Draft edits never touch disk until an
//!   explicit Apply saves them; unknown future fields survive the save and an
//!   invalid file remains untouched until the user deliberately repairs it.
//! * [`toolbar`] provides the GTK-free [`ToolbarModel`] for toolbar visibility,
//!   ordering and reset controls.
//! * The live GTK dialog, wiring, macros and configured user-command actions
//!   are implemented in [`crate::wiring::preferences`] and re-exported here so
//!   callers can use either module path.

pub mod model;
pub mod toolbar;

pub use model::PreferencesSession;
pub use toolbar::{apply_toolbar_model, ToolbarEditor, ToolbarEntry, ToolbarModel};

pub use crate::wiring::preferences::{
    open_preferences, show_dialog, show_dialog_for_shell, PreferencesDialog, PreferencesWiring,
    PREFERENCES_ACTION,
};
