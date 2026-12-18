//! GTK view of the search results (T041). All methods must run on the GTK
//! thread; search workers publish batches there (wired in T049).
//!
//! Layout: a header with the status line, a progress bar and a Cancel
//! button, then one expander per group (file or open document) holding a
//! list of `line:column  preview` rows. Activating a row asks the injected
//! `ResultActivator` to open and select the match; stale or missing targets
//! are marked on the row and reported through the activation callback.

use std::cell::RefCell;
use std::rc::{Rc, Weak};

use gtk::prelude::*;
use rustpad_contracts::DocumentId;
use rustpad_search::{Cancellation, SearchError, SearchHit};

use super::model::{
    jump, Activated, ActivationError, BatchError, BatchOutcome, Progress, ResultActivator,
    ResultsModel, RowId, RowState,
};

type ActivatedCallback = Box<dyn Fn(&Result<Activated, ActivationError>)>;

struct GroupView {
    expander: gtk::Expander,
    list: gtk::ListBox,
    rows: Vec<(RowId, gtk::ListBoxRow)>,
}

struct Inner {
    model: RefCell<ResultsModel>,
    activator: RefCell<Rc<dyn ResultActivator>>,
    root: gtk::Box,
    status: gtk::Label,
    progress: gtk::ProgressBar,
    cancel: gtk::Button,
    groups_box: gtk::Box,
    groups: RefCell<Vec<GroupView>>,
    on_cancel: RefCell<Option<Box<dyn Fn()>>>,
    on_activated: RefCell<Option<ActivatedCallback>>,
}

/// Cheap to clone; clones share the same widgets and model.
#[derive(Clone)]
pub struct ResultsPanel {
    inner: Rc<Inner>,
}

impl ResultsPanel {
    pub fn new(activator: Rc<dyn ResultActivator>) -> Self {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 4);
        root.add_css_class("search-results");
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let status = gtk::Label::new(Some("No search"));
        status.set_xalign(0.0);
        status.set_hexpand(true);
        status.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let progress = gtk::ProgressBar::new();
        progress.set_valign(gtk::Align::Center);
        progress.set_visible(false);
        let cancel = gtk::Button::with_label("Cancel");
        cancel.set_tooltip_text(Some("Stop the running search"));
        cancel.set_sensitive(false);
        header.append(&status);
        header.append(&progress);
        header.append(&cancel);
        let groups_box = gtk::Box::new(gtk::Orientation::Vertical, 2);
        let scroller = gtk::ScrolledWindow::new();
        scroller.set_vexpand(true);
        scroller.set_hscrollbar_policy(gtk::PolicyType::Never);
        scroller.set_child(Some(&groups_box));
        root.append(&header);
        root.append(&scroller);

