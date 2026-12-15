//! Draggable tab bar with file-drop support.
//!
//! Tabs are identified by their stable `DocumentId`. The widget supports
//! reordering via drag-and-drop, file drops from the OS, dirty-state
//! indicators and full-path tooltips on hover. All callbacks are invoked
//! on the GTK main thread, after the bar's own state has been updated and
//! released, so a callback may freely query or change the bar.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk::glib;
use gtk::prelude::*;

use rustpad_contracts::DocumentId;

// ---------------------------------------------------------------------------
// Public helpers
// ---------------------------------------------------------------------------

/// Extract the basename for display, or "Untitled" when there is no path.
pub fn tab_label(path: Option<&Path>) -> String {
    path.and_then(|p| p.file_name())
        .map(|os| os.to_string_lossy().to_string())
        .unwrap_or_else(|| "Untitled".to_owned())
}

/// Extract the full path for a tooltip, or an empty string.
pub fn tab_tooltip(path: Option<&Path>) -> String {
    match path {
        Some(p) => p.to_string_lossy().to_string(),
        None => String::new(),
    }
}

/// The order after moving `dragged` to the position of `target`. Unknown IDs
/// leave the order unchanged.
pub fn moved_order(
    order: &[DocumentId],
    dragged: DocumentId,
    target: DocumentId,
) -> Vec<DocumentId> {
    let mut new_order = order.to_vec();
    let from = order.iter().position(|id| *id == dragged);
    let to = order.iter().position(|id| *id == target);
    if let (Some(from), Some(to)) = (from, to) {
        let id = new_order.remove(from);
        new_order.insert(to, id);
    }
    new_order
}

// ---------------------------------------------------------------------------
// Internal shared state (captured by GTK closures)
// ---------------------------------------------------------------------------

type IdCallback = Rc<dyn Fn(DocumentId)>;
type OrderCallback = Rc<dyn Fn(Vec<DocumentId>)>;
type FilesCallback = Rc<dyn Fn(Vec<PathBuf>)>;

struct TabEntry {
    id: DocumentId,
    path: Option<PathBuf>,
    widget: gtk::Box,
    label: gtk::Label,
    dirty_dot: gtk::Label,
    #[allow(dead_code)] // accessed in tests
    close_btn: gtk::Button,
}

#[derive(Default)]
struct TabBarState {
    tabs: Vec<TabEntry>,
    selected_id: Option<DocumentId>,
    on_tab_selected: Option<IdCallback>,
    on_tab_closed: Option<IdCallback>,
    on_tabs_reordered: Option<OrderCallback>,
    on_files_dropped: Option<FilesCallback>,
}

/// State plus the container, shared with signal handlers.
struct Shared {
    container: gtk::Box,
    state: RefCell<TabBarState>,
}

impl Shared {
    fn order(&self) -> Vec<DocumentId> {
        self.state.borrow().tabs.iter().map(|t| t.id).collect()
    }

    /// Rearrange entries and widgets to `ids` (unknown IDs are ignored,
    /// missing tabs keep their relative order at the end), then notify.
    fn apply_order(&self, ids: &[DocumentId]) {
        let callback = {
            let mut state = self.state.borrow_mut();
            let mut entries: Vec<TabEntry> = Vec::with_capacity(state.tabs.len());
            for id in ids {
                if let Some(pos) = state.tabs.iter().position(|t| t.id == *id) {
                    entries.push(state.tabs.remove(pos));
                }
            }
            entries.append(&mut state.tabs);
            for entry in &entries {
                self.container.remove(&entry.widget);
            }
            for entry in &entries {
                self.container.append(&entry.widget);
            }
            state.tabs = entries;
            state.on_tabs_reordered.clone()
        };
        if let Some(callback) = callback {
            callback(self.order());
        }
    }

    fn emit_selected(&self, id: DocumentId) {
        let callback = self.state.borrow().on_tab_selected.clone();
        if let Some(callback) = callback {
            callback(id);
        }
    }

    fn emit_closed(&self, id: DocumentId) {
        let callback = self.state.borrow().on_tab_closed.clone();
        if let Some(callback) = callback {
            callback(id);
        }
    }

