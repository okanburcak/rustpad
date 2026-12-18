//! Live per-tab selection controller.
//!
//! Connects the T033 rectangular geometry (`rustpad_editor::columns`) and the
//! T032 multiple-caret adapter (`rustpad_editor::multicaret::SourceCarets`) to
//! the real editor views owned by the shell.  One controller is installed for
//! every existing and newly created tab by production wiring.
//!
//! Controls installed on each editor view:
//!
//! * Alt+left drag creates/extends a rectangular selection using GTK's
//!   coordinate conversion and the shared `columns` module.  Standard drags
//!   without Alt are left to GtkTextView.
//! * Ctrl+left click adds a caret at the clicked character boundary.
//! * `win.add-caret-above` / `win.add-caret-below` (Ctrl+Alt+Up/Down) copy the
//!   current caret/selection to the same visual columns on the neighbouring
//!   line; `win.remove-caret` (Ctrl+Alt+R) removes the primary caret;
//!   `win.clear-carets` drops extra carets.
//! * `win.rect-select-up/down/left/right` (Ctrl+Alt+Shift+arrows) extend a
//!   rectangular selection from the keyboard (starting a one-column block on
//!   the first vertical step).
//!
//! While a special selection is active, printable typing, Return/Tab,
//! Backspace/Delete, Ctrl+C/X/V and the Copy/Cut/Paste actions operate on every
//! live range as one buffer user action, so one Undo restores the document.
//! When no special selection is active, the controllers return
//! `Propagation::Proceed` and GTK's native typing, input method, clipboard and
//! pointer selection behave unchanged.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ops::Range;
use std::rc::{Rc, Weak};

use gtk::gdk;
use gtk::glib;
use gtk::prelude::*;
use rustpad_contracts::{byte_to_char, char_to_byte, CommandError, Version};
use rustpad_editor::columns::{self, RectangleSelection};
use rustpad_editor::multicaret::{CaretEdit, SourceCarets};
use rustpad_editor::SourceEngine;

use crate::ports::{EditorEngine, StatusKind};
use crate::shell::{Handler, Shell, Tab};

/// A directional step for keyboard rectangular selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RectDirection {
    Left,
    Right,
    Up,
    Down,
}

#[derive(Clone, Debug)]
struct RectState {
    anchor_line: usize,
    anchor_col: usize,
    focus_line: usize,
    focus_col: usize,
}

/// Per-tab state that maps rectangular selections and multiple carets onto
/// one live `SourceEngine` with its native undo history.
pub struct SelectionController {
    engine: SourceEngine,
    /// Owning tab, used to enforce its full read-only policy (explicit mode,
    /// filesystem restriction and active log follow) in addition to the
    /// view's editable state.
    tab: Weak<Tab>,
    view: sourceview5::View,
    buffer: sourceview5::Buffer,
    carets: SourceCarets,
    rect: RefCell<Option<RectState>>,
    rect_geometry: RefCell<Option<RectangleSelection>>,
    selection_tag: gtk::TextTag,
    applying: Cell<bool>,
    dragging: Cell<bool>,
}

impl SelectionController {
    fn new(engine: SourceEngine, tab: Weak<Tab>) -> Rc<Self> {
        let view = engine.view().clone();
        let buffer = engine.buffer().clone();
        let carets = SourceCarets::new(&engine);
        let selection_tag = gtk::TextTag::new(Some("rustpad-selection-overlay"));
        let rgba =
            gdk::RGBA::parse("rgba(70, 130, 230, 0.35)").expect("valid selection overlay colour");
        selection_tag.set_background_rgba(Some(&rgba));
        buffer.tag_table().add(&selection_tag);
        let controller = Rc::new(Self {
            engine,
            tab,
            view,
            buffer,
            carets,
            rect: RefCell::default(),
            rect_geometry: RefCell::default(),
            selection_tag,
            applying: Cell::new(false),
            dragging: Cell::new(false),
        });
        controller.install_signals();
        controller
    }

    /// True when the owning document refuses edits.
    fn is_read_only(&self) -> bool {
        !self.view.is_editable() || self.tab.upgrade().is_some_and(|tab| tab.is_read_only())
    }