        let inner = Rc::new(Inner {
            model: RefCell::new(ResultsModel::new()),
            activator: RefCell::new(activator),
            root,
            status,
            progress,
            cancel,
            groups_box,
            groups: RefCell::new(Vec::new()),
            on_cancel: RefCell::new(None),
            on_activated: RefCell::new(None),
        });
        let weak = Rc::downgrade(&inner);
        inner.cancel.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                ResultsPanel { inner }.cancel();
            }
        });
        Self { inner }
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.inner.root
    }

    pub fn cancel_button(&self) -> &gtk::Button {
        &self.inner.cancel
    }

    pub fn progress_bar(&self) -> &gtk::ProgressBar {
        &self.inner.progress
    }

    pub fn status_text(&self) -> String {
        self.inner.status.text().to_string()
    }

    pub fn set_activator(&self, activator: Rc<dyn ResultActivator>) {
        *self.inner.activator.borrow_mut() = activator;
    }

    pub fn set_document_namer(&self, namer: impl Fn(DocumentId) -> Option<String> + 'static) {
        self.inner.model.borrow_mut().set_document_namer(namer);
        self.refresh_group_labels(&(0..self.inner.groups.borrow().len()).collect::<Vec<_>>());
    }

    /// Called after the cancel action fired (button or `cancel`).
    pub fn connect_cancel(&self, callback: impl Fn() + 'static) {
        *self.inner.on_cancel.borrow_mut() = Some(Box::new(callback));
    }

    /// Called after every activation, e.g. to show stale results in the status bar.
    pub fn connect_activated(
        &self,
        callback: impl Fn(&Result<Activated, ActivationError>) + 'static,
    ) {
        *self.inner.on_activated.borrow_mut() = Some(Box::new(callback));
    }

    /// Read-only access to the model for status and tests.
    pub fn with_model<R>(&self, read: impl FnOnce(&ResultsModel) -> R) -> R {
        read(&self.inner.model.borrow())
    }

    /// Clear the panel and start a run. Any previous run is cancelled.
    pub fn begin(&self, cancellation: Cancellation) -> super::model::RunId {
        let run = self.inner.model.borrow_mut().begin(cancellation);
        for group in self.inner.groups.borrow_mut().drain(..) {
            self.inner.groups_box.remove(&group.expander);
        }
        self.refresh_header();
        run
    }

    pub fn push_batch(
        &self,
        run: super::model::RunId,
        hits: Vec<SearchHit>,
    ) -> Result<BatchOutcome, BatchError> {
        let outcome = self.inner.model.borrow_mut().push_batch(run, hits)?;
        for &group in &outcome.new_groups {
            self.add_group_view(group);
        }
        for &id in &outcome.added {
            self.add_row_view(id);
        }
        let mut touched: Vec<usize> = outcome.relabeled.clone();
        {
            let model = self.inner.model.borrow();
            for &id in &outcome.added {
                if let Some(row) = model.row(id) {
                    if !touched.contains(&row.group) {
                        touched.push(row.group);
                    }
                }
            }
        }
        self.refresh_group_labels(&touched);
        self.refresh_header();
        Ok(outcome)
    }

    pub fn set_progress(
        &self,
        run: super::model::RunId,
        progress: Progress,
    ) -> Result<(), BatchError> {
        self.inner.model.borrow_mut().set_progress(run, progress)?;
        self.refresh_header();
        Ok(())
    }

    pub fn finish(
        &self,
        run: super::model::RunId,
        result: Result<(), SearchError>,
    ) -> Result<(), BatchError> {
        self.inner.model.borrow_mut().finish(run, result)?;
        self.refresh_header();
        Ok(())
    }

    /// The cancel action. Returns false when no search was running.
    pub fn cancel(&self) -> bool {
        let cancelled = self.inner.model.borrow_mut().cancel();
        if cancelled {
            self.refresh_header();
            if let Some(callback) = self.inner.on_cancel.borrow().as_ref() {
                callback();
            }
        }
        cancelled
    }

    /// Jump to a row. No panel borrow is held while the activator opens or
    /// focuses a tab, so it may safely re-enter the panel.
    pub fn activate(&self, id: RowId) -> Result<Activated, ActivationError> {
        let activator = self.inner.activator.borrow().clone();
        let hit = self.inner.model.borrow().row(id).map(|row| row.hit.clone());
        let result = match hit {
            Some(hit) => jump(id, &hit, activator.as_ref()),
            None => Err(ActivationError::UnknownRow),
        };
        if !matches!(result, Err(ActivationError::Pending)) {
            self.finish_activation(id, &result);
        }
        result
    }

    pub(crate) fn finish_activation(&self, id: RowId, result: &Result<Activated, ActivationError>) {
        self.inner.model.borrow_mut().record_activation(result);
        self.refresh_row_state(id);
        if let Some(callback) = self.inner.on_activated.borrow().as_ref() {
            callback(result);
        }
    }

    /// Visible group labels in display order (as shown, with counts).
    pub fn group_titles(&self) -> Vec<String> {
        self.inner
            .groups
            .borrow()
            .iter()
            .map(|g| {
                g.expander
                    .label()
                    .map(|l| l.to_string())
                    .unwrap_or_default()
            })
            .collect()
    }

    /// The list widget of a group, for keyboard focus and tests.
    pub fn group_list(&self, group: usize) -> Option<gtk::ListBox> {
        self.inner
            .groups
            .borrow()
            .get(group)
            .map(|g| g.list.clone())
    }

    /// Row text as displayed: `line:column  preview`.
    pub fn row_text(&self, id: RowId) -> Option<String> {
        let row = self.find_row(id)?;
        let content = row.child()?;
        let mut parts = Vec::new();
        let mut child = content.first_child();
        while let Some(widget) = child {
            if let Some(label) = widget.downcast_ref::<gtk::Label>() {
                parts.push(label.text().to_string());
            }
            child = widget.next_sibling();
        }
        Some(parts.join("  "))
    }

    pub fn row_is_marked_stale(&self, id: RowId) -> bool {
        self.find_row(id)
            .map(|row| row.has_css_class("stale"))
            .unwrap_or(false)
    }

    fn find_row(&self, id: RowId) -> Option<gtk::ListBoxRow> {
        let group = self.inner.model.borrow().row(id)?.group;
        let groups = self.inner.groups.borrow();
        groups
            .get(group)?
            .rows
            .iter()
            .find(|(row_id, _)| *row_id == id)
            .map(|(_, row)| row.clone())
    }

    fn add_group_view(&self, group: usize) {
        let expander = gtk::Expander::new(None);
        expander.set_expanded(true);
        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::Single);
        list.set_activate_on_single_click(false);
        list.add_css_class("rich-list");
        expander.set_child(Some(&list));
        let weak: Weak<Inner> = Rc::downgrade(&self.inner);
        list.connect_row_activated(move |_, row| {
            let Some(inner) = weak.upgrade() else { return };
            let panel = ResultsPanel { inner };
            let id = {
                let groups = panel.inner.groups.borrow();
                groups.get(group).and_then(|g| {
                    g.rows
                        .iter()
                        .find(|(_, widget)| widget == row)
                        .map(|(id, _)| *id)
                })
            };
            if let Some(id) = id {
                let _ = panel.activate(id);
            }
        });
        self.inner.groups_box.append(&expander);
        let mut groups = self.inner.groups.borrow_mut();
        debug_assert_eq!(groups.len(), group);
        groups.push(GroupView {
            expander,
            list,
            rows: Vec::new(),
        });
    }

    fn add_row_view(&self, id: RowId) {
        let (group, location, preview) = {
            let model = self.inner.model.borrow();
            let Some(row) = model.row(id) else { return };
            (row.group, row.location(), row.preview.clone())
        };
        let content = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let location_label = gtk::Label::new(Some(&location));
        location_label.add_css_class("dim-label");
        location_label.add_css_class("monospace");
        location_label.set_xalign(1.0);
        location_label.set_width_chars(8);
        let preview_label = gtk::Label::new(Some(&preview));
        preview_label.set_xalign(0.0);
        preview_label.set_hexpand(true);
        preview_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        preview_label.add_css_class("monospace");
        content.append(&location_label);
        content.append(&preview_label);
        let row = gtk::ListBoxRow::new();
        row.set_child(Some(&content));
        row.set_tooltip_text(Some(&format!("Line {location}: {preview}")));
        let mut groups = self.inner.groups.borrow_mut();
        if let Some(view) = groups.get_mut(group) {
            view.list.append(&row);
            view.rows.push((id, row));
        }
    }

    fn refresh_group_labels(&self, indices: &[usize]) {
        let model = self.inner.model.borrow();
        let groups = self.inner.groups.borrow();
        for &index in indices {
            if let (Some(group), Some(view)) = (model.groups().get(index), groups.get(index)) {
                view.expander
                    .set_label(Some(&format!("{} ({})", group.label, group.rows.len())));
                view.expander.set_tooltip_text(Some(&group.detail));
            }
        }
    }

    fn refresh_row_state(&self, id: RowId) {
        let state = match self.inner.model.borrow().row(id) {
            Some(row) => row.state.clone(),
            None => return,
        };
        let Some(row) = self.find_row(id) else { return };
        match state {
            RowState::Fresh => {
                row.remove_css_class("stale");
                if let Some(text) = self.row_text(id) {
                    row.set_tooltip_text(Some(&text));
                }
            }
            RowState::Stale(reason) => {
                row.add_css_class("stale");
                row.set_tooltip_text(Some(&format!("Stale result: {reason}")));
            }
        }
    }

    fn refresh_header(&self) {
        let model = self.inner.model.borrow();
        let summary = model.summary();
        self.inner.status.set_text(&summary);
        self.inner.status.set_tooltip_text(Some(&summary));
        let running = model.is_running();
        self.inner.cancel.set_sensitive(running);
        self.inner.progress.set_visible(running);
        if running {
            match model.progress().fraction() {
                Some(fraction) => self.inner.progress.set_fraction(fraction),
                None => self.inner.progress.pulse(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::model::tests::{hit_in, FakeActivator};
    use super::super::model::{LiveTarget, RunState, StaleReason};
    use super::*;
    use rustpad_contracts::{Revision, Version};
    use rustpad_editor::gtk_thread;
    use rustpad_search::SearchTarget;
    use std::path::PathBuf;

    const LIB_A: &str = "pub fn find() {}\n// find again\n";
    const LIB_B: &str = "fn helper() { find(); }\n";

    fn version(document: u64, revision: u64) -> Version {
        Version {
            document: DocumentId(document),
            revision: Revision(revision),
        }
    }

    #[test]
    fn t041_panel_shows_batches_progress_and_activates_rows() {
        gtk_thread::run(|| {
            let a = PathBuf::from("/proj/a/src/lib.rs");
            let b = PathBuf::from("/proj/b/src/lib.rs");
            let fake = Rc::new(FakeActivator::default());
            for (path, text, id) in [(&a, LIB_A, 1), (&b, LIB_B, 2)] {
                fake.files.borrow_mut().insert(
                    path.clone(),
                    LiveTarget {
                        version: version(id, 0),
                        text: text.to_owned(),
                    },
                );
            }
            let panel = ResultsPanel::new(fake.clone());
            let reports = Rc::new(RefCell::new(Vec::new()));
            let sink = reports.clone();
            panel.connect_activated(move |result| sink.borrow_mut().push(result.clone()));

            let token = Cancellation::default();
            let run = panel.begin(token.clone());
            assert!(panel.cancel_button().is_sensitive());
            assert!(panel.progress_bar().is_visible());

            let first = panel
                .push_batch(
                    run,
                    vec![
                        hit_in(SearchTarget::File(a.clone()), LIB_A, "find", 0),
                        hit_in(SearchTarget::File(a.clone()), LIB_A, "find", 1),
                    ],
                )
                .unwrap();
            panel
                .set_progress(
                    run,
                    Progress {
                        searched: 1,
                        total: Some(4),
                    },
                )
                .unwrap();
            assert!((panel.progress_bar().fraction() - 0.25).abs() < 1e-9);
            assert_eq!(panel.group_titles(), ["lib.rs (2)"]);
            assert_eq!(
                panel.row_text(first.added[1]).unwrap(),
                "2:4  // find again"
            );

            let second = panel
                .push_batch(
                    run,
                    vec![hit_in(SearchTarget::File(b.clone()), LIB_B, "find", 0)],
                )
                .unwrap();
            assert_eq!(
                panel.group_titles(),
                ["lib.rs — a/src (2)", "lib.rs — b/src (1)"]
            );
            assert!(panel
                .status_text()
                .starts_with("Searching… 3 matches in 2 files"));
            panel.finish(run, Ok(())).unwrap();
            assert!(!panel.cancel_button().is_sensitive());
            assert!(!panel.progress_bar().is_visible());
            assert_eq!(panel.status_text(), "3 matches in 2 files");

            // Activate through the GTK list signal, as a double-click or Enter would.
            let list = panel.group_list(1).unwrap();
            let row = list.row_at_index(0).unwrap();
            list.emit_by_name::<()>("row-activated", &[&row]);
            let start = LIB_B.find("find").unwrap();
            assert_eq!(
                fake.revealed.borrow().as_slice(),
                [(version(2, 0), start..start + 4)]
            );
            assert_eq!(fake.opened.borrow().as_slice(), std::slice::from_ref(&b));
            assert_eq!(reports.borrow().len(), 1);
            assert_eq!(reports.borrow()[0].as_ref().unwrap().row, second.added[0]);

            // The first file changed on disk: the row is identified as stale.
            fake.files.borrow_mut().insert(
                a.clone(),
                LiveTarget {
                    version: version(1, 1),
                    text: "// header\n".to_owned() + LIB_A,
                },
            );
            let stale = panel.activate(first.added[1]).unwrap_err();
            assert_eq!(
                stale,
                ActivationError::Stale {
                    row: first.added[1],
                    reason: StaleReason::Moved
                }
            );
            assert!(panel.row_is_marked_stale(first.added[1]));
            assert!(!panel.row_is_marked_stale(first.added[0]));
            assert!(!panel.row_is_marked_stale(second.added[0]));
            assert_eq!(fake.revealed.borrow().len(), 1);
            assert!(reports.borrow()[1].is_err());
        });
    }

    #[test]
    fn t041_panel_cancel_action_and_next_run_isolation() {
        gtk_thread::run(|| {
            let fake = Rc::new(FakeActivator::default());
            let panel = ResultsPanel::new(fake);
            let cancelled = Rc::new(RefCell::new(0));
            let counter = cancelled.clone();
            panel.connect_cancel(move || *counter.borrow_mut() += 1);
            let doc = version(5, 2);
            panel.set_document_namer(|id| (id == DocumentId(5)).then_some("scratch.txt".into()));

            let token = Cancellation::default();
            let run = panel.begin(token.clone());
            panel
                .push_batch(
                    run,
                    vec![hit_in(SearchTarget::Document(doc), "abc abc", "abc", 0)],
                )
                .unwrap();
            assert_eq!(panel.group_titles(), ["scratch.txt (1)"]);
            panel.cancel_button().emit_clicked();
            assert!(token.is_cancelled());
            assert_eq!(*cancelled.borrow(), 1);
            assert!(!panel.cancel_button().is_sensitive());
            assert_eq!(panel.with_model(|m| m.state().clone()), RunState::Cancelled);
            assert!(panel.status_text().starts_with("Search cancelled"));
            assert_eq!(
                panel.push_batch(
                    run,
                    vec![hit_in(SearchTarget::Document(doc), "abc abc", "abc", 1)]
                ),
                Err(BatchError::NotRunning)
            );
            assert!(!panel.cancel());

            let next = panel.begin(Cancellation::default());
            assert!(panel.group_titles().is_empty());
            assert_eq!(
                panel.push_batch(
                    run,
                    vec![hit_in(SearchTarget::Document(doc), "abc", "abc", 0)]
                ),
                Err(BatchError::StaleRun)
            );
            panel.finish(next, Ok(())).unwrap();
            assert_eq!(panel.status_text(), "No matches");
            assert_eq!(*cancelled.borrow(), 1);
        });
    }
}
