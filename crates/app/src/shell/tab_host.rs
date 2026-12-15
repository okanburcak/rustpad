//! Tab host: a GtkNotebook with one real `SourceEngine` per document.
//!
//! Each tab owns its engine (and therefore its single undo history) and the
//! storage `FileState` that remembers path, BOM/encoding and the saved text.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

use gtk::prelude::*;
use rustpad_storage::files::FileState;

use crate::ports::{DocumentId, EditorEngine, FileStore, SourceEngine, StorageError};

pub struct Tab {
    engine: SourceEngine,
    page: gtk::ScrolledWindow,
    label: gtk::Label,
    untitled_name: String,
    file: RefCell<FileState>,
}

impl Tab {
    pub fn id(&self) -> DocumentId {
        self.engine.version().document
    }

    pub fn engine(&self) -> &SourceEngine {
        &self.engine
    }

    pub fn page(&self) -> &gtk::ScrolledWindow {
        &self.page
    }

    pub fn path(&self) -> Option<PathBuf> {
        self.file.borrow().path().map(Path::to_path_buf)
    }

    /// File name, or "Untitled N".
    pub fn title(&self) -> String {
        self.file
            .borrow()
            .path()
            .and_then(Path::file_name)
            .map_or_else(
                || self.untitled_name.clone(),
                |name| name.to_string_lossy().into_owned(),
            )
    }

    /// Title with a leading `*` while the buffer has unsaved edits. Uses the
    /// cheap buffer flag so typing in large files stays fast.
    pub fn display_title(&self) -> String {
        if self.engine.buffer().is_modified() {
            format!("*{}", self.title())
        } else {
            self.title()
        }
    }

    /// Exact check against the last saved text (undoing back to the saved
    /// text makes the document clean again).
    pub fn is_dirty(&self) -> bool {
        self.engine.buffer().is_modified() && self.file.borrow().is_dirty(&self.engine.text())
    }

    /// Untitled, never edited and empty: may be replaced by an opened file.
    pub fn is_pristine(&self) -> bool {
        let buffer = self.engine.buffer();
        self.file.borrow().path().is_none()
            && buffer.char_count() == 0
            && !buffer.can_undo()
            && !buffer.can_redo()
    }

    /// Replace the content with a loaded file, outside the undo history.
    pub fn load_file(&self, state: FileState, text: &str) {
        *self.file.borrow_mut() = state;
        self.engine.load(text);
        self.refresh();
    }

    /// Save to the current path, or to `path` when given (Save As). On
    /// failure the text and dirty state are untouched.
    pub fn save(&self, store: &dyn FileStore, path: Option<&Path>) -> Result<(), StorageError> {
        let text = self.engine.text();
        {
            let mut file = self.file.borrow_mut();
            match path {
                Some(path) => file.save_as(store, path, &text)?,
                None => file.save(store, &text)?,
            }
        }
        self.engine.buffer().set_modified(false);
        self.refresh();
        Ok(())
    }

    fn refresh(&self) {
        let title = self.display_title();
        self.label.set_text(&title);
        self.label
            .set_tooltip_text(self.path().map(|p| p.display().to_string()).as_deref());
    }
}

type Listener = Rc<dyn Fn()>;

pub struct TabHost {
    notebook: gtk::Notebook,
    tabs: RefCell<Vec<Rc<Tab>>>,
    untitled: Cell<u32>,
    listener: RefCell<Option<Listener>>,
}

impl TabHost {
    /// Requires an initialised GTK main thread.
    pub fn new() -> Rc<Self> {
        let notebook = gtk::Notebook::builder()
            .scrollable(true)
            .show_border(false)
            .hexpand(true)
            .vexpand(true)
            .build();
        let host = Rc::new(Self {
            notebook,
            tabs: RefCell::default(),
            untitled: Cell::new(0),
            listener: RefCell::default(),
        });
        let weak = Rc::downgrade(&host);
        host.notebook.connect_page_reordered(move |_, page, index| {
            if let Some(host) = weak.upgrade() {
                let mut tabs = host.tabs.borrow_mut();
                if let Some(old) = tabs
                    .iter()
                    .position(|tab| tab.page.upcast_ref::<gtk::Widget>() == page)
                {
                    let moved = tabs.remove(old);
                    tabs.insert(index as usize, moved);
                }
            }
        });
        host
    }

