//! Bracket pair highlighting and invisible-character display for
//! GtkSourceView buffers.
//!
//! ## Bracket matching
//!
//! Uses the GtkSourceBuffer built-in bracket highlighting
//! (`highlight-matching-brackets` property). When the cursor is placed on or
//! adjacent to a bracket character (`(`, `)`, `[`, `]`, `{`, `}`), the
//! matching bracket is highlighted with a dedicated style. Nested and unmatched
//! delimiters are handled by the native engine.
//!
//! ## Invisible characters
//!
//! Uses GtkSourceView's whitespace display (`show-whitespace` property and
//! related flags) to overlay visible glyphs for spaces, tabs and line endings.
//! These overlays are purely visual and never modify the stored text, the dirty
//! flag, undo history, or cursor position.
//!
//! Both toggles are exposed through simple boolean getters and setters.
//! The caller is responsible for restoring the dirty flag after toggling if
//! needed (the native setter does not dirty the buffer, but we apply that
//! safeguard for consistency).

use sourceview5::prelude::*;

// ---------------------------------------------------------------------------
// Bracket matching
// ---------------------------------------------------------------------------

/// Whether bracket matching is enabled on `buffer`.
pub fn bracket_matching_enabled(buffer: &sourceview5::Buffer) -> bool {
    buffer.is_highlight_matching_brackets()
}

/// Enable or disable bracket matching. The buffer's modified flag is saved
/// and restored, because we treat this as a visual-only change.
pub fn set_bracket_matching(buffer: &sourceview5::Buffer, enabled: bool) {
    let was_modified = buffer.is_modified();
    buffer.set_highlight_matching_brackets(enabled);
    buffer.set_modified(was_modified);
}

/// Toggle bracket matching on / off. Returns the new state.
pub fn toggle_bracket_matching(buffer: &sourceview5::Buffer) -> bool {
    let new_state = !bracket_matching_enabled(buffer);
    set_bracket_matching(buffer, new_state);
    new_state
}

// ---------------------------------------------------------------------------
// Invisible-character display (spaces, tabs, line endings)
// ---------------------------------------------------------------------------

/// Whether whitespace characters are visible on `view`.
///
/// GtkSourceView 5 draws invisible characters through the view's
/// `GtkSourceSpaceDrawer`; its `enable-matrix` flag is the on/off switch.
/// The flag is read through the GObject property, which is stable across
/// sourceview5 binding versions (the generated getter name differs).
pub fn whitespace_visible(view: &sourceview5::View) -> bool {
    view.space_drawer().property::<bool>("enable-matrix")
}

/// Show or hide whitespace markers (spaces, tabs, line endings).
/// The buffer's modified flag is saved and restored because this is a
/// visual-only change.
pub fn set_whitespace_visible(view: &sourceview5::View, enabled: bool) {
    let buffer_ref = view.buffer().downcast::<sourceview5::Buffer>().ok();
    let was_modified = buffer_ref.as_ref().is_some_and(|b| b.is_modified());
    let drawer = view.space_drawer();
    if enabled {
        // Spaces, tabs, newlines and non-breaking spaces at every location.
        drawer.set_types_for_locations(
            sourceview5::SpaceLocationFlags::ALL,
            sourceview5::SpaceTypeFlags::ALL,
        );
    }
    drawer.set_enable_matrix(enabled);
    if let Some(buf) = buffer_ref {
        buf.set_modified(was_modified);
    }
}

/// Apply RustPad's marker defaults to a freshly created editor. The native
/// GtkSourceBuffer default highlights brackets; RustPad starts with both
/// markers off (see [`MarkerSettings::default`]) and lets the user opt in.
pub fn install_defaults(buffer: &sourceview5::Buffer, view: &sourceview5::View) {
    apply_settings(buffer, view, &MarkerSettings::default());
}

/// Toggle whitespace visibility on / off. Returns the new state.
pub fn toggle_whitespace_visible(view: &sourceview5::View) -> bool {
    let new_state = !whitespace_visible(view);
    set_whitespace_visible(view, new_state);
    new_state
}

// ---------------------------------------------------------------------------
// Combined control (convenience for exposing both on a live source view)
// ---------------------------------------------------------------------------

/// Marker visibility settings for a single editor view.
/// The default has both markers off.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MarkerSettings {
    /// Whether matching brackets are highlighted.
    pub bracket_matching: bool,
    /// Whether spaces, tabs and line endings are shown as visible glyphs.
    pub whitespace: bool,
}

/// Apply `settings` to the given buffer and view.
pub fn apply_settings(
    buffer: &sourceview5::Buffer,
    view: &sourceview5::View,
    settings: &MarkerSettings,
) {
    set_bracket_matching(buffer, settings.bracket_matching);
    set_whitespace_visible(view, settings.whitespace);
}

