//! Read-only diff preview widget with Previous/Next change navigation and
//! source links.
//!
//! The widget consumes one immutable [`rustpad_tools::diff::Diff`] model. It
//! never edits either document. Source-link callbacks carry the side and the
//! exact [`rustpad_tools::diff::SourceLine::range`] captured in that model;
//! the caller still has to verify that the target document is open at the same
//! revision before selecting anything.

use std::cell::{Cell, RefCell};
use std::fmt::Write as _;
use std::ops::Range;
use std::rc::Rc;

use gtk::glib;
use gtk::prelude::*;

use rustpad_tools::diff::{self, DiffSide, SideBySideRow, SourceLine};

const ROWS_PER_PAGE: usize = 200;

/// Callback invoked when a source line link is clicked.
pub(super) type DiffNavigate = Rc<dyn Fn(DiffSide, Range<usize>)>;

/// Render the immutable diff model as plain text for parity with the generic
/// read-only preview.
fn render_diff(diff: &diff::Diff) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "{}", diff.status_message());
    if diff.limited {
        let _ = writeln!(out, "Document too large for a full line comparison.");
    }
    out.push('\n');
    for row in &diff.rows {
        let _ = writeln!(out, "{}", row_text(row));
    }
    out
}

/// Real GTK diff window with Previous/Next change controls and per-side source
/// line links. The model is immutable; navigation only changes which change is
/// marked and selectable links.
pub struct DiffPreview {
    window: gtk::Window,
    heading: gtk::Label,
    status: gtk::Label,
    previous: gtk::Button,
    next: gtk::Button,
    rows_box: gtk::Box,
    scrolled: gtk::ScrolledWindow,
    previous_page: gtk::Button,
    next_page: gtk::Button,
    page_label: gtk::Label,
    live_left: bool,
    live_right: bool,
    on_navigate: DiffNavigate,
    diff: diff::Diff,
    current_change: Cell<Option<usize>>,
    start_row: Cell<usize>,
    visible_rows: RefCell<Vec<VisibleRow>>,
}

struct VisibleRow {
    index: usize,
    widget: gtk::Box,
    marker: gtk::Label,
    left_link: Option<gtk::Button>,
    right_link: Option<gtk::Button>,
}

fn change_marker(kind: diff::ChangeKind) -> char {
    match kind {
        diff::ChangeKind::Equal => ' ',
        diff::ChangeKind::Insert => '+',
        diff::ChangeKind::Delete => '-',
        diff::ChangeKind::Modify => '~',
    }
}

fn row_text(row: &SideBySideRow) -> String {
    let line = |value: Option<&SourceLine>| {
        value.map_or_else(String::new, |line| {
            format!("{:>4} {}", line.number(), line.text)
        })
    };
    format!(
        "{} {} | {}",
        change_marker(row.kind),
        line(row.left.as_ref()),
        line(row.right.as_ref()),
    )
}