    fn emit_files(&self, paths: Vec<PathBuf>) {
        let callback = self.state.borrow().on_files_dropped.clone();
        if let Some(callback) = callback {
            callback(paths);
        }
    }
}

// ---------------------------------------------------------------------------
// TabBar public widget
// ---------------------------------------------------------------------------

/// A horizontal tab bar supporting drag reorder and file drops.
///
/// Each tab shows a label (basename), a dirty-marker when the document has
/// unsaved changes, and a close button. Hovering shows the full path.
pub struct TabBar {
    scrolled: gtk::ScrolledWindow,
    shared: Rc<Shared>,
}

impl Default for TabBar {
    fn default() -> Self {
        Self::new()
    }
}

impl TabBar {
    /// Create an empty tab bar. Requires an initialised GTK main thread.
    pub fn new() -> Self {
        let container = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        container.set_css_classes(&["tab-bar"]);

        let scrolled = gtk::ScrolledWindow::new();
        scrolled.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Never);
        scrolled.set_child(Some(&container));
        scrolled.set_css_classes(&["tab-bar-scrolled"]);

        let shared = Rc::new(Shared {
            container: container.clone(),
            state: RefCell::new(TabBarState::default()),
        });

        // ----- File drop onto the tab bar -----
        let drop_target = gtk::DropTarget::new(
            gtk::gdk::FileList::static_type(),
            gtk::gdk::DragAction::COPY,
        );
        let weak = Rc::downgrade(&shared);
        drop_target.connect_drop(move |_, value, _, _| {
            let Some(shared) = weak.upgrade() else {
                return false;
            };
            let Ok(file_list) = value.get::<gtk::gdk::FileList>() else {
                return false;
            };
            let paths: Vec<PathBuf> = file_list
                .files()
                .iter()
                .filter_map(|file| file.path())
                .collect();
            if paths.is_empty() {
                return false;
            }
            shared.emit_files(paths);
            true
        });
        let highlight = container.downgrade();
        drop_target.connect_enter(move |_, _, _| {
            if let Some(container) = highlight.upgrade() {
                container.add_css_class("drag-over");
            }
            gtk::gdk::DragAction::COPY
        });
        let highlight = container.downgrade();
        drop_target.connect_leave(move |_| {
            if let Some(container) = highlight.upgrade() {
                container.remove_css_class("drag-over");
            }
        });
        container.add_controller(drop_target);

