# RustPad v0.2 development

The editor already has one GtkSourceBuffer and one native undo history per
document. Connect features to that live buffer through the existing shell,
action registry and SourceEngine. Preserve v0.1 behavior and tests.

Represent text ranges as zero-based half-open UTF-8 byte ranges at scalar
boundaries. Use the existing revision checks and apply a compound edit as a
single undo step. Keep folds, markers and bookmarks in view or document
metadata. Do not write those effects into the file. A buffer change caused by
native typing, undo, or redo must leave feature state coherent.

The coordinator registered the feature modules and these test roots before
dispatch. Put each ticket's live code and focused tests in its ownership
paths. Later wiring tickets connect the components to the actual window.
Use the workspace's Gtk 4.8 and GtkSourceView 5.6 API floor. Run GTK tests on
the existing gtk_thread helper. Keep Rust tests enabled and give each
ticket a test name beginning with its lowercase ID and an underscore.

T036 joins T032 and T033's range interfaces, wires both into the live window,
and documents search input fixtures and headless limitations. Add the
t036_rectangular_edit_undo, t036_multiple_caret_undo, and
t036_line_move_undo tests to tests/releases/v02/mod.rs. Exercise the real
open RustPad window and its editing action entry points. Check each resulting
document and confirm that exactly one Undo restores it. Keep the existing
--self-test and X11 acceptance behavior available for the full release gate.
Do not claim physical desktop or native IME coverage from Xvfb.