impl DiffPreview {
    pub(super) fn new(
        parent: &gtk::Window,
        title: &str,
        heading: &str,
        diff: diff::Diff,
        live_left: bool,
        live_right: bool,
        on_navigate: DiffNavigate,
    ) -> Rc<Self> {
        let window = gtk::Window::builder()
            .title(title)
            .transient_for(parent)
            .modal(false)
            .destroy_with_parent(true)
            .default_width(860)
            .default_height(560)
            .build();
        let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
        root.set_margin_top(10);
        root.set_margin_bottom(10);
        root.set_margin_start(10);
        root.set_margin_end(10);

        let heading_label = gtk::Label::new(Some(heading));
        heading_label.set_xalign(0.0);
        heading_label.set_wrap(true);
        root.append(&heading_label);

        let controls = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let previous = gtk::Button::with_label("Previous Change");
        let next = gtk::Button::with_label("Next Change");
        previous.set_tooltip_text(Some("Select the previous diff change"));
        next.set_tooltip_text(Some("Select the next diff change"));
        controls.append(&previous);
        controls.append(&next);
        root.append(&controls);

        let status = gtk::Label::new(Some(&diff.status_message()));
        status.set_xalign(0.0);
        status.set_wrap(true);
        root.append(&status);

        let rows_box = gtk::Box::new(gtk::Orientation::Vertical, 2);
        rows_box.set_hexpand(true);
        let scrolled = gtk::ScrolledWindow::new();
        scrolled.set_hexpand(true);
        scrolled.set_vexpand(true);
        scrolled.set_child(Some(&rows_box));
        root.append(&scrolled);

        let page_controls = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let previous_page = gtk::Button::with_label("Previous Page");
        let next_page = gtk::Button::with_label("Next Page");
        let page_label = gtk::Label::new(None);
        page_controls.append(&previous_page);
        page_controls.append(&next_page);
        page_controls.append(&page_label);
        root.append(&page_controls);

        window.set_child(Some(&root));

        let preview = Rc::new(Self {
            window,
            heading: heading_label,
            status,
            previous,
            next,
            rows_box,
            scrolled,
            previous_page,
            next_page,
            page_label,
            live_left,
            live_right,
            on_navigate,
            diff,
            current_change: Cell::new(None),
            start_row: Cell::new(0),
            visible_rows: RefCell::default(),
        });

        {
            let weak = Rc::downgrade(&preview);
            preview.previous.connect_clicked(move |_| {
                if let Some(preview) = weak.upgrade() {
                    preview.step_change(false);
                }
            });
            let weak = Rc::downgrade(&preview);
            preview.next.connect_clicked(move |_| {
                if let Some(preview) = weak.upgrade() {
                    preview.step_change(true);
                }
            });
            let weak = Rc::downgrade(&preview);
            preview.previous_page.connect_clicked(move |_| {
                if let Some(preview) = weak.upgrade() {
                    preview.show_rows(preview.start_row.get().saturating_sub(ROWS_PER_PAGE));
                }
            });
            let weak = Rc::downgrade(&preview);
            preview.next_page.connect_clicked(move |_| {
                if let Some(preview) = weak.upgrade() {
                    preview.show_rows(preview.start_row.get() + ROWS_PER_PAGE);
                }
            });
            let weak = Rc::downgrade(&preview);
            preview.window.connect_close_request(move |_| {
                if let Some(preview) = weak.upgrade() {
                    preview.window.set_visible(false);
                }
                glib::Propagation::Stop
            });
        }

        preview.previous.set_sensitive(preview.diff.has_changes());
        preview.next.set_sensitive(preview.diff.has_changes());
        preview.show_rows(0);
        preview.window.set_visible(true);
        preview
    }

    fn show_rows(&self, start: usize) {
        let row_count = self.diff.rows.len();
        let start = start.min(row_count.saturating_sub(1));
        let end = (start + ROWS_PER_PAGE).min(row_count);
        self.start_row.set(start);

        let mut visible = self.visible_rows.borrow_mut();
        for row in visible.drain(..) {
            self.rows_box.remove(&row.widget);
        }
        for (offset, row) in self.diff.rows[start..end].iter().enumerate() {
            let index = start + offset;
            let widget = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            let marker = gtk::Label::new(None);
            marker.set_width_chars(2);
            let columns = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            columns.set_homogeneous(true);
            columns.set_hexpand(true);
            let (left, left_link) =
                self.line_column(row.left.as_ref(), DiffSide::Left, self.live_left);
            let (right, right_link) =
                self.line_column(row.right.as_ref(), DiffSide::Right, self.live_right);
            columns.append(&left);
            columns.append(&right);
            widget.append(&marker);
            widget.append(&columns);
            self.rows_box.append(&widget);
            visible.push(VisibleRow {
                index,
                widget,
                marker,
                left_link,
                right_link,
            });
        }
        drop(visible);
        self.previous_page.set_sensitive(start > 0);
        self.next_page.set_sensitive(end < row_count);
        self.page_label.set_text(&format!(
            "Rows {}–{end} of {row_count}",
            start + usize::from(row_count > 0)
        ));
        self.highlight_current();
        let scroll = self.scrolled.vadjustment();
        scroll.set_value(scroll.lower());
    }