        Self { scrolled, shared }
    }

    /// The widget that should be placed in the window's tab area.
    pub fn widget(&self) -> &gtk::Widget {
        self.scrolled.upcast_ref()
    }

    /// Set the callback invoked when a tab is clicked / selected.
    pub fn on_tab_selected(&mut self, cb: Box<dyn Fn(DocumentId)>) {
        self.shared.state.borrow_mut().on_tab_selected = Some(Rc::from(cb));
    }

    /// Set the callback invoked when a tab's close button is clicked.
    pub fn on_tab_closed(&mut self, cb: Box<dyn Fn(DocumentId)>) {
        self.shared.state.borrow_mut().on_tab_closed = Some(Rc::from(cb));
    }

    /// Set the callback invoked when tabs have been reordered.
    pub fn on_tabs_reordered(&mut self, cb: Box<dyn Fn(Vec<DocumentId>)>) {
        self.shared.state.borrow_mut().on_tabs_reordered = Some(Rc::from(cb));
    }

    /// Set the callback invoked when files are dropped onto the tab bar.
    pub fn on_files_dropped(&mut self, cb: Box<dyn Fn(Vec<PathBuf>)>) {
        self.shared.state.borrow_mut().on_files_dropped = Some(Rc::from(cb));
    }

    // --- tab management ---

    /// Add a new tab. Returns false if a tab with the same ID already exists.
    pub fn add_tab(&mut self, id: DocumentId, path: Option<&Path>, dirty: bool) -> bool {
        if self.shared.state.borrow().tabs.iter().any(|t| t.id == id) {
            return false;
        }

        let label = gtk::Label::new(Some(&tab_label(path)));
        label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let tooltip = tab_tooltip(path);
        if !tooltip.is_empty() {
            label.set_tooltip_text(Some(&tooltip));
        }

        let dirty_dot = gtk::Label::new(Some("●"));
        dirty_dot.set_css_classes(&["tab-dirty-dot"]);
        dirty_dot.set_visible(dirty);

        let close_btn = gtk::Button::with_label("×");
        close_btn.set_css_classes(&["tab-close-btn"]);
        close_btn.set_focus_on_click(false);

        let widget = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        widget.set_css_classes(&["tab-widget"]);
        widget.append(&dirty_dot);
        widget.append(&label);
        widget.append(&close_btn);

        // --- Click to select ---
        let gesture = gtk::GestureClick::new();
        let weak = Rc::downgrade(&self.shared);
        gesture.connect_pressed(move |_, _, _, _| {
            if let Some(shared) = weak.upgrade() {
                shared.emit_selected(id);
            }
        });
        widget.add_controller(gesture);

        // --- Close button ---
        let weak = Rc::downgrade(&self.shared);
        close_btn.connect_clicked(move |_| {
            if let Some(shared) = weak.upgrade() {
                shared.emit_closed(id);
            }
        });

        // --- Drag source for reordering: the payload is the document ID ---
        let drag_source = gtk::DragSource::new();
        drag_source.set_actions(gtk::gdk::DragAction::MOVE);
        let payload = id.0.to_string();
        let dragged = widget.downgrade();
        drag_source.connect_prepare(move |_, _, _| {
            if let Some(widget) = dragged.upgrade() {
                widget.add_css_class("dragging");
            }
            let value = glib::Value::from(payload.as_str());
            Some(gtk::gdk::ContentProvider::for_value(&value))
        });
        let dragged = widget.downgrade();
        drag_source.connect_drag_end(move |_, _, _| {
            if let Some(widget) = dragged.upgrade() {
                widget.remove_css_class("dragging");
            }
        });
        widget.add_controller(drag_source);

        // --- Drop target for receiving dropped tabs (reorder) ---
        let drop_target = gtk::DropTarget::new(glib::Type::STRING, gtk::gdk::DragAction::MOVE);
        let weak = Rc::downgrade(&self.shared);
        drop_target.connect_drop(move |_, value, _, _| {
            let Some(shared) = weak.upgrade() else {
                return false;
            };
            let Ok(text) = value.get::<String>() else {
                return false;
            };
            let Ok(raw) = text.parse::<u64>() else {
                return false;
            };
            let dragged = DocumentId(raw);
            if dragged != id {
                let order = moved_order(&shared.order(), dragged, id);
                shared.apply_order(&order);
            }
            true
        });
        widget.add_controller(drop_target);

        self.shared.container.append(&widget);
        self.shared.state.borrow_mut().tabs.push(TabEntry {
            id,
            path: path.map(Path::to_path_buf),
            widget,
            label,
            dirty_dot,
            close_btn,
        });
        true
    }

    /// Remove a tab by its document ID. Returns false if not found.
    pub fn remove_tab(&mut self, id: DocumentId) -> bool {
        let mut state = self.shared.state.borrow_mut();
        let Some(idx) = state.tabs.iter().position(|t| t.id == id) else {
            return false;
        };
        let entry = state.tabs.remove(idx);
        self.shared.container.remove(&entry.widget);
        if state.selected_id == Some(id) {
            state.selected_id = None;
        }
        true
    }

    /// Mark a tab as selected (visual highlight).
    pub fn select_tab(&mut self, id: DocumentId) {
        let mut state = self.shared.state.borrow_mut();
        if !state.tabs.iter().any(|t| t.id == id) {
            return;
        }
        for entry in &state.tabs {
            if entry.id == id {
                entry.widget.add_css_class("selected");
            } else {
                entry.widget.remove_css_class("selected");
            }
        }
        state.selected_id = Some(id);
    }

    /// Update the dirty state of a tab.
    pub fn set_dirty(&mut self, id: DocumentId, dirty: bool) {
        let state = self.shared.state.borrow();
        if let Some(entry) = state.tabs.iter().find(|t| t.id == id) {
            entry.dirty_dot.set_visible(dirty);
        }
    }

    /// Update the path of a tab (after save-as, for example).
    pub fn set_path(&mut self, id: DocumentId, path: Option<&Path>) {
        let mut state = self.shared.state.borrow_mut();
        if let Some(entry) = state.tabs.iter_mut().find(|t| t.id == id) {
            entry.path = path.map(Path::to_path_buf);
            entry.label.set_text(&tab_label(path));
            let tooltip = tab_tooltip(path);
            if tooltip.is_empty() {
                entry.label.set_tooltip_text(None);
            } else {
                entry.label.set_tooltip_text(Some(&tooltip));
            }
        }
    }

    /// The path shown by a tab, if it has one.
    pub fn path(&self, id: DocumentId) -> Option<PathBuf> {
        let state = self.shared.state.borrow();
        state.tabs.iter().find(|t| t.id == id)?.path.clone()
    }

    /// The current order of document IDs.
    pub fn tab_order(&self) -> Vec<DocumentId> {
        self.shared.order()
    }

    /// The currently selected document ID, if any.
    pub fn selected_id(&self) -> Option<DocumentId> {
        self.shared.state.borrow().selected_id
    }

    /// Reorder tabs to match the given IDs. Unknown IDs are ignored and tabs
    /// missing from `ids` keep their relative order at the end.
    pub fn reorder_to(&mut self, ids: &[DocumentId]) {
        self.shared.apply_order(ids);
    }

    /// Simulate dropping the tab `dragged` onto the tab `target`, exactly as
    /// the drag-and-drop handler does.
    pub fn drop_tab_on(&mut self, dragged: DocumentId, target: DocumentId) {
        if dragged != target {
            let order = moved_order(&self.shared.order(), dragged, target);
            self.shared.apply_order(&order);
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use rustpad_editor::gtk_thread;

    /// Returns a (TabBar, callback-collector) pair for testing.
    /// Uses `Rc<RefCell<...>>` so the closures share the same storage with the
    /// harness struct even after `tab_bar` is moved out within a test.
    struct TabTestHarness {
        tab_bar: TabBar,
        selected: Rc<RefCell<Vec<DocumentId>>>,
        closed: Rc<RefCell<Vec<DocumentId>>>,
        reordered: Rc<RefCell<Vec<Vec<DocumentId>>>>,
    }

    impl TabTestHarness {
        fn new() -> Self {
            let selected: Rc<RefCell<Vec<DocumentId>>> = Rc::new(Default::default());
            let closed: Rc<RefCell<Vec<DocumentId>>> = Rc::new(Default::default());
            let reordered: Rc<RefCell<Vec<Vec<DocumentId>>>> = Rc::new(Default::default());

            let mut tab_bar = TabBar::new();

            let sel = selected.clone();
            tab_bar.on_tab_selected(Box::new(move |id| {
                sel.borrow_mut().push(id);
            }));

            let cl = closed.clone();
            tab_bar.on_tab_closed(Box::new(move |id| {
                cl.borrow_mut().push(id);
            }));

            let re = reordered.clone();
            tab_bar.on_tabs_reordered(Box::new(move |order| {
                re.borrow_mut().push(order);
            }));

            Self {
                tab_bar,
                selected,
                closed,
                reordered,
            }
        }
    }

    fn visible(label: &gtk::Label) -> bool {
        label.is_visible() || label.property::<bool>("visible")
    }

    fn close_button(bar: &TabBar, index: usize) -> gtk::Button {
        bar.shared.state.borrow().tabs[index].close_btn.clone()
    }

    /// Document IDs in the order of the widgets in the container.
    fn widget_order(bar: &TabBar) -> Vec<DocumentId> {
        let state = bar.shared.state.borrow();
        let mut ids = Vec::new();
        let mut child = bar.shared.container.first_child();
        while let Some(widget) = child {
            child = widget.next_sibling();
            if let Some(entry) = state
                .tabs
                .iter()
                .find(|t| t.widget.upcast_ref::<gtk::Widget>() == &widget)
            {
                ids.push(entry.id);
            }
        }
        ids
    }

    /// Regression: the drop target must be built from `gdk::FileList`
    /// (requires the gtk4 `v4_6` feature) and route dropped paths to the
    /// registered callback.
    #[test]
    fn t017_file_drop_target_accepts_file_lists() {
        gtk_thread::run(|| {
            let mut bar = TabBar::new();
            let dropped: Rc<RefCell<Vec<Vec<PathBuf>>>> = Rc::default();
            let sink = dropped.clone();
            bar.on_files_dropped(Box::new(move |paths| sink.borrow_mut().push(paths)));

            let controllers = bar.shared.container.observe_controllers();
            let target = (0..controllers.n_items())
                .filter_map(|i| controllers.item(i)?.downcast::<gtk::DropTarget>().ok())
                .next()
                .expect("tab bar registers a file drop target");
            assert!(target
                .types()
                .iter()
                .any(|t| *t == gtk::gdk::FileList::static_type()));
            assert_eq!(target.actions(), gtk::gdk::DragAction::COPY);

            let paths = vec![PathBuf::from("/tmp/a.json"), PathBuf::from("/tmp/b.xml")];
            bar.shared.emit_files(paths.clone());
            assert_eq!(*dropped.borrow(), vec![paths]);
        });
    }

    #[test]
    fn t017_basename_label_with_shared_name() {
        gtk_thread::run(|| {
            let mut bar = TabBar::new();
            let id_a = DocumentId::fresh();
            let id_b = DocumentId::fresh();
            let id_c = DocumentId::fresh();

            // Two tabs share the same basename "readme.md".
            assert!(bar.add_tab(id_a, Some(Path::new("/home/user/readme.md")), false));
            assert!(bar.add_tab(id_b, Some(Path::new("/tmp/readme.md")), false));
            assert!(bar.add_tab(id_c, Some(Path::new("/home/user/main.rs")), false));

            let order = bar.tab_order();
            assert_eq!(order.len(), 3);
            assert_eq!(order[0], id_a);
            assert_eq!(order[1], id_b);
            assert_eq!(order[2], id_c);

            // Labels reflect basenames.
            assert_eq!(
                tab_label(Some(Path::new("/home/user/readme.md"))),
                "readme.md"
            );
            assert_eq!(tab_label(Some(Path::new("/tmp/readme.md"))), "readme.md");
            assert_eq!(tab_label(Some(Path::new("/home/user/main.rs"))), "main.rs");

            // Tooltips reflect full paths.
            assert_eq!(
                tab_tooltip(Some(Path::new("/home/user/readme.md"))),
                "/home/user/readme.md"
            );
            assert_eq!(
                tab_tooltip(Some(Path::new("/tmp/readme.md"))),
                "/tmp/readme.md"
            );

            // The widgets show the same: equal labels, distinct tooltips.
            let state = bar.shared.state.borrow();
            let a = state.tabs.iter().find(|t| t.id == id_a).unwrap();
            let b = state.tabs.iter().find(|t| t.id == id_b).unwrap();
            assert_eq!(a.label.text(), b.label.text());
            assert_ne!(a.label.tooltip_text(), b.label.tooltip_text());
            drop(state);
            assert_eq!(bar.path(id_b), Some(PathBuf::from("/tmp/readme.md")));
        });
    }

    #[test]
    fn t017_reorder_three_tabs() {
        gtk_thread::run(|| {
            let mut bar = TabBar::new();
            let ids = [
                DocumentId::fresh(),
                DocumentId::fresh(),
                DocumentId::fresh(),
            ];
            for id in &ids {
                bar.add_tab(*id, Some(Path::new("file.txt")), false);
            }

            assert_eq!(bar.tab_order(), ids.to_vec());
            assert_eq!(widget_order(&bar), ids.to_vec());

            // Reorder to [1, 0, 2]
            let new_order = [ids[1], ids[0], ids[2]];
            bar.reorder_to(&new_order);
            assert_eq!(bar.tab_order(), new_order.to_vec());
            assert_eq!(widget_order(&bar), new_order.to_vec());

            // Reorder to [2, 1, 0]
            let final_order = [ids[2], ids[1], ids[0]];
            bar.reorder_to(&final_order);
            assert_eq!(bar.tab_order(), final_order.to_vec());
            assert_eq!(widget_order(&bar), final_order.to_vec());
        });
    }

    #[test]
    fn t017_reorder_callback_fired() {
        gtk_thread::run(|| {
            let harness = TabTestHarness::new();
            let mut bar = harness.tab_bar;

            let ids = [
                DocumentId::fresh(),
                DocumentId::fresh(),
                DocumentId::fresh(),
            ];
            for id in &ids {
                bar.add_tab(*id, Some(Path::new("file.txt")), false);
            }

            let new_order = [ids[1], ids[0], ids[2]];
            bar.reorder_to(&new_order);

            assert_eq!(harness.reordered.borrow().len(), 1);
            assert_eq!(harness.reordered.borrow()[0], new_order.to_vec());

            // Dragging the first tab onto the last moves it to the end.
            bar.drop_tab_on(ids[1], ids[2]);
            let dragged = [ids[0], ids[2], ids[1]];
            assert_eq!(bar.tab_order(), dragged);
            assert_eq!(widget_order(&bar), dragged);
            assert_eq!(harness.reordered.borrow().len(), 2);
            assert_eq!(harness.reordered.borrow()[1], dragged);
            // Reordering never selects a tab.
            assert!(harness.selected.borrow().is_empty());
        });
    }

    #[test]
    fn t017_moved_order_moves_before_or_after_target() {
        let ids: Vec<DocumentId> = (1..=4).map(DocumentId).collect();
        let [a, b, c, d] = [ids[0], ids[1], ids[2], ids[3]];
        assert_eq!(moved_order(&ids, a, c), vec![b, c, a, d]);
        assert_eq!(moved_order(&ids, d, b), vec![a, d, b, c]);
        assert_eq!(moved_order(&ids, b, b), ids);
        assert_eq!(moved_order(&ids, DocumentId(99), a), ids);
    }

    #[test]
    fn t017_close_handler_fires_for_dirty() {
        gtk_thread::run(|| {
            let harness = TabTestHarness::new();
            let mut bar = harness.tab_bar;

            let id = DocumentId::fresh();
            bar.add_tab(id, None, true); // dirty tab

            // Simulate clicking the close button. (`activate` only starts a
            // press animation on unrealized buttons, so emit `clicked`.)
            let state = bar.shared.state.borrow();
            let entry = state.tabs.iter().find(|t| t.id == id).unwrap();
            entry.close_btn.emit_clicked();
            drop(state);

            assert_eq!(harness.closed.borrow().len(), 1);
            assert_eq!(harness.closed.borrow()[0], id);
            // Closing is the caller's decision: the dirty tab is still there.
            assert_eq!(bar.tab_order(), vec![id]);
        });
    }

    #[test]
    fn t017_close_callback_may_remove_the_tab() {
        gtk_thread::run(|| {
            let bar = Rc::new(RefCell::new(TabBar::new()));
            let id = DocumentId::fresh();
            assert!(bar.borrow_mut().add_tab(id, None, false));
            let weak = Rc::downgrade(&bar);
            bar.borrow_mut().on_tab_closed(Box::new(move |closed| {
                if let Some(bar) = weak.upgrade() {
                    assert!(bar.borrow_mut().remove_tab(closed));
                }
            }));
            let button = close_button(&bar.borrow(), 0);
            button.emit_clicked();
            assert!(bar.borrow().tab_order().is_empty());
        });
    }

    #[test]
    fn t017_dirty_state_visibility() {
        gtk_thread::run(|| {
            let mut bar = TabBar::new();
            let id = DocumentId::fresh();
            bar.add_tab(id, None, true);

            let state = bar.shared.state.borrow();
            let entry = state.tabs.iter().find(|t| t.id == id).unwrap();
            assert!(visible(&entry.dirty_dot));
            drop(state);

            bar.set_dirty(id, false);

            let state = bar.shared.state.borrow();
            let entry = state.tabs.iter().find(|t| t.id == id).unwrap();
            assert!(!visible(&entry.dirty_dot));
            drop(state);

            bar.set_dirty(id, true);

            let state = bar.shared.state.borrow();
            let entry = state.tabs.iter().find(|t| t.id == id).unwrap();
            assert!(visible(&entry.dirty_dot));
        });
    }

    #[test]
    fn t017_path_update_on_save_as() {
        gtk_thread::run(|| {
            let mut bar = TabBar::new();
            let id = DocumentId::fresh();

            bar.add_tab(id, None, false);
            let state = bar.shared.state.borrow();
            let entry = state.tabs.iter().find(|t| t.id == id).unwrap();
            assert_eq!(entry.label.text(), "Untitled");
            drop(state);

            bar.set_path(id, Some(Path::new("/home/user/newfile.rs")));

            let state = bar.shared.state.borrow();
            let entry = state.tabs.iter().find(|t| t.id == id).unwrap();
            assert_eq!(entry.label.text(), "newfile.rs");
            let tip = entry.label.tooltip_text().unwrap_or_default();
            assert!(tip.contains("newfile.rs"), "tooltip contains path: {tip}");
            drop(state);
            assert_eq!(bar.path(id), Some(PathBuf::from("/home/user/newfile.rs")));
        });
    }

    #[test]
    fn t017_duplicate_id_rejected() {
        gtk_thread::run(|| {
            let mut bar = TabBar::new();
            let id = DocumentId::fresh();
            assert!(bar.add_tab(id, None, false));
            assert!(!bar.add_tab(id, None, false));
            assert_eq!(bar.tab_order(), vec![id]);
        });
    }

    #[test]
    fn t017_close_and_remove_tab() {
        gtk_thread::run(|| {
            let mut bar = TabBar::new();
            let id_a = DocumentId::fresh();
            let id_b = DocumentId::fresh();

            assert!(bar.add_tab(id_a, None, false));
            assert!(bar.add_tab(id_b, None, false));

            bar.select_tab(id_a);
            assert_eq!(bar.selected_id(), Some(id_a));

            assert!(bar.remove_tab(id_a));
            assert_eq!(bar.selected_id(), None);
            assert_eq!(bar.tab_order(), vec![id_b]);
            assert_eq!(widget_order(&bar), vec![id_b]);

            assert!(!bar.remove_tab(DocumentId::fresh()));
        });
    }

    #[test]
    fn t017_unselected_removal_keeps_selection() {
        gtk_thread::run(|| {
            let mut bar = TabBar::new();
            let id_a = DocumentId::fresh();
            let id_b = DocumentId::fresh();

            bar.add_tab(id_a, None, false);
            bar.add_tab(id_b, None, false);
            bar.select_tab(id_a);

            assert!(bar.remove_tab(id_b));
            assert_eq!(bar.selected_id(), Some(id_a));
        });
    }

    #[test]
    fn t017_empty_tab_bar_select_does_nothing() {
        gtk_thread::run(|| {
            let mut bar = TabBar::new();
            bar.select_tab(DocumentId::fresh());
            assert!(bar.selected_id().is_none());
        });
    }

    #[test]
    fn t017_select_switch_within_tabs() {
        gtk_thread::run(|| {
            let mut bar = TabBar::new();
            let ids: Vec<_> = (0..3).map(|_| DocumentId::fresh()).collect();

            for id in &ids {
                bar.add_tab(*id, None, false);
            }

            bar.select_tab(ids[0]);
            assert_eq!(bar.selected_id(), Some(ids[0]));

            bar.select_tab(ids[0]);
            assert_eq!(bar.selected_id(), Some(ids[0]));

            bar.select_tab(ids[2]);
            assert_eq!(bar.selected_id(), Some(ids[2]));

            bar.select_tab(ids[1]);
            assert_eq!(bar.selected_id(), Some(ids[1]));

            // Exactly one tab carries the highlight.
            let state = bar.shared.state.borrow();
            let highlighted: Vec<DocumentId> = state
                .tabs
                .iter()
                .filter(|t| t.widget.has_css_class("selected"))
                .map(|t| t.id)
                .collect();
            assert_eq!(highlighted, vec![ids[1]]);
        });
    }

    #[test]
    fn t017_untitled_tab_no_tooltip() {
        gtk_thread::run(|| {
            let mut bar = TabBar::new();
            let id = DocumentId::fresh();
            assert!(bar.add_tab(id, None, false));
            let state = bar.shared.state.borrow();
            let entry = state.tabs.iter().find(|t| t.id == id).unwrap();
            assert_eq!(entry.label.text(), "Untitled");
            assert!(
                entry.label.tooltip_text().is_none()
                    || entry.label.tooltip_text().unwrap_or_default().is_empty()
            );
        });
    }
}
