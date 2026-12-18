//! Storage boundary for custom keyboard shortcuts.
//!
//! The preferences layer owns the on-disk TOML document. The keymap only needs
//! to read and replace the map of customised actions, so any settings file
//! (real or a test mock) can back it through [`KeymapStore`]. Values use the
//! canonical GTK accelerator spelling; an empty string records an explicitly
//! cleared shortcut and therefore differs from an absent entry (the default).

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fmt;
use std::rc::Rc;

/// Failure reported by a settings store while reading or saving shortcuts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoreError {
    Read(String),
    Write(String),
}

impl fmt::Display for StoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::Read(message) => write!(formatter, "could not read shortcuts: {message}"),
            StoreError::Write(message) => write!(formatter, "could not save shortcuts: {message}"),
        }
    }
}

impl std::error::Error for StoreError {}

/// Minimal settings interface used by the keymap.
pub trait KeymapStore {
    /// Return the stored custom shortcuts. Only modified actions are expected,
    /// but unknown keys must be tolerated and preserved by the caller.
    fn load_shortcuts(&self) -> Result<BTreeMap<String, String>, StoreError>;

    /// Replace the stored shortcut map. Unknown entries handed back by
    /// `load_shortcuts` are included untouched by the keymap.
    fn save_shortcuts(&self, shortcuts: &BTreeMap<String, String>) -> Result<(), StoreError>;
}

impl<T: KeymapStore + ?Sized> KeymapStore for Rc<T> {
    fn load_shortcuts(&self) -> Result<BTreeMap<String, String>, StoreError> {
        (**self).load_shortcuts()
    }

    fn save_shortcuts(&self, shortcuts: &BTreeMap<String, String>) -> Result<(), StoreError> {
        (**self).save_shortcuts(shortcuts)
    }
}

impl<T: KeymapStore + ?Sized> KeymapStore for Box<T> {
    fn load_shortcuts(&self) -> Result<BTreeMap<String, String>, StoreError> {
        (**self).load_shortcuts()
    }

    fn save_shortcuts(&self, shortcuts: &BTreeMap<String, String>) -> Result<(), StoreError> {
        (**self).save_shortcuts(shortcuts)
    }
}

/// In-memory settings store for tests and previews.
#[derive(Debug, Default)]
pub struct MemoryKeymapStore {
    entries: RefCell<BTreeMap<String, String>>,
    load_error: RefCell<Option<String>>,
    save_error: RefCell<Option<String>>,
    saves: Cell<usize>,
}

impl MemoryKeymapStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_entries<I, K, V>(entries: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let store = Self::new();
        {
            let mut current = store.entries.borrow_mut();
            for (action, value) in entries {
                current.insert(action.into(), value.into());
            }
        }
        store
    }

    /// A snapshot of the currently stored map.
    pub fn entries(&self) -> BTreeMap<String, String> {
        self.entries.borrow().clone()
    }

    pub fn stored(&self, action: &str) -> Option<String> {
        self.entries.borrow().get(action).cloned()
    }

    pub fn set_raw(&self, action: impl Into<String>, value: impl Into<String>) {
        self.entries
            .borrow_mut()
            .insert(action.into(), value.into());
    }

    pub fn remove_raw(&self, action: &str) {
        self.entries.borrow_mut().remove(action);
    }

    pub fn fail_loads(&self, message: impl Into<String>) {
        *self.load_error.borrow_mut() = Some(message.into());
    }

    pub fn fail_saves(&self, message: impl Into<String>) {
        *self.save_error.borrow_mut() = Some(message.into());
    }

    pub fn clear_save_failure(&self) {
        self.save_error.borrow_mut().take();
    }

    pub fn clear_load_failure(&self) {
        self.load_error.borrow_mut().take();
    }

    /// Number of successful saves, useful for retry tests.
    pub fn saves(&self) -> usize {
        self.saves.get()
    }
}

impl KeymapStore for MemoryKeymapStore {
    fn load_shortcuts(&self) -> Result<BTreeMap<String, String>, StoreError> {
        if let Some(message) = self.load_error.borrow().clone() {
            return Err(StoreError::Read(message));
        }
        Ok(self.entries.borrow().clone())
    }

    fn save_shortcuts(&self, shortcuts: &BTreeMap<String, String>) -> Result<(), StoreError> {
        if let Some(message) = self.save_error.borrow().clone() {
            return Err(StoreError::Write(message));
        }
        *self.entries.borrow_mut() = shortcuts.clone();
        self.saves.set(self.saves.get() + 1);
        Ok(())
    }
}
