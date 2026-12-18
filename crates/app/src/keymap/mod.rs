//! T093 custom keyboard shortcuts.
//!
//! [`model`] is the GTK-free shortcut model: inspect actions, rebind, clear,
//! reset, detect conflicts (including native text bindings and the three
//! formatter shortcuts `pretty-print`/`minify`/`validate`), reject
//! desktop-reserved chords with an explicit explanation, and round-trip custom
//! bindings through a [`KeymapStore`].
//!
//! [`ui`] applies the model to the live GTK shell: the shortcut controller,
//! menu accelerator labels, toolbar tooltips and status messages all follow
//! the same effective bindings. It also provides the shortcuts editor panel
//! and dialog for users.

pub mod model;
pub mod store;
pub mod ui;

pub use model::{
    desktop_reservation, parse_accelerator, ActionEntry, ConflictInfo, DesktopReservation, Keymap,
    KeymapChange, KeymapError, KeymapNotice,
};
pub use store::{KeymapStore, MemoryKeymapStore, StoreError};
pub use ui::{
    accelerator_from_key_event, apply_to_shell, install, install_default, show_dialog,
    KeymapDialog, KeymapUi, ShortcutsPanel,
};

#[cfg(test)]
mod tests;
