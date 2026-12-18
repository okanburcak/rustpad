//! Background-job progress and cancellation UI for the status area (T088).
//!
//! One small widget shows the current background work (asynchronous document
//! loading, open-tab search, folder search and replacement previews), a shared
//! progress bar, one Cancel button that stops all of it together, and the
//! visible resource budgets used by the performance wiring.
//!
//! The widget is deliberately passive: workers and the GTK main loop update it
//! through [`JobsUi::begin_activity`], [`JobsUi::update_activity`] and
//! [`JobsUi::finish_activity`]. Removing an activity (or clearing all of them
//! on cancellation) always hides the progress bar and clears its fraction, so
//! stale workers cannot leave a progress indicator behind. Only the GTK thread
//! touches these widgets.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;

use gtk::prelude::*;

type CancelCallback = Rc<dyn Fn()>;

struct Activity {
    label: String,
    detail: String,
    fraction: Option<f64>,
    preferred_in_summary: bool,
}

impl Activity {
    fn status_text(&self) -> String {
        if self.detail.is_empty() {
            self.label.clone()
        } else {
            format!("{} — {}", self.label, self.detail)
        }
    }
}

struct Inner {
    root: gtk::Box,
    status: gtk::Label,
    progress: gtk::ProgressBar,
    cancel: gtk::Button,
    budget: gtk::Label,
    activities: RefCell<BTreeMap<u64, Activity>>,
    next_id: Cell<u64>,
    on_cancel: RefCell<Option<CancelCallback>>,
}

/// Status-area background-work widget. Clones share the same widgets/state.
#[derive(Clone)]
pub struct JobsUi {
    inner: Rc<Inner>,
}

impl JobsUi {
    pub fn new() -> Self {
        let root = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        root.add_css_class("rustpad-jobs");
        root.set_valign(gtk::Align::Center);

        let status = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .width_chars(18)
            .focusable(false)
            .build();
        let progress = gtk::ProgressBar::new();
        progress.set_valign(gtk::Align::Center);
        progress.set_size_request(110, -1);
        progress.set_visible(false);
        let cancel = gtk::Button::builder()
            .label("Cancel")
            .tooltip_text("Cancel loading and searching")
            .focus_on_click(false)
            .build();
        cancel.add_css_class("flat");
        cancel.set_sensitive(false);
        let budget = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .max_width_chars(52)
            .focusable(false)
            .build();
        budget.add_css_class("dim-label");
        budget.set_visible(true);

        root.append(&status);
        root.append(&progress);
        root.append(&cancel);
        root.append(&budget);

        let inner = Rc::new(Inner {
            root,
            status,
            progress,
            cancel,
            budget,
            activities: RefCell::new(BTreeMap::new()),
            next_id: Cell::new(0),
            on_cancel: RefCell::new(None),
        });
        let weak = Rc::downgrade(&inner);
        inner.cancel.connect_clicked(move |_| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let callback = inner.on_cancel.borrow().clone();
            if let Some(callback) = callback {
                callback();
            }
        });
        Self { inner }
    }

    /// The widget appended to the shell status area.
    pub fn widget(&self) -> &gtk::Box {
        &self.inner.root
    }

    pub fn status_label(&self) -> &gtk::Label {
        &self.inner.status
    }

    pub fn progress_bar(&self) -> &gtk::ProgressBar {
        &self.inner.progress
    }

    pub fn cancel_button(&self) -> &gtk::Button {
        &self.inner.cancel
    }

    pub fn budget_label(&self) -> &gtk::Label {
        &self.inner.budget
    }

    /// Install the callback run when the user presses Cancel.
    pub fn connect_cancel(&self, callback: impl Fn() + 'static) {
        *self.inner.on_cancel.borrow_mut() = Some(Rc::new(callback));
    }

    /// Allocate a fresh activity id. Useful for callers that do not already
    /// have a natural monotonic key.
    pub fn allocate_id(&self) -> u64 {
        let next = self.inner.next_id.get().saturating_add(1);
        self.inner.next_id.set(next);
        next
    }

    pub fn begin_activity(&self, id: u64, label: impl Into<String>) {
        self.add_activity(id, label.into(), true);
    }

    /// Include incidental background work in the count, tooltip and Cancel,
    /// giving document work precedence in the one-line summary.
    pub(crate) fn begin_secondary_activity(&self, id: u64, label: impl Into<String>) {
        self.add_activity(id, label.into(), false);
    }

    fn add_activity(&self, id: u64, label: String, preferred_in_summary: bool) {
        self.inner.activities.borrow_mut().insert(
            id,
            Activity {
                label,
                detail: String::new(),
                fraction: None,
                preferred_in_summary,
            },
        );
        self.refresh();
    }

    /// Update one existing activity. Updates for unknown ids are ignored, so a
    /// cancelled or closed task can never resurrect a progress indicator.
    pub fn update_activity(&self, id: u64, fraction: Option<f64>, detail: Option<String>) {
        {
            let mut activities = self.inner.activities.borrow_mut();
            let Some(activity) = activities.get_mut(&id) else {
                return;
            };
            activity.fraction = fraction.map(|value| value.clamp(0.0, 1.0));
            if let Some(detail) = detail {
                activity.detail = detail;
            }
        }
        self.refresh();
    }

    pub fn finish_activity(&self, id: u64) {
        let removed = self.inner.activities.borrow_mut().remove(&id).is_some();
        if removed {
            self.refresh();
        }
    }

    /// Drop every activity and hide/clear the progress indicator immediately.
    pub fn clear_activities(&self) {
        let had_any = {
            let mut activities = self.inner.activities.borrow_mut();
            let had_any = !activities.is_empty();
            activities.clear();
            had_any
        };
        if had_any || self.inner.progress.is_visible() || self.inner.cancel.is_sensitive() {
            self.refresh();
        }
    }

    pub(crate) fn contains_activity(&self, id: u64) -> bool {
        self.inner.activities.borrow().contains_key(&id)
    }

    pub fn is_active(&self) -> bool {
        !self.inner.activities.borrow().is_empty()
    }

    pub fn activity_count(&self) -> usize {
        self.inner.activities.borrow().len()
    }

    pub fn status_text(&self) -> String {
        self.inner.status.text().to_string()
    }

    pub fn budget_text(&self) -> String {
        self.inner.budget.text().to_string()
    }

    /// Show the current resource budgets and policies.
    pub fn set_budget_text(&self, text: impl Into<String>) {
        let text = text.into();
        self.inner.budget.set_tooltip_text(Some(&text));
        self.inner.budget.set_text(&text);
    }

    fn refresh(&self) {
        let activities = self.inner.activities.borrow();
        if activities.is_empty() {
            self.inner.status.set_text("");
            self.inner.status.set_tooltip_text(None);
            self.inner.progress.set_fraction(0.0);
            self.inner.progress.set_visible(false);
            self.inner.cancel.set_sensitive(false);
            return;
        }
        let count = activities.len();
        let label = activities
            .values()
            .max_by_key(|activity| activity.preferred_in_summary)
            .map(Activity::status_text)
            .unwrap_or_default();
        let summary = if count == 1 {
            label
        } else {
            format!("{count} background tasks: {label}")
        };
        self.inner.status.set_text(&summary);
        let tooltip = activities
            .values()
            .map(Activity::status_text)
            .collect::<Vec<_>>()
            .join("\n");
        self.inner.status.set_tooltip_text(Some(&tooltip));

        self.inner.cancel.set_sensitive(true);
        self.inner.progress.set_visible(true);
        let known: Vec<f64> = activities
            .values()
            .filter_map(|activity| activity.fraction)
            .collect();
        if known.len() == count {
            let average = known.iter().sum::<f64>() / count as f64;
            self.inner.progress.set_fraction(average.clamp(0.0, 1.0));
        } else {
            self.inner.progress.set_fraction(0.0);
            self.inner.progress.pulse();
        }
    }
}