/// Read the current marker settings from a buffer and view.
pub fn current_settings(buffer: &sourceview5::Buffer, view: &sourceview5::View) -> MarkerSettings {
    MarkerSettings {
        bracket_matching: bracket_matching_enabled(buffer),
        whitespace: whitespace_visible(view),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gtk_thread;

    // -----------------------------------------------------------------------
    // Helper: create a buffer and view in the GTK thread
    // -----------------------------------------------------------------------

    /// The buffer and view of a real RustPad editor (`SourceEngine`), so the
    /// default checks cover what the application actually creates.
    fn make_editor() -> (sourceview5::Buffer, sourceview5::View) {
        let engine = crate::SourceEngine::new();
        (engine.buffer().clone(), engine.view().clone())
    }

    // -----------------------------------------------------------------------
    // Bracket matching tests
    // -----------------------------------------------------------------------

    #[test]
    fn t029_bracket_matching_defaults_off() {
        gtk_thread::run(|| {
            let (buffer, _view) = make_editor();
            assert!(
                !bracket_matching_enabled(&buffer),
                "bracket matching should be off by default"
            );
        });
    }

    #[test]
    fn t029_bracket_matching_can_be_toggled() {
        gtk_thread::run(|| {
            let (buffer, _view) = make_editor();
            buffer.set_text("fn main() { return 0; }");
            buffer.set_modified(false);

            // Enable
            let new_state = toggle_bracket_matching(&buffer);
            assert!(new_state);
            assert!(bracket_matching_enabled(&buffer));
            assert!(
                !buffer.is_modified(),
                "toggling bracket matching dirtied the buffer"
            );

            // Disable
            let new_state = toggle_bracket_matching(&buffer);
            assert!(!new_state);
            assert!(!bracket_matching_enabled(&buffer));
            assert!(
                !buffer.is_modified(),
                "toggling bracket matching dirtied the buffer"
            );
        });
    }

    #[test]
    fn t029_bracket_matching_preserves_dirty_state() {
        gtk_thread::run(|| {
            let (buffer, _view) = make_editor();
            buffer.set_text("let x = [1, 2, 3];");
            // Simulate a dirty buffer
            buffer.set_modified(true);

            set_bracket_matching(&buffer, true);
            assert!(buffer.is_modified(), "dirty flag was cleared");
            assert!(bracket_matching_enabled(&buffer));

            set_bracket_matching(&buffer, false);
            assert!(buffer.is_modified(), "dirty flag was cleared");
            assert!(!bracket_matching_enabled(&buffer));
        });
    }

    #[test]
    fn t029_bracket_matching_never_changes_text() {
        gtk_thread::run(|| {
            let (buffer, _view) = make_editor();
            let text = "fn main() { return 0; }";
            buffer.set_text(text);
            buffer.set_modified(false);

            set_bracket_matching(&buffer, true);
            assert_eq!(
                buffer.text(&buffer.start_iter(), &buffer.end_iter(), true),
                text
            );
            assert!(!buffer.is_modified());

            set_bracket_matching(&buffer, false);
            assert_eq!(
                buffer.text(&buffer.start_iter(), &buffer.end_iter(), true),
                text
            );
            assert!(!buffer.is_modified());
        });
    }

    #[test]
    fn t029_bracket_matching_preserves_undo_history() {
        gtk_thread::run(|| {
            let (buffer, _view) = make_editor();
            buffer.set_text("start");
            buffer.set_modified(false);

            // Toggle bracket matching
            set_bracket_matching(&buffer, true);
            set_bracket_matching(&buffer, false);

            // No undo steps should be created by toggling
            assert!(
                !buffer.can_undo(),
                "toggling bracket matching added undo steps"
            );
            assert_eq!(
                buffer.text(&buffer.start_iter(), &buffer.end_iter(), true),
                "start"
            );
        });
    }

    // -----------------------------------------------------------------------
    // Whitespace visibility tests
    // -----------------------------------------------------------------------

    #[test]
    fn t029_whitespace_visibility_defaults_off() {
        gtk_thread::run(|| {
            let (_buffer, view) = make_editor();
            assert!(
                !whitespace_visible(&view),
                "whitespace should be off by default"
            );
        });
    }

    #[test]
    fn t029_whitespace_visibility_can_be_toggled() {
        gtk_thread::run(|| {
            let (buffer, view) = make_editor();
            buffer.set_text("hello world");
            buffer.set_modified(false);

            // Enable
            let new_state = toggle_whitespace_visible(&view);
            assert!(new_state);
            assert!(whitespace_visible(&view));
            assert!(
                !buffer.is_modified(),
                "toggling whitespace dirtied the buffer"
            );

            // Disable
            let new_state = toggle_whitespace_visible(&view);
            assert!(!new_state);
            assert!(!whitespace_visible(&view));
            assert!(
                !buffer.is_modified(),
                "toggling whitespace dirtied the buffer"
            );
        });
    }

    #[test]
    fn t029_whitespace_visibility_preserves_dirty_state() {
        gtk_thread::run(|| {
            let (buffer, view) = make_editor();
            buffer.set_text("dirty\ntext");
            buffer.set_modified(true);

            set_whitespace_visible(&view, true);
            assert!(buffer.is_modified(), "dirty flag was cleared");
            assert!(whitespace_visible(&view));

            set_whitespace_visible(&view, false);
            assert!(buffer.is_modified(), "dirty flag was cleared");
            assert!(!whitespace_visible(&view));
        });
    }

    #[test]
    fn t029_whitespace_visibility_never_changes_text() {
        gtk_thread::run(|| {
            let (buffer, view) = make_editor();
            let text = "hello\tworld\n  indented";
            buffer.set_text(text);
            buffer.set_modified(false);

            set_whitespace_visible(&view, true);
            assert_eq!(
                buffer.text(&buffer.start_iter(), &buffer.end_iter(), true),
                text
            );
            assert!(!buffer.is_modified());

            set_whitespace_visible(&view, false);
            assert_eq!(
                buffer.text(&buffer.start_iter(), &buffer.end_iter(), true),
                text
            );
            assert!(!buffer.is_modified());
        });
    }

    #[test]
    fn t029_whitespace_visibility_preserves_undo_history() {
        gtk_thread::run(|| {
            let (buffer, view) = make_editor();
            buffer.set_text("test content");
            buffer.set_modified(false);

            // Toggle whitespace
            set_whitespace_visible(&view, true);
            set_whitespace_visible(&view, false);

            // No undo steps should be created
            assert!(!buffer.can_undo(), "toggling whitespace added undo steps");
            assert_eq!(
                buffer.text(&buffer.start_iter(), &buffer.end_iter(), true),
                "test content"
            );
        });
    }

    // -----------------------------------------------------------------------
    // Combined / integration tests
    // -----------------------------------------------------------------------

    #[test]
    fn t029_marker_settings_default() {
        let settings = MarkerSettings::default();
        assert!(!settings.bracket_matching);
        assert!(!settings.whitespace);
    }

    #[test]
    fn t029_apply_and_read_settings_roundtrip() {
        gtk_thread::run(|| {
            let (buffer, view) = make_editor();
            buffer.set_text("fn test() {\n  let a = [1, 2];\n}");

            // Enable both
            let settings = MarkerSettings {
                bracket_matching: true,
                whitespace: true,
            };
            apply_settings(&buffer, &view, &settings);
            let read = current_settings(&buffer, &view);
            assert_eq!(read, settings);

            // Disable both
            let settings = MarkerSettings::default();
            apply_settings(&buffer, &view, &settings);
            let read = current_settings(&buffer, &view);
            assert_eq!(read, settings);
        });
    }

    #[test]
    fn t029_toggles_never_change_bytes() {
        gtk_thread::run(|| {
            let (buffer, view) = make_editor();
            // Representative file content with nested brackets, tabs, spaces
            let text = "{\n  \"key\": [\n    1,\n    2\n  ]\n}\n";
            buffer.set_text(text);
            buffer.set_modified(false);

            let version_before = {
                let start = buffer.start_iter();
                let end = buffer.end_iter();
                let text = buffer.text(&start, &end, true).to_string();
                text
            };

            // Toggle bracket matching multiple times
            for _ in 0..5 {
                toggle_bracket_matching(&buffer);
            }
            assert!(!buffer.is_modified());
            assert_eq!(
                buffer.text(&buffer.start_iter(), &buffer.end_iter(), true),
                version_before
            );

            // Toggle whitespace multiple times
            for _ in 0..5 {
                toggle_whitespace_visible(&view);
            }
            assert!(!buffer.is_modified());
            assert_eq!(
                buffer.text(&buffer.start_iter(), &buffer.end_iter(), true),
                version_before
            );

            // Toggle both together
            for _ in 0..3 {
                toggle_bracket_matching(&buffer);
                toggle_whitespace_visible(&view);
            }
            assert!(!buffer.is_modified());
            assert_eq!(
                buffer.text(&buffer.start_iter(), &buffer.end_iter(), true),
                version_before
            );
        });
    }

    /// Verify that nested bracket pairs are handled correctly by the native
    /// engine (this test just checks that the feature can be enabled without
    /// error on deeply nested content; the actual rendering is done by GTK).
    #[test]
    fn t029_nested_bracket_pairs_do_not_cause_errors() {
        gtk_thread::run(|| {
            let (buffer, _view) = make_editor();
            let nested = "[[[{'a': [[1, 2], [3]]}]]]";
            buffer.set_text(nested);
            buffer.set_modified(false);

            // Enable bracket matching on deeply nested content
            set_bracket_matching(&buffer, true);
            assert!(bracket_matching_enabled(&buffer));
            assert!(!buffer.is_modified());

            // Text is unchanged
            assert_eq!(
                buffer.text(&buffer.start_iter(), &buffer.end_iter(), true),
                nested
            );
        });
    }

    /// Unmatched delimiters should not cause problems.
    #[test]
    fn t029_unmatched_delimiters_do_not_cause_errors() {
        gtk_thread::run(|| {
            let (buffer, _view) = make_editor();
            let text = "unmatched: ( { [ ]";
            buffer.set_text(text);
            buffer.set_modified(false);

            set_bracket_matching(&buffer, true);
            assert!(bracket_matching_enabled(&buffer));
            assert!(!buffer.is_modified());

            assert_eq!(
                buffer.text(&buffer.start_iter(), &buffer.end_iter(), true),
                text
            );
        });
    }

    /// Verify buffer and view handle content with tabs and spaces correctly.
    #[test]
    fn t029_whitespace_markers_with_tabs_and_spaces() {
        gtk_thread::run(|| {
            let (buffer, view) = make_editor();
            let text = "\tline with tab\n  line with spaces\n\t\tmixed";
            buffer.set_text(text);
            buffer.set_modified(false);

            set_whitespace_visible(&view, true);
            assert!(whitespace_visible(&view));
            assert!(!buffer.is_modified());
            assert_eq!(
                buffer.text(&buffer.start_iter(), &buffer.end_iter(), true),
                text
            );

            set_whitespace_visible(&view, false);
            assert!(!whitespace_visible(&view));
            assert!(!buffer.is_modified());
            assert_eq!(
                buffer.text(&buffer.start_iter(), &buffer.end_iter(), true),
                text
            );
        });
    }

    /// Preserve selection, undo and dirty state through marker toggles.
    #[test]
    fn t029_marker_toggles_preserve_selection_undo_dirty() {
        gtk_thread::run(|| {
            let (buffer, view) = make_editor();
            let text = "fn test() {\n  return 42;\n}";
            buffer.set_text(text);
            buffer.set_modified(true); // simulate unsaved changes

            // Make a selection
            let start = buffer.iter_at_offset(3); // 't' in 'test'
            let end = buffer.iter_at_offset(7); // 't)' -> select "test"
            buffer.select_range(&start, &end);

            // Verify selection exists and buffer is dirty
            let (sel_start, sel_end) = buffer.selection_bounds().unwrap();
            assert!(sel_start.offset() < sel_end.offset());
            assert!(buffer.is_modified());

            // Toggle bracket matching
            toggle_bracket_matching(&buffer);

            // Selection must still be present
            let (sel_start2, sel_end2) = buffer.selection_bounds().unwrap();
            assert_eq!(sel_start.offset(), sel_start2.offset());
            assert_eq!(sel_end.offset(), sel_end2.offset());

            // Dirty flag preserved
            assert!(
                buffer.is_modified(),
                "dirty flag was lost after bracket matching toggle"
            );

            // Text unchanged
            assert_eq!(
                buffer.text(&buffer.start_iter(), &buffer.end_iter(), true),
                text
            );

            // Toggle whitespace
            toggle_whitespace_visible(&view);

            // Selection still present
            let (sel_start3, sel_end3) = buffer.selection_bounds().unwrap();
            assert_eq!(sel_start.offset(), sel_start3.offset());
            assert_eq!(sel_end.offset(), sel_end3.offset());

            // Dirty flag preserved
            assert!(
                buffer.is_modified(),
                "dirty flag was lost after whitespace toggle"
            );
        });
    }

    /// Editing after toggling markers should still produce valid undo steps.
    #[test]
    fn t029_undo_still_works_after_marker_toggle() {
        gtk_thread::run(|| {
            let (buffer, view) = make_editor();
            buffer.set_text("start");
            buffer.set_modified(false);

            // Toggle markers
            toggle_bracket_matching(&buffer);
            toggle_whitespace_visible(&view);

            // Make an edit
            buffer.begin_user_action();
            let mut iter = buffer.iter_at_offset(0);
            buffer.insert(&mut iter, "prefix_");
            buffer.end_user_action();

            assert_eq!(
                buffer.text(&buffer.start_iter(), &buffer.end_iter(), true),
                "prefix_start"
            );

            // Undo should revert the edit only
            buffer.undo();
            assert_eq!(
                buffer.text(&buffer.start_iter(), &buffer.end_iter(), true),
                "start"
            );

            // Markers state should still be accessible
            assert!(bracket_matching_enabled(&buffer));
            assert!(whitespace_visible(&view));
        });
    }
}