    fn line_column(
        &self,
        line: Option<&SourceLine>,
        side: DiffSide,
        live: bool,
    ) -> (gtk::Box, Option<gtk::Button>) {
        let column = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let label = gtk::Label::new(line.map(|line| line.text.as_str()));
        label.add_css_class("monospace");
        label.set_xalign(0.0);
        label.set_hexpand(true);
        label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let line_number = line
            .map(|line| line.number().to_string())
            .unwrap_or_default();
        let number = gtk::Label::new(Some(&line_number));
        number.set_width_chars(6);
        let link = line.filter(|_| live).map(|line| {
            let button = gtk::Button::new();
            button.set_child(Some(&number));
            let (side_name, range) = match side {
                DiffSide::Left => ("left", line.range.clone()),
                DiffSide::Right => ("right", line.range.clone()),
            };
            button.set_tooltip_text(Some(&format!("Select {side_name} line {}", line.number())));
            button.set_focus_on_click(false);
            let callback = self.on_navigate.clone();
            button.connect_clicked(move |_| callback(side, range.clone()));
            column.append(&button);
            button
        });
        if link.is_none() {
            column.append(&number);
        }
        column.append(&label);
        (column, link)
    }

    fn step_change(&self, forward: bool) {
        let next = if forward {
            self.diff.next_change_index(self.current_change.get())
        } else {
            self.diff.previous_change_index(self.current_change.get())
        };
        if let Some(index) = next {
            self.current_change.set(Some(index));
            self.update_change_status();
            if let Some(change) = self.diff.change(index) {
                self.show_rows(change.first_row());
            }
        }
    }

    fn update_change_status(&self) {
        match self
            .current_change
            .get()
            .and_then(|index| self.diff.change(index))
        {
            Some(change) => {
                self.status.set_text(&format!(
                    "Change {} of {}: {} (left lines {}-{}, right lines {}-{})",
                    change.index + 1,
                    self.diff.change_count(),
                    change.kind.label(),
                    change.left_lines.start + 1,
                    change.left_lines.end,
                    change.right_lines.start + 1,
                    change.right_lines.end,
                ));
            }
            None => self.status.set_text(&self.diff.status_message()),
        }
    }

    fn highlight_current(&self) {
        let selected = self.current_change.get();
        for visible in self.visible_rows.borrow().iter() {
            let row = &self.diff.rows[visible.index];
            let marker = if selected.is_some() && selected == row.change {
                '▶'
            } else {
                change_marker(row.kind)
            };
            visible.marker.set_text(&marker.to_string());
        }
    }

    pub fn window(&self) -> &gtk::Window {
        &self.window
    }

    pub fn heading_text(&self) -> String {
        self.heading.text().to_string()
    }

    /// Plain-text rendering of the immutable diff model.
    pub fn body_text(&self) -> String {
        render_diff(&self.diff)
    }

    pub fn diff(&self) -> &diff::Diff {
        &self.diff
    }

    pub fn previous_button(&self) -> &gtk::Button {
        &self.previous
    }

    pub fn next_button(&self) -> &gtk::Button {
        &self.next
    }

    pub fn previous_page_button(&self) -> &gtk::Button {
        &self.previous_page
    }

    pub fn next_page_button(&self) -> &gtk::Button {
        &self.next_page
    }

    pub fn page_text(&self) -> String {
        self.page_label.text().to_string()
    }

    pub fn current_change(&self) -> Option<usize> {
        self.current_change.get()
    }

    pub fn change_status_text(&self) -> String {
        self.status.text().to_string()
    }

    pub fn row_count(&self) -> usize {
        self.diff.rows.len()
    }

    pub fn row_text(&self, index: usize) -> Option<String> {
        self.diff.rows.get(index).map(row_text)
    }

    pub fn left_source_button(&self, row: usize) -> Option<gtk::Button> {
        self.visible_rows
            .borrow()
            .iter()
            .find(|visible| visible.index == row)
            .and_then(|visible| visible.left_link.clone())
    }

    pub fn right_source_button(&self, row: usize) -> Option<gtk::Button> {
        self.visible_rows
            .borrow()
            .iter()
            .find(|visible| visible.index == row)
            .and_then(|visible| visible.right_link.clone())
    }

    /// Source link button for one diff row and side, if that side is live.
    pub fn source_link(&self, row: usize, side: DiffSide) -> Option<gtk::Button> {
        match side {
            DiffSide::Left => self.left_source_button(row),
            DiffSide::Right => self.right_source_button(row),
        }
    }
}