impl Default for JobsUi {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::gtk_thread;

    #[test]
    fn t088_jobs_ui_tracks_progress_and_clears_on_cancel() {
        gtk_thread::run(|| {
            let ui = JobsUi::new();
            assert!(!ui.is_active());
            assert!(!ui.progress_bar().is_visible());
            assert!(!ui.cancel_button().is_sensitive());

            let cancelled = Rc::new(Cell::new(0));
            let flag = cancelled.clone();
            ui.connect_cancel(move || flag.set(flag.get() + 1));
            ui.set_budget_text("workers 3 · queue 0/16");

            ui.begin_activity(1, "Opening large.txt");
            ui.update_activity(1, Some(0.25), Some("256 of 1024 bytes".into()));
            assert!(ui.is_active());
            assert!(ui.progress_bar().is_visible());
            assert!((ui.progress_bar().fraction() - 0.25).abs() < 1e-9);
            assert!(ui.cancel_button().is_sensitive());
            assert!(ui.status_text().contains("Opening large.txt"));
            assert!(ui.status_text().contains("256 of 1024 bytes"));

            // Two tasks average their fractions and show the combined count.
            ui.begin_activity(2, "Searching /tmp");
            ui.update_activity(2, Some(0.75), None);
            assert!(ui.status_text().starts_with("2 background tasks"));
            assert!((ui.progress_bar().fraction() - 0.5).abs() < 1e-9);

            ui.cancel_button().emit_clicked();
            assert_eq!(cancelled.get(), 1);
            ui.clear_activities();
            assert!(!ui.is_active());
            assert!(!ui.progress_bar().is_visible());
            assert_eq!(ui.progress_bar().fraction(), 0.0);
            assert!(!ui.cancel_button().is_sensitive());
            assert_eq!(ui.status_text(), "");

            // Updates after cancellation are ignored.
            ui.update_activity(1, Some(1.0), Some("late".into()));
            assert!(!ui.is_active());
            assert!(!ui.progress_bar().is_visible());
        });
    }

    #[test]
    fn t088_jobs_ui_shows_document_progress_during_folder_loading() {
        gtk_thread::run(|| {
            let ui = JobsUi::new();
            let index = ui.allocate_id();
            let folder = ui.allocate_id();
            ui.begin_activity(index, "Indexing big.log");
            ui.begin_secondary_activity(folder, "Loading folder logs");
            assert_eq!(ui.status_text(), "2 background tasks: Indexing big.log");
            assert!(ui
                .inner
                .status
                .tooltip_text()
                .is_some_and(|text| text.contains("Loading folder logs")));

            ui.finish_activity(index);
            assert_eq!(ui.status_text(), "Loading folder logs");
            assert!(ui.cancel_button().is_sensitive());
        });
    }
}