    fn install_signals(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.buffer.connect_changed(move |_| {
            if let Some(controller) = weak.upgrade() {
                if !controller.applying.get() {
                    controller.after_buffer_change();
                }
            }
        });

        // Alt+left drag -> rectangular selection; Ctrl+left click -> add caret;
        // ordinary clicks end any special selection and proceed to GTK.
        let click = gtk::GestureClick::new();
        click.set_button(1);
        click.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        click.connect_pressed(move |gesture, _n_press, x, y| {
            let Some(controller) = weak.upgrade() else {
                return;
            };
            let state = gesture.current_event_state().into_modifier_state();
            if state.contains(gdk::ModifierType::ALT_MASK) {
                ignore_return(gesture.set_state(gtk::EventSequenceState::Claimed));
                controller.dragging.set(true);
                controller.begin_rectangle_drag(x, y);
            } else if state.contains(gdk::ModifierType::CONTROL_MASK) {
                ignore_return(gesture.set_state(gtk::EventSequenceState::Claimed));
                controller.add_caret_at_point(x, y);
            } else {
                controller.clear_special();
                ignore_return(gesture.set_state(gtk::EventSequenceState::Denied));
            }
        });
        let weak = Rc::downgrade(self);
        click.connect_released(move |_gesture, _n_press, x, y| {
            if let Some(controller) = weak.upgrade() {
                if controller.dragging.replace(false) {
                    controller.end_rectangle_drag(x, y);
                }
            }
        });
        self.view.add_controller(click);

        let motion = gtk::EventControllerMotion::new();
        motion.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        motion.connect_motion(move |_controller, x, y| {
            if let Some(controller) = weak.upgrade() {
                if controller.dragging.get() {
                    controller.drag_rectangle_to(x, y);
                }
            }
        });
        self.view.add_controller(motion);

        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_controller, keyval, _keycode, state| {
            let Some(controller) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if !controller.is_active() {
                return glib::Propagation::Proceed;
            }
            controller.handle_key(keyval, state)
        });
        self.view.add_controller(keys);
    }

    /// True while more than one caret or a rectangular selection is active.
    pub fn is_active(&self) -> bool {
        self.rect.borrow().is_some() || self.carets.is_active()
    }

    /// Current special-selection ranges in live buffer coordinates. Returns an
    /// empty list when no special selection is active, even though the native
    /// GTK caret/selection still exists underneath.
    pub fn ranges(&self) -> Vec<Range<usize>> {
        if !self.is_active() {
            return Vec::new();
        }
        self.carets.ranges()
    }

    /// Drop extra carets and any rectangular selection, keeping the native
    /// GTK selection.  Also removes the overlay text tag.
    pub fn clear_special(&self) {
        *self.rect.borrow_mut() = None;
        *self.rect_geometry.borrow_mut() = None;
        self.carets.clear();
        self.clear_overlay();
    }

    /// Type text at every active range (or replace each selected range) as a
    /// single buffer user action.  Used by the key controller and tests.
    pub fn type_text(&self, text: &str) -> Result<Option<Version>, CommandError> {
        self.apply(&CaretEdit::Type(text.to_owned()))
    }

    /// Apply a multicaret/rectangular operation as one native undo step.
    pub fn apply(&self, operation: &CaretEdit) -> Result<Option<Version>, CommandError> {
        if self.is_read_only() {
            // Read-only mode refuses every buffer mutation, even if a special
            // selection was somehow still active when the view changed.
            return Ok(None);
        }
        self.applying.set(true);
        let result = self
            .carets
            .apply(&self.engine, self.engine.version(), operation);
        self.applying.set(false);
        match result {
            Ok(Some(version)) => {
                // The rectangular highlight becomes collapsed carets after
                // the edit; multiple carets stay live for further typing.
                *self.rect.borrow_mut() = None;
                *self.rect_geometry.borrow_mut() = None;
                self.refresh_overlay_from_ranges();
                Ok(Some(version))
            }
            Ok(None) => {
                if self.rect.borrow().is_some() {
                    self.apply_rectangle_geometry();
                } else {
                    self.refresh_overlay_from_ranges();
                }
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    pub fn copy(&self) -> bool {
        if !self.is_active() {
            return false;
        }
        let text = self.engine.text();
        let clip = if let Some(rect) = self.rect_geometry.borrow().clone() {
            columns::rectangle_to_clipboard(&text, &rect).join("\n")
        } else {
            let mut parts = Vec::new();
            for range in self.carets.ranges() {
                if range.is_empty() {
                    continue;
                }
                if let Some(slice) = text.get(range) {
                    parts.push(slice.to_owned());
                }
            }
            parts.join("\n")
        };
        self.view.clipboard().set_text(&clip);
        true
    }

    pub fn cut(&self) -> Result<Option<Version>, CommandError> {
        if !self.is_active() || self.is_read_only() {
            return Ok(None);
        }
        self.copy();
        self.apply(&CaretEdit::Delete)
    }

    /// Read the clipboard asynchronously and paste into every active range.
    pub fn paste(self: &Rc<Self>) {
        if !self.is_active() || self.is_read_only() {
            return;
        }
        let clipboard = self.view.clipboard();
        let version = self.engine.version();
        let ranges = self.carets.ranges();
        let weak = Rc::downgrade(self);
        clipboard.read_text_async(None::<&gtk::gio::Cancellable>, move |result| {
            let Some(controller) = weak.upgrade() else {
                return;
            };
            if controller.engine.version() != version
                || !controller.is_active()
                || controller.is_read_only()
                || controller.carets.ranges() != ranges
            {
                return;
            }
            if let Ok(Some(text)) = result {
                let _ = controller.apply(&CaretEdit::Paste(text.as_str().to_owned()));
            }
        });
    }

    /// Action entry point for Copy: special ranges or GTK's native selection.
    pub fn copy_action(&self) {
        if self.is_active() {
            self.copy();
        } else {
            self.buffer.copy_clipboard(&self.view.clipboard());
        }
    }

    /// Action entry point for Cut.
    pub fn cut_action(&self) {
        if self.is_read_only() {
            return;
        }
        if self.is_active() {
            let _ = self.cut();
        } else {
            let clipboard = self.view.clipboard();
            self.buffer
                .cut_clipboard(&clipboard, self.view.is_editable());
        }
    }

    /// Action entry point for Paste.
    pub fn paste_action(self: &Rc<Self>) {
        if self.is_read_only() {
            return;
        }
        if self.is_active() {
            self.paste();
        } else {
            let clipboard = self.view.clipboard();
            self.buffer
                .paste_clipboard(&clipboard, None, self.view.is_editable());
        }
    }

    /// Action entry point for Select All: ends special selections first.
    pub fn select_all_action(&self) {
        if self.is_active() {
            self.clear_special();
        }
        let buffer = &self.buffer;
        buffer.select_range(&buffer.start_iter(), &buffer.end_iter());
    }

    // -----------------------------------------------------------------------
    // Rectangular selection
    // -----------------------------------------------------------------------

    /// Begin an Alt+left drag at widget coordinates `(x, y)`.
    pub fn begin_rectangle_drag(&self, x: f64, y: f64) {
        if let Some((line, col)) = self.point_line_column(x, y) {
            *self.rect.borrow_mut() = Some(RectState {
                anchor_line: line,
                anchor_col: col,
                focus_line: line,
                focus_col: col,
            });
            self.apply_rectangle_geometry();
        }
    }

    /// Update a drag in progress to widget coordinates `(x, y)`.
    pub fn drag_rectangle_to(&self, x: f64, y: f64) {
        if self.rect.borrow().is_none() {
            return;
        }
        if let Some((line, col)) = self.point_line_column(x, y) {
            if let Some(state) = self.rect.borrow_mut().as_mut() {
                state.focus_line = line;
                state.focus_col = col;
            }
            self.apply_rectangle_geometry();
        }
    }

    /// Finish an Alt+left drag at widget coordinates `(x, y)`.
    pub fn end_rectangle_drag(&self, x: f64, y: f64) {
        if self.rect.borrow().is_some() {
            self.drag_rectangle_to(x, y);
        }
    }

    /// Extend or start a rectangular selection from the keyboard.
    pub fn extend_rectangle(&self, direction: RectDirection) {
        let text = self.engine.text();
        let starts = columns::line_starts(&text);
        let line_count = starts.len().max(1);
        let had_rect = self.rect.borrow().is_some();
        let mut state = if let Some(state) = self.rect.borrow().clone() {
            state
        } else {
            let (anchor_line, anchor_col, focus_line, focus_col) =
                self.primary_rectangle_anchor(&text, &starts);
            RectState {
                anchor_line,
                anchor_col,
                focus_line,
                focus_col,
            }
        };
        match direction {
            RectDirection::Left => {
                if !had_rect && state.focus_col == state.anchor_col {
                    state.focus_col = if state.anchor_col == 0 {
                        1
                    } else {
                        state.anchor_col - 1
                    };
                } else {
                    state.focus_col = state.focus_col.saturating_sub(1);
                }
            }
            RectDirection::Right => {
                state.focus_col = state.focus_col.saturating_add(1);
            }
            RectDirection::Up => {
                if !had_rect && state.focus_col == state.anchor_col {
                    state.focus_col = state.anchor_col.saturating_add(1);
                }
                state.focus_line = state.focus_line.saturating_sub(1);
            }
            RectDirection::Down => {
                if !had_rect && state.focus_col == state.anchor_col {
                    state.focus_col = state.anchor_col.saturating_add(1);
                }
                state.focus_line = (state.focus_line + 1).min(line_count - 1);
            }
        }
        *self.rect.borrow_mut() = Some(state);
        self.apply_rectangle_geometry();
    }

    fn apply_rectangle_geometry(&self) {
        let Some(state) = self.rect.borrow().clone() else {
            return;
        };
        let text = self.engine.text();
        let starts = columns::line_starts(&text);
        let rect = columns::map_rectangle(
            &text,
            &starts,
            state.anchor_line,
            state.focus_line,
            state.anchor_col,
            state.focus_col,
        );
        let ranges: Vec<Range<usize>> =
            rect.rows.iter().map(|row| row.byte_range.clone()).collect();
        if self.carets.set(ranges.clone()).is_err() {
            return;
        }
        *self.rect_geometry.borrow_mut() = Some(rect);
        self.apply_overlay(&ranges);
    }

    fn primary_rectangle_anchor(
        &self,
        text: &str,
        starts: &[usize],
    ) -> (usize, usize, usize, usize) {
        let buffer = &self.buffer;
        if let Some((start, end)) = buffer.selection_bounds() {
            let start_byte = char_to_byte(text, start.offset().max(0) as usize);
            let end_byte = char_to_byte(text, end.offset().max(0) as usize);
            if let (Some(start_byte), Some(end_byte)) = (start_byte, end_byte) {
                if start_byte < end_byte {
                    let (start_line, start_col) =
                        self.line_column_at_byte(text, starts, start_byte);
                    let (end_line, end_col) = self.line_column_at_byte(text, starts, end_byte);
                    return (start_line, start_col, end_line, end_col);
                }
            }
        }
        let byte = self.engine.caret().unwrap_or(0);
        let (line, col) = self.line_column_at_byte(text, starts, byte);
        (line, col, line, col)
    }

    /// Convert widget coordinates to a `(line, visual_column)` pair using GTK's
    /// coordinate conversion and the shared visual-column geometry.
    ///
    /// GTK validates its text layout lazily, so immediately after replacing a
    /// buffer's contents (before the next main-loop iteration) an iterator
    /// lookup at the converted point can fail even though the coordinates are
    /// valid.  In that case fall back to the line y-ranges and a Pango/visual
    /// column estimate instead of dropping the drag.  Once the view has been
    /// laid out the normal GTK conversion is used exclusively.
    pub fn point_line_column(&self, x: f64, y: f64) -> Option<(usize, usize)> {
        let text = self.engine.text();
        let starts = columns::line_starts(&text);
        let line_count = starts.len().max(1);
        let (buffer_x, buffer_y) = self.view.window_to_buffer_coords(
            gtk::TextWindowType::Widget,
            x.round() as i32,
            y.round() as i32,
        );
        let line = match view_iter_at_location(&self.view, buffer_x, buffer_y) {
            Some(iter) => usize::try_from(iter.line())
                .unwrap_or(0)
                .min(line_count - 1),
            None => self.line_from_buffer_y(buffer_y).min(line_count - 1),
        };
        let col = self.visual_column_from_x(&text, &starts, buffer_x);
        Some((line, col))
    }

    /// Locate the line at buffer y without requiring a validated GTK layout.
    /// Prefer the real line y-ranges; if those are still stale/empty clamp to
    /// the nearest line (the first line for the top of the document).
    fn line_from_buffer_y(&self, buffer_y: i32) -> usize {
        let line_count = usize::try_from(self.buffer.line_count().max(0)).unwrap_or(0);
        if line_count == 0 {
            return 0;
        }
        let mut nearest = 0usize;
        let mut nearest_distance = i64::MAX;
        let mut any_positive_height = false;
        for line in 0..line_count {
            let Ok(line_i32) = i32::try_from(line) else {
                break;
            };
            let Some(iter) = self.buffer.iter_at_line(line_i32) else {
                continue;
            };
            let (y0, height) = self.view.line_yrange(&iter);
            if height > 0 {
                any_positive_height = true;
                if buffer_y >= y0 && buffer_y < y0.saturating_add(height) {
                    return line;
                }
                let distance = if buffer_y < y0 {
                    i64::from(y0) - i64::from(buffer_y)
                } else {
                    i64::from(buffer_y) - i64::from(y0.saturating_add(height))
                };
                if distance < nearest_distance {
                    nearest_distance = distance;
                    nearest = line;
                }
            }
        }
        if any_positive_height {
            return nearest;
        }
        // The layout has no measured line heights yet.  Buffer y is relative
        // to the document top, so it belongs to the first line.
        0
    }

    fn visual_column_from_x(&self, text: &str, starts: &[usize], buffer_x: i32) -> usize {
        let mut reference_line = 0usize;
        let mut max_columns = 0usize;
        for line in 0..starts.len() {
            let (start, end) = line_content_bounds(text, starts, line);
            let content = &text[start..end];
            let cols = columns::byte_to_visual_column(content, content.len());
            if cols > max_columns {
                max_columns = cols;
                reference_line = line;
            }
        }
        if max_columns == 0 {
            return 0;
        }
        let (start, end) = line_content_bounds(text, starts, reference_line);
        let content = &text[start..end];
        if let Ok(reference_line_i32) = i32::try_from(reference_line) {
            if let Some(line_iter) = self.buffer.iter_at_line(reference_line_i32) {
                let line_offset = line_iter.offset().max(0);
                let (y, height) = self.view.line_yrange(&line_iter);
                let probes = [y + height.max(1) / 2, y + 1, y];
                for probe_y in probes {
                    if let Some(at) = view_iter_at_location(&self.view, buffer_x, probe_y) {
                        let local_chars = at.offset().saturating_sub(line_offset).max(0) as usize;
                        let local_byte =
                            char_to_byte(content, local_chars).unwrap_or(content.len());
                        return columns::byte_to_visual_column(content, local_byte);
                    }
                }
            }
        }
        // Layout unavailable: map the pixel x through a measured monospace
        // layout of this line with tabs expanded to the shared tab width.
        self.fallback_visual_column_from_x(content, buffer_x)
    }

    fn fallback_visual_column_from_x(&self, content: &str, buffer_x: i32) -> usize {
        if buffer_x <= 0 || content.is_empty() {
            return 0;
        }
        let expanded = expand_tabs_for_columns(content);
        let visual_columns = expanded.chars().count();
        if visual_columns == 0 {
            return 0;
        }
        let layout = self.view.create_pango_layout(Some(&expanded));
        let (width, _height) = layout.pixel_size();
        if width <= 0 {
            return visual_columns;
        }
        let cell_width = width as f64 / visual_columns as f64;
        let col = (buffer_x as f64 / cell_width).round() as usize;
        col.clamp(0, visual_columns)
    }

    fn line_column_at_byte(&self, text: &str, starts: &[usize], byte: usize) -> (usize, usize) {
        let byte = byte.min(text.len());
        let line = text[..byte].matches('\n').count().min(starts.len() - 1);
        let (start, end) = line_content_bounds(text, starts, line);
        let content = &text[start..end];
        let local = byte.saturating_sub(start).min(content.len());
        let local = if content.is_char_boundary(local) {
            local
        } else {
            content
                .char_indices()
                .map(|(index, _)| index)
                .take_while(|&index| index < local)
                .last()
                .unwrap_or(0)
        };
        (line, columns::byte_to_visual_column(content, local))
    }

    // -----------------------------------------------------------------------
    // Multiple carets
    // -----------------------------------------------------------------------

    /// Add a caret (or selection) at widget coordinates `(x, y)`.
    pub fn add_caret_at_point(&self, x: f64, y: f64) {
        let text = self.engine.text();
        let (buffer_x, buffer_y) = self.view.window_to_buffer_coords(
            gtk::TextWindowType::Widget,
            x.round() as i32,
            y.round() as i32,
        );
        if let Some(iter) = view_iter_at_location(&self.view, buffer_x, buffer_y) {
            if let Some(byte) = char_to_byte(&text, iter.offset().max(0) as usize) {
                let _ = self.add_caret_at_byte(byte);
                return;
            }
        }
        // Layout may not be validated yet right after loading text; use the
        // same visual-column coordinate conversion as rectangular drags.
        if let Some((line, col)) = self.point_line_column(x, y) {
            let starts = columns::line_starts(&text);
            let (start, end) = line_content_bounds(&text, &starts, line);
            let content = &text[start..end];
            let byte = start + columns::visual_column_to_byte(content, col).min(content.len());
            let _ = self.add_caret_at_byte(byte);
        }
    }

    /// Add a collapsed caret at a byte offset (valid scalar boundary).
    pub fn add_caret_at_byte(&self, byte: usize) -> Result<(), CommandError> {
        *self.rect.borrow_mut() = None;
        *self.rect_geometry.borrow_mut() = None;
        self.carets.add(byte..byte)?;
        self.refresh_overlay_from_ranges();
        Ok(())
    }

    /// Add a caret (or repeat the active range's visual columns) on the line
    /// `delta` above the topmost or below the bottommost active range.
    pub fn add_caret_relative(&self, delta: isize) -> Result<bool, CommandError> {
        let text = self.engine.text();
        let starts = columns::line_starts(&text);
        let before = self.carets.ranges();
        let reference = if delta >= 0 {
            before.last().cloned()
        } else {
            before.first().cloned()
        };
        let reference = match reference {
            Some(range) => range,
            None => {
                let byte = self.engine.caret().unwrap_or(0);
                byte..byte
            }
        };
        let boundary = if delta >= 0 {
            reference.end
        } else {
            reference.start
        };
        let reference_line = text[..boundary.min(text.len())].matches('\n').count();
        let target = reference_line as isize + delta;
        if target < 0 || target >= starts.len() as isize {
            return Ok(false);
        }
        let target_line = target as usize;

        let (col_start, col_end) = if reference.start < reference.end {
            let (start_line, start_col) = self.line_column_at_byte(&text, &starts, reference.start);
            let (end_line, end_col) = self.line_column_at_byte(&text, &starts, reference.end);
            if start_line == reference_line && end_line == reference_line {
                (start_col, end_col)
            } else {
                let (_, col) = self.line_column_at_byte(&text, &starts, reference.start);
                (col, col)
            }
        } else {
            let (_, col) = self.line_column_at_byte(&text, &starts, reference.start);
            (col, col)
        };

        let rect =
            columns::map_rectangle(&text, &starts, target_line, target_line, col_start, col_end);
        let Some(row) = rect.rows.first() else {
            return Ok(false);
        };
        let range = row.byte_range.clone();
        *self.rect.borrow_mut() = None;
        *self.rect_geometry.borrow_mut() = None;
        self.carets.add(range)?;
        let changed = self.carets.ranges() != before;
        self.refresh_overlay_from_ranges();
        Ok(changed)
    }

    /// Remove the caret containing the primary insertion caret; the last
    /// caret is kept.
    pub fn remove_caret(&self) -> bool {
        let byte = self.engine.caret().unwrap_or(0);
        let had_rect = self.rect.borrow_mut().take().is_some();
        if had_rect {
            *self.rect_geometry.borrow_mut() = None;
        }
        let mut removed = self.carets.remove_at(byte);
        if !removed {
            // The native insert mark can sit between carets after an undo;
            // remove the nearest live caret when it is not inside one.
            let ranges = self.carets.ranges();
            if ranges.len() > 1 {
                let nearest = ranges
                    .iter()
                    .min_by_key(|range| {
                        range
                            .start
                            .saturating_sub(byte)
                            .max(byte.saturating_sub(range.end))
                    })
                    .map(|range| range.start);
                if let Some(target) = nearest {
                    removed = self.carets.remove_at(target);
                }
            }
        }
        if removed {
            self.refresh_overlay_from_ranges();
            true
        } else if had_rect {
            self.clear_overlay();
            true
        } else {
            false
        }
    }

    // -----------------------------------------------------------------------
    // Keyboard and visual synchronization
    // -----------------------------------------------------------------------

    fn handle_key(
        self: &Rc<Self>,
        keyval: gdk::Key,
        state: gdk::ModifierType,
    ) -> glib::Propagation {
        let control = state.contains(gdk::ModifierType::CONTROL_MASK);
        let alt = state.contains(gdk::ModifierType::ALT_MASK);
        let super_key = state.contains(gdk::ModifierType::SUPER_MASK);
        let unicode = keyval.to_unicode();

        if control && !alt {
            if let Some(ch) = unicode {
                match ch.to_ascii_lowercase() {
                    'c' => {
                        self.copy();
                        return glib::Propagation::Stop;
                    }
                    'x' => {
                        let _ = self.cut();
                        return glib::Propagation::Stop;
                    }
                    'v' => {
                        self.paste();
                        return glib::Propagation::Stop;
                    }
                    'a' => {
                        self.clear_special();
                        return glib::Propagation::Proceed;
                    }
                    _ => return glib::Propagation::Proceed,
                }
            }
        }

        if keyval == gdk::Key::Escape {
            self.clear_special();
            return glib::Propagation::Stop;
        }
        if keyval == gdk::Key::BackSpace {
            let _ = self.apply(&CaretEdit::Backspace);
            return glib::Propagation::Stop;
        }
        if keyval == gdk::Key::Delete {
            let _ = self.apply(&CaretEdit::Delete);
            return glib::Propagation::Stop;
        }
        if keyval == gdk::Key::Return || keyval == gdk::Key::KP_Enter {
            let _ = self.type_text("\n");
            return glib::Propagation::Stop;
        }
        if keyval == gdk::Key::Tab {
            let _ = self.type_text("\t");
            return glib::Propagation::Stop;
        }
        if keyval == gdk::Key::Up
            || keyval == gdk::Key::Down
            || keyval == gdk::Key::Left
            || keyval == gdk::Key::Right
            || keyval == gdk::Key::Home
            || keyval == gdk::Key::End
            || keyval == gdk::Key::Page_Up
            || keyval == gdk::Key::Page_Down
        {
            self.clear_special();
            return glib::Propagation::Proceed;
        }
        if !control && !alt && !super_key {
            if let Some(ch) = unicode {
                if !ch.is_control() {
                    let _ = self.type_text(&ch.to_string());
                    return glib::Propagation::Stop;
                }
            }
        }
        glib::Propagation::Proceed
    }

    fn after_buffer_change(&self) {
        if self.rect.borrow().is_some() {
            self.apply_rectangle_geometry();
        } else if self.carets.is_active() {
            self.refresh_overlay_from_ranges();
        } else {
            self.clear_overlay();
        }
    }

    fn refresh_overlay_from_ranges(&self) {
        let ranges = self.carets.ranges();
        if ranges.len() <= 1 && !self.carets.is_active() {
            self.clear_overlay();
        } else {
            self.apply_overlay(&ranges);
        }
    }

    fn apply_overlay(&self, ranges: &[Range<usize>]) {
        self.clear_overlay();
        let text = self.engine.text();
        for range in ranges {
            if range.is_empty() {
                continue;
            }
            let (Some(start), Some(end)) = (
                byte_to_char(&text, range.start),
                byte_to_char(&text, range.end),
            ) else {
                continue;
            };
            let (Ok(start), Ok(end)) = (i32::try_from(start), i32::try_from(end)) else {
                continue;
            };
            let start = self.buffer.iter_at_offset(start);
            let end = self.buffer.iter_at_offset(end);
            self.buffer.apply_tag(&self.selection_tag, &start, &end);
        }
    }

    fn clear_overlay(&self) {
        let buffer = &self.buffer;
        buffer.remove_tag(
            &self.selection_tag,
            &buffer.start_iter(),
            &buffer.end_iter(),
        );
    }
}

impl Drop for SelectionController {
    fn drop(&mut self) {
        *self.rect.borrow_mut() = None;
        *self.rect_geometry.borrow_mut() = None;
        self.carets.clear();
        self.clear_overlay();
        self.buffer.tag_table().remove(&self.selection_tag);
    }
}

/// Discard a return value that is either `bool` or unit across gtk-rs
/// point releases without triggering unit-binding lints.
fn ignore_return<T>(_: T) {}

/// Accept either `Option<ModifierType>` or a directly returned modifier state
/// from `Gesture::current_event_state` across gtk-rs point releases.
trait IntoModifierState {
    fn into_modifier_state(self) -> gdk::ModifierType;
}

impl IntoModifierState for gdk::ModifierType {
    fn into_modifier_state(self) -> gdk::ModifierType {
        self
    }
}

impl IntoModifierState for Option<gdk::ModifierType> {
    fn into_modifier_state(self) -> gdk::ModifierType {
        self.unwrap_or(gdk::ModifierType::empty())
    }
}

/// Convert widget-relative buffer coordinates to a text iter. The gtk-rs
/// binding may expose `iter_at_location` as either `Option<TextIter>` or a
/// directly returned `TextIter`; accept both so the build stays aligned with
/// the pinned GTK 4.8 bindings.
fn view_iter_at_location(
    view: &sourceview5::View,
    buffer_x: i32,
    buffer_y: i32,
) -> Option<gtk::TextIter> {
    trait IntoIterOption {
        fn into_iter_option(self) -> Option<gtk::TextIter>;
    }
    impl IntoIterOption for gtk::TextIter {
        fn into_iter_option(self) -> Option<gtk::TextIter> {
            Some(self)
        }
    }
    impl IntoIterOption for Option<gtk::TextIter> {
        fn into_iter_option(self) -> Option<gtk::TextIter> {
            self
        }
    }
    view.iter_at_location(buffer_x, buffer_y).into_iter_option()
}

fn line_content_bounds(text: &str, starts: &[usize], line: usize) -> (usize, usize) {
    let start = starts.get(line).copied().unwrap_or(text.len());
    let raw_end = starts.get(line + 1).copied().unwrap_or(text.len());
    let raw = &text[start..raw_end];
    let content = raw
        .strip_suffix("\r\n")
        .or_else(|| raw.strip_suffix('\n'))
        .unwrap_or(raw);
    (start, start + content.len())
}

/// Expand tabs using the shared visual column width so Pango can measure the
/// same column grid as `rustpad_editor::columns`.
fn expand_tabs_for_columns(line: &str) -> String {
    let mut expanded = String::with_capacity(line.len() + columns::TAB_WIDTH);
    let mut col = 0usize;
    for ch in line.chars() {
        if ch == '\t' {
            let spaces = columns::TAB_WIDTH - (col % columns::TAB_WIDTH);
            for _ in 0..spaces {
                expanded.push(' ');
            }
            col += spaces;
        } else {
            expanded.push(ch);
            col += 1;
        }
    }
    expanded
}

fn install_once(shell: &Rc<Shell>) -> bool {
    thread_local! {
        static INSTALLED: RefCell<HashMap<usize, Weak<Shell>>> = RefCell::new(HashMap::new());
    }
    let key = Rc::as_ptr(shell) as usize;
    INSTALLED.with(|installed| {
        let mut installed = installed.borrow_mut();
        installed.retain(|_, weak| weak.upgrade().is_some());
        if installed.get(&key).and_then(Weak::upgrade).is_some() {
            return false;
        }
        installed.insert(key, Rc::downgrade(shell));
        true
    })
}

fn ensure_tab(tab: &Rc<Tab>) -> Rc<SelectionController> {
    if let Some(controller) = tab.selection_controller() {
        return controller;
    }
    let controller = SelectionController::new(tab.engine().clone(), Rc::downgrade(tab));
    tab.set_selection_controller(controller.clone());
    controller
}

/// Install the selection controller on every existing tab, on new tabs, and
/// register the live editing actions.  Safe to call after shell creation.
pub fn install_selection(shell: &Rc<Shell>) {
    if !install_once(shell) {
        return;
    }
    for tab in shell.tabs().tabs() {
        let _ = ensure_tab(&tab);
    }
    let weak_shell = Rc::downgrade(shell);
    shell
        .tabs()
        .notebook()
        .connect_page_added(move |_, page, _| {
            let Some(shell) = weak_shell.upgrade() else {
                return;
            };
            if let Some(tab) = shell.tabs().tab_for_page(page) {
                let _ = ensure_tab(&tab);
            }
        });
    register_selection_actions(shell);
}

fn action_handler(
    shell: &Rc<Shell>,
    run: impl Fn(&Rc<Shell>, &Rc<SelectionController>) + 'static,
) -> Handler {
    let weak = Rc::downgrade(shell);
    Rc::new(move || {
        let Some(shell) = weak.upgrade() else {
            return;
        };
        if let Some(tab) = shell.current() {
            if let Some(controller) = tab.selection_controller() {
                run(&shell, &controller);
            }
        }
        shell.focus_editor();
    })
}

/// Handler for a mutating clipboard action: read-only documents refuse it
/// with a visible status before any buffer operation is attempted.
fn guarded_action_handler(
    shell: &Rc<Shell>,
    label: &'static str,
    run: impl Fn(&Rc<Shell>, &Rc<SelectionController>) + 'static,
) -> Handler {
    let weak = Rc::downgrade(shell);
    Rc::new(move || {
        let Some(shell) = weak.upgrade() else {
            return;
        };
        let Some(tab) = shell.current() else {
            shell.focus_editor();
            return;
        };
        if tab.is_read_only() || !tab.engine().view().is_editable() {
            shell.show_status(
                StatusKind::Error,
                format!("{label}: the document is read-only"),
            );
            shell.focus_editor();
            return;
        }
        if let Some(controller) = tab.selection_controller() {
            run(&shell, &controller);
        }
        shell.focus_editor();
    })
}

fn register_selection_actions(shell: &Rc<Shell>) {
    if let Some(spec) = shell.registry().spec("add-caret-above") {
        let handler = action_handler(shell, |shell, controller| {
            match controller.add_caret_relative(-1) {
                Ok(true) => shell.show_status(StatusKind::Info, "Caret added above"),
                Ok(false) => shell.show_status(StatusKind::Info, "No line above for caret"),
                Err(error) => shell.show_status(StatusKind::Error, format!("Add caret: {error}")),
            }
        });
        let _ = shell.registry().set_handler(spec.action, handler);
    }
    if let Some(spec) = shell.registry().spec("add-caret-below") {
        let handler = action_handler(shell, |shell, controller| {
            match controller.add_caret_relative(1) {
                Ok(true) => shell.show_status(StatusKind::Info, "Caret added below"),
                Ok(false) => shell.show_status(StatusKind::Info, "No line below for caret"),
                Err(error) => shell.show_status(StatusKind::Error, format!("Add caret: {error}")),
            }
        });
        let _ = shell.registry().set_handler(spec.action, handler);
    }
    if let Some(spec) = shell.registry().spec("remove-caret") {
        let handler = action_handler(shell, |shell, controller| {
            if controller.remove_caret() {
                shell.show_status(StatusKind::Info, "Caret removed");
            } else {
                shell.show_status(StatusKind::Info, "Last caret kept");
            }
        });
        let _ = shell.registry().set_handler(spec.action, handler);
    }
    if let Some(spec) = shell.registry().spec("clear-carets") {
        let handler = action_handler(shell, |shell, controller| {
            controller.clear_special();
            shell.show_status(StatusKind::Info, "Extra carets cleared");
        });
        let _ = shell.registry().set_handler(spec.action, handler);
    }
    for (action, direction, label) in [
        ("rect-select-up", RectDirection::Up, "Rectangle extended up"),
        (
            "rect-select-down",
            RectDirection::Down,
            "Rectangle extended down",
        ),
        (
            "rect-select-left",
            RectDirection::Left,
            "Rectangle extended left",
        ),
        (
            "rect-select-right",
            RectDirection::Right,
            "Rectangle extended right",
        ),
    ] {
        if let Some(spec) = shell.registry().spec(action) {
            // Selection is not a buffer mutation: rectangular selection and
            // copying stay available on read-only content.
            let handler = action_handler(shell, move |shell, controller| {
                controller.extend_rectangle(direction);
                shell.show_status(StatusKind::Info, label);
            });
            let _ = shell.registry().set_handler(spec.action, handler);
        }
    }

    if let Some(spec) = shell.registry().spec("copy") {
        let weak = Rc::downgrade(shell);
        let _ = shell.registry().set_handler(
            spec.action,
            Rc::new(move || {
                let Some(shell) = weak.upgrade() else {
                    return;
                };
                if let Some(tab) = shell.current() {
                    if let Some(view) = tab.large_view() {
                        crate::wiring::performance::large::run_viewer_command(
                            &shell, &view, "copy",
                        );
                        return;
                    }
                    if let Some(controller) = tab.selection_controller() {
                        controller.copy_action();
                    }
                }
                shell.focus_editor();
            }),
        );
    }
    if let Some(spec) = shell.registry().spec("cut") {
        let handler = guarded_action_handler(shell, "Cut", |_shell, controller| {
            controller.cut_action();
        });
        let _ = shell.registry().set_handler(spec.action, handler);
    }
    if let Some(spec) = shell.registry().spec("paste") {
        let handler = guarded_action_handler(shell, "Paste", |_shell, controller| {
            controller.paste_action();
        });
        let _ = shell.registry().set_handler(spec.action, handler);
    }
    if let Some(spec) = shell.registry().spec("select-all") {
        let weak = Rc::downgrade(shell);
        let _ = shell.registry().set_handler(
            spec.action,
            Rc::new(move || {
                let Some(shell) = weak.upgrade() else {
                    return;
                };
                if let Some(tab) = shell.current() {
                    if let Some(view) = tab.large_view() {
                        crate::wiring::performance::large::run_viewer_command(
                            &shell,
                            &view,
                            "select-all",
                        );
                        return;
                    }
                    if let Some(controller) = tab.selection_controller() {
                        controller.select_all_action();
                    }
                }
                shell.focus_editor();
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::gtk_thread;
    use gtk::glib;

    fn pump() {
        let context = glib::MainContext::default();
        for _ in 0..10 {
            for _ in 0..1000 {
                if !context.iteration(false) {
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    fn open_shell() -> (gtk::Window, Rc<Shell>) {
        let window = gtk::Window::new();
        let shell = Shell::new(&window);
        crate::wiring::core::install_wiring(&shell);
        shell.present();
        pump();
        (window, shell)
    }

    fn read_clipboard(view: &sourceview5::View) -> String {
        let result = Rc::new(RefCell::new(None::<String>));
        let out = result.clone();
        view.clipboard()
            .read_text_async(None::<&gtk::gio::Cancellable>, move |value| {
                *out.borrow_mut() = value.ok().flatten().map(|text| text.to_string());
            });
        let context = glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while result.borrow().is_none() && std::time::Instant::now() < deadline {
            while context.iteration(false) {}
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let text = result.borrow().clone();
        text.unwrap_or_default()
    }

    #[test]
    fn t036_selection_controller_installed_for_existing_and_new_tabs() {
        gtk_thread::run(|| {
            let (window, shell) = open_shell();
            let first = shell.current().unwrap();
            let first_controller = first
                .selection_controller()
                .expect("existing tab has a selection controller");
            assert!(!first_controller.is_active());

            shell.registry().dispatch("new-tab");
            pump();
            let second = shell.current().unwrap();
            let second_controller = second
                .selection_controller()
                .expect("new tab has a selection controller");
            assert!(!Rc::ptr_eq(&first_controller, &second_controller));
            assert_ne!(second.id(), first.id());

            let weak = Rc::downgrade(&second_controller);
            drop(second_controller);
            drop(first_controller);
            drop(second);
            drop(first);
            shell.close_current();
            pump();
            assert!(
                weak.upgrade().is_none(),
                "closed tab's selection controller is not retained"
            );
            window.destroy();
        });
    }

    #[test]
    fn t036_rectangular_drag_keyboard_ragged_and_typing_undo() {
        gtk_thread::run(|| {
            let (window, shell) = open_shell();
            let tab = shell.current().unwrap();
            let engine = tab.engine();
            let original = "abcd\nlongline\nxy";
            engine.load(original);
            let buffer = engine.buffer();
            buffer.place_cursor(&buffer.iter_at_offset(1));

            // Keyboard extension: columns 1..3 over three lines, clamped on
            // the short final line.
            for action in [
                "win.rect-select-right",
                "win.rect-select-right",
                "win.rect-select-down",
                "win.rect-select-down",
            ] {
                window.activate_action(action, None).unwrap();
            }
            pump();
            let controller = tab.selection_controller().unwrap();
            assert!(controller.is_active());
            assert_eq!(controller.ranges(), vec![1..3, 6..8, 15..16]);
            assert!(
                buffer
                    .iter_at_offset(1)
                    .tags()
                    .iter()
                    .any(|tag| tag.name().as_deref() == Some("rustpad-selection-overlay")),
                "rectangular selection has a live visual overlay"
            );

            assert!(
                controller.type_text("Z").unwrap().is_some(),
                "rectangular typing produced an edit"
            );
            assert_eq!(engine.text(), "aZd\nlZgline\nxZ");
            window.activate_action("win.undo", None).unwrap();
            pump();
            assert_eq!(engine.text(), original);
            assert!(!buffer.can_undo(), "rectangular edit is one undo step");
            window.destroy();
        });
    }

    #[test]
    fn t036_rectangular_drag_coordinate_conversion_with_tabs() {
        gtk_thread::run(|| {
            let (window, shell) = open_shell();
            let tab = shell.current().unwrap();
            let engine = tab.engine();
            engine.load("a\tb\nzzzzzz");
            let controller = tab.selection_controller().unwrap();
            let view = engine.view();
            let (start_x, start_y) =
                view.buffer_to_window_coords(gtk::TextWindowType::Widget, 0, 0);
            let (end_x, end_y) = view.buffer_to_window_coords(gtk::TextWindowType::Widget, 500, 0);
            controller.begin_rectangle_drag(start_x as f64, (start_y + 4) as f64);
            controller.end_rectangle_drag(end_x as f64, (end_y + 4) as f64);
            pump();
            assert!(controller.is_active());
            let ranges = controller.ranges();
            assert_eq!(ranges.len(), 1);
            assert_eq!(&engine.text()[ranges[0].clone()], "a\tb");
            controller.clear_special();
            assert!(!controller.is_active());
            window.destroy();
        });
    }

    #[test]
    fn t036_multicaret_actions_live_and_one_undo() {
        gtk_thread::run(|| {
            let (window, shell) = open_shell();
            let tab = shell.current().unwrap();
            let engine = tab.engine();
            let original = "abcd\nefgh\nijkl";
            engine.load(original);
            let buffer = engine.buffer();
            buffer.place_cursor(&buffer.iter_at_offset(2));

            window.activate_action("win.add-caret-below", None).unwrap();
            window.activate_action("win.add-caret-below", None).unwrap();
            pump();
            let controller = tab.selection_controller().unwrap();
            assert_eq!(controller.ranges(), vec![2..2, 7..7, 12..12]);

            assert!(
                controller.type_text("ü").unwrap().is_some(),
                "multi-caret typing produced an edit"
            );
            assert_eq!(engine.text(), "abücd\nefügh\nijükl");
            window.activate_action("win.undo", None).unwrap();
            pump();
            assert_eq!(engine.text(), original);
            assert!(!buffer.can_undo(), "multi-caret typing is one undo step");

            // Remove and clear are real entry points and never touch undo.
            let before = buffer.can_undo();
            assert!(controller.ranges().len() >= 2);
            window.activate_action("win.remove-caret", None).unwrap();
            pump();
            assert!(controller.ranges().len() < 3);
            window.activate_action("win.clear-carets", None).unwrap();
            pump();
            assert!(!controller.is_active());
            assert_eq!(buffer.can_undo(), before);
            assert_eq!(engine.text(), original);

            // Without a special selection, native insertion still works.
            buffer.insert_at_cursor("!");
            assert!(engine.text().contains('!'));
            window.destroy();
        });
    }

    #[test]
    fn t036_live_clipboard_and_delete_operations_use_all_ranges() {
        gtk_thread::run(|| {
            let (window, shell) = open_shell();
            let tab = shell.current().unwrap();
            let engine = tab.engine();
            let original = "aaaa\nbbbb\ncccc";
            engine.load(original);
            let controller = tab.selection_controller().unwrap();
            let buffer = engine.buffer();
            buffer.place_cursor(&buffer.iter_at_offset(1));

            // Rectangular columns 1..3 over three lines, then Cut.
            for action in [
                "win.rect-select-right",
                "win.rect-select-right",
                "win.rect-select-down",
                "win.rect-select-down",
            ] {
                window.activate_action(action, None).unwrap();
            }
            pump();
            assert_eq!(controller.ranges(), vec![1..3, 6..8, 11..13]);
            window.activate_action("win.cut", None).unwrap();
            pump();
            assert_eq!(engine.text(), "aa\nbb\ncc");
            window.activate_action("win.undo", None).unwrap();
            pump();
            assert_eq!(engine.text(), original);
            assert!(!buffer.can_undo());

            // Multiple live carets with distributed clipboard paste.
            controller.clear_special();
            buffer.place_cursor(&buffer.iter_at_offset(1));
            window.activate_action("win.add-caret-below", None).unwrap();
            window.activate_action("win.add-caret-below", None).unwrap();
            pump();
            assert_eq!(controller.ranges(), vec![1..1, 6..6, 11..11]);
            engine.view().clipboard().set_text("X\nY\nZ");
            window.activate_action("win.paste", None).unwrap();
            let expected = "aXaaa\nbYbbb\ncZccc";
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while engine.text() != expected && std::time::Instant::now() < deadline {
                while glib::MainContext::default().iteration(false) {}
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            assert_eq!(engine.text(), expected, "paste used every live caret");
            window.activate_action("win.undo", None).unwrap();
            pump();
            assert_eq!(engine.text(), original);
            assert!(!buffer.can_undo());

            // Backspace deletes one scalar at every live caret in one undo step.
            controller.clear_special();
            buffer.place_cursor(&buffer.iter_at_offset(1));
            window.activate_action("win.add-caret-below", None).unwrap();
            window.activate_action("win.add-caret-below", None).unwrap();
            pump();
            assert!(
                controller.apply(&CaretEdit::Backspace).unwrap().is_some(),
                "multi-caret deletion produced an edit"
            );
            assert_eq!(engine.text(), "aaa\nbbb\nccc");
            window.activate_action("win.undo", None).unwrap();
            pump();
            assert_eq!(engine.text(), original);
            assert!(!buffer.can_undo());
            window.destroy();
        });
    }

    #[test]
    fn t036_selection_controller_native_input_preserved_when_inactive() {
        gtk_thread::run(|| {
            let (window, shell) = open_shell();
            let tab = shell.current().unwrap();
            let engine = tab.engine();
            engine.load("hello");
            let controller = tab.selection_controller().unwrap();
            assert!(!controller.is_active());
            engine.buffer().insert_at_cursor("!");
            assert_eq!(engine.text(), "!hello");
            assert!(engine.buffer().can_undo());
            // Ctrl+Z native path still uses the buffer's undo stack.
            engine.buffer().undo();
            assert_eq!(engine.text(), "hello");
            window.destroy();
        });
    }

    #[test]
    fn t066_read_only_special_selection_copies_but_refuses_mutations() {
        gtk_thread::run(|| {
            let (window, shell) = open_shell();
            let tab = shell.current().unwrap();
            let engine = tab.engine();
            let original = "aaaa\nbbbb\ncccc";
            engine.load(original);
            let buffer = engine.buffer();
            buffer.place_cursor(&buffer.iter_at_offset(1));
            let controller = tab.selection_controller().unwrap();

            window
                .activate_action("win.toggle-read-only", None)
                .unwrap();
            pump();
            assert!(tab.is_read_only());
            assert!(!engine.view().is_editable());

            // Rectangular selection and multiple carets are non-mutating and
            // remain available on read-only content through the real actions.
            for action in [
                "win.rect-select-right",
                "win.rect-select-right",
                "win.rect-select-down",
                "win.rect-select-down",
            ] {
                window.activate_action(action, None).unwrap();
                pump();
            }
            assert!(controller.is_active());
            assert_eq!(controller.ranges(), vec![1..3, 6..8, 11..13]);
            window.activate_action("win.copy", None).unwrap();
            pump();
            assert_eq!(
                read_clipboard(engine.view()),
                "aa\nbb\ncc",
                "Copy on read-only content copies the rectangular selection"
            );
            window.activate_action("win.clear-carets", None).unwrap();
            pump();
            buffer.place_cursor(&buffer.iter_at_offset(1));
            window.activate_action("win.add-caret-below", None).unwrap();
            pump();
            assert_eq!(controller.ranges(), vec![1..1, 6..6]);
            window.activate_action("win.copy", None).unwrap();
            pump();

            // Alt+drag rectangular selection also stays available read-only.
            controller.clear_special();
            pump();
            let view = engine.view();
            let (start_x, start_y) =
                view.buffer_to_window_coords(gtk::TextWindowType::Widget, 0, 0);
            let (end_x, end_y) = view.buffer_to_window_coords(gtk::TextWindowType::Widget, 500, 0);
            controller.begin_rectangle_drag(start_x as f64, (start_y + 4) as f64);
            controller.end_rectangle_drag(end_x as f64, (end_y + 4) as f64);
            pump();
            assert!(controller.is_active(), "Alt+drag selection on read-only");
            assert_eq!(controller.ranges(), vec![0..4]);
            window.activate_action("win.copy", None).unwrap();
            pump();
            assert_eq!(read_clipboard(engine.view()), "aaaa");

            // Ctrl+C stays non-mutating and copies the special range.
            engine.view().clipboard().set_text("reset");
            assert!(matches!(
                controller.handle_key(
                    gtk::gdk::Key::from_name("c").expect("c keyval"),
                    gtk::gdk::ModifierType::CONTROL_MASK
                ),
                glib::Propagation::Stop
            ));
            assert_eq!(read_clipboard(engine.view()), "aaaa");

            // Every actual mutation path refuses the edit without dirtying.
            assert!(controller.type_text("Z").unwrap().is_none());
            assert!(controller.apply(&CaretEdit::Delete).unwrap().is_none());
            let z = gtk::gdk::Key::from_name("z").expect("z keyval");
            let ctrl = gtk::gdk::ModifierType::CONTROL_MASK;
            for (key, state) in [
                (gtk::gdk::Key::BackSpace, gtk::gdk::ModifierType::empty()),
                (gtk::gdk::Key::Delete, gtk::gdk::ModifierType::empty()),
                (gtk::gdk::Key::Return, gtk::gdk::ModifierType::empty()),
                (gtk::gdk::Key::Tab, gtk::gdk::ModifierType::empty()),
                (z, gtk::gdk::ModifierType::empty()),
            ] {
                assert!(matches!(
                    controller.handle_key(key, state),
                    glib::Propagation::Stop
                ));
            }
            assert!(matches!(
                controller.handle_key(gtk::gdk::Key::from_name("x").expect("x keyval"), ctrl),
                glib::Propagation::Stop
            ));
            assert!(matches!(
                controller.handle_key(gtk::gdk::Key::from_name("v").expect("v keyval"), ctrl),
                glib::Propagation::Stop
            ));
            engine.view().clipboard().set_text("PASTE");
            controller.cut_action();
            controller.paste_action();
            pump();
            assert_eq!(engine.text(), original);
            assert!(
                !tab.is_dirty(),
                "refused special-selection edits must not dirty the tab"
            );

            // Defense in depth: even when only the view is non-editable, a
            // lingering special selection cannot mutate but can still copy.
            window
                .activate_action("win.toggle-read-only", None)
                .unwrap();
            pump();
            assert!(!tab.is_read_only());
            assert!(controller.is_active());
            engine.view().set_editable(false);
            assert!(controller.type_text("Z").unwrap().is_none());
            assert!(matches!(
                controller.handle_key(gtk::gdk::Key::BackSpace, gtk::gdk::ModifierType::empty()),
                glib::Propagation::Stop
            ));
            window.activate_action("win.copy", None).unwrap();
            pump();
            assert_eq!(read_clipboard(engine.view()), "aaaa");
            engine.view().set_editable(true);
            controller.clear_special();
            assert_eq!(engine.text(), original);
            assert!(!tab.is_dirty());
            window.destroy();
        });
    }
}