    pub fn notebook(&self) -> &gtk::Notebook {
        &self.notebook
    }

    /// Called whenever a tab title or dirty marker changes.
    pub fn set_listener(&self, listener: Listener) {
        *self.listener.borrow_mut() = Some(listener);
    }

    fn notify(&self) {
        let listener = self.listener.borrow().clone();
        if let Some(listener) = listener {
            listener();
        }
    }

    pub fn len(&self) -> usize {
        self.tabs.borrow().len()
    }

    pub fn is_empty(&self) -> bool {
        self.tabs.borrow().is_empty()
    }

    pub fn tabs(&self) -> Vec<Rc<Tab>> {
        self.tabs.borrow().clone()
    }

    pub fn tab(&self, id: DocumentId) -> Option<Rc<Tab>> {
        self.tabs.borrow().iter().find(|t| t.id() == id).cloned()
    }

    /// Iterate over all tabs.
    pub fn iter(&self) -> Vec<Rc<Tab>> {
        self.tabs.borrow().iter().cloned().collect()
    }

    pub fn tab_for_page(&self, page: &gtk::Widget) -> Option<Rc<Tab>> {
        self.tabs
            .borrow()
            .iter()
            .find(|t| t.page.upcast_ref::<gtk::Widget>() == page)
            .cloned()
    }

    pub fn current(&self) -> Option<Rc<Tab>> {
        let page = self.notebook.nth_page(self.notebook.current_page())?;
        self.tab_for_page(&page)
    }

    /// Add a blank, editable, untitled document and make it current.
    pub fn add_untitled(self: &Rc<Self>) -> Rc<Tab> {
        let n = self.untitled.get() + 1;
        self.untitled.set(n);
        self.add(format!("Untitled {n}"))
    }

    fn add(self: &Rc<Self>, untitled_name: String) -> Rc<Tab> {
        let engine = SourceEngine::new();
        engine.view().set_editable(true);
        let page = gtk::ScrolledWindow::builder()
            .child(engine.view())
            .hexpand(true)
            .vexpand(true)
            .build();
        let label = gtk::Label::new(Some(&untitled_name));
        let tab = Rc::new(Tab {
            engine,
            page,
            label,
            untitled_name,
            file: RefCell::new(FileState::untitled()),
        });
        let weak_tab = Rc::downgrade(&tab);
        let weak_host: Weak<Self> = Rc::downgrade(self);
        tab.engine.buffer().connect_modified_changed(move |_| {
            if let Some(tab) = weak_tab.upgrade() {
                tab.refresh();
            }
            if let Some(host) = weak_host.upgrade() {
                host.notify();
            }
        });
        self.tabs.borrow_mut().push(tab.clone());
        let index = self.notebook.append_page(&tab.page, Some(&tab.label));
        self.notebook.set_tab_reorderable(&tab.page, true);
        self.notebook.set_current_page(Some(index));
        tab.refresh();
        self.notify();
        tab
    }

    /// Notify after a file was loaded into or saved from a tab.
    pub fn changed(&self) {
        self.notify();
    }

    /// Remove a tab. The host always keeps one blank document open.
    pub fn close(self: &Rc<Self>, id: DocumentId) -> bool {
        let Some(tab) = self.tab(id) else {
            return false;
        };
        if let Some(index) = self.notebook.page_num(&tab.page) {
            self.notebook.remove_page(Some(index));
        }
        self.tabs.borrow_mut().retain(|t| t.id() != id);
        if self.is_empty() {
            self.add_untitled();
        }
        self.notify();
        true
    }
}
