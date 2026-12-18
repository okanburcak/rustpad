//! Folder workspace browser (T062).
//!
//! * [`model`] contains bounded one-level directory enumeration and the
//!   GTK-independent lazy tree model. It applies entry, scan, depth and row
//!   safeguards; skips special files; detects symlink loops; supports hidden
//!   files and synchronous reveal for tests/tools.
//! * [`panel`] is the live GTK collapsible side panel. Directory expansion runs
//!   through the shared bounded [`crate::jobs::JobScheduler`] and results are
//!   applied on the GTK thread, so a large directory never freezes the window
//!   or creates a thread per directory. Refresh, reveal-active-file,
//!   hidden-files toggle and open-in-tab actions are exposed as methods.
//! * [`wiring`] optionally installs the panel and its `win.workspace-*` actions
//!   into the real [`crate::shell::Shell`] without editing shared wiring.
//!
//! Storage and opening always go through the shell's product storage when the
//! panel is installed in the shell; the standalone panel accepts an injected
//! opener for tests.

pub mod model;
pub mod panel;
pub mod wiring;

pub use model::{
    check_openable, list_directory, list_directory_cancellable, normalize_absolute, DirectoryEntry,
    DirectoryListing, EntryKind, EnumerationOptions, FolderModel, VisibleRow, WorkspaceError,
    WorkspaceModel, DEFAULT_MAX_DEPTH, DEFAULT_MAX_ENTRIES, DEFAULT_MAX_SCANNED_ENTRIES,
    DEFAULT_MAX_VISIBLE_ROWS,
};
pub use panel::{OpenCallback, WorkspacePanel};
pub use wiring::{
    install, install_at, install_with, WorkspaceWiring, CHANGE_ROOT_ACTION, HIDDEN_ACTION,
    OPEN_FOLDER_ACTION, OPEN_IN_TAB_ACTION, OPEN_SELECTED_ACTION, REFRESH_ACTION, REVEAL_ACTION,
    TOGGLE_ACTION,
};

#[cfg(test)]
mod tests;
