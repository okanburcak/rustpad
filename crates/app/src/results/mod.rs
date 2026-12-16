//! Search results panel (T041).
//!
//! `model` holds the GTK-independent state: bounded batches per run, grouping
//! by document ID or full path, disambiguated labels for repeated basenames,
//! progress, cancellation and stale/missing detection on activation.
//! `panel` is the GTK view, driven on the GTK thread, with an injectable
//! `ResultActivator` so it can be tested with fakes until T049 hooks it up.

pub mod model;
pub mod panel;

pub use model::{
    file_labels, jump, sanitize_preview, verify, Activated, ActivationError, BatchError,
    BatchOutcome, Group, GroupKey, LiveTarget, Progress, ResultActivator, ResultRow, ResultsModel,
    RowId, RowState, RunId, RunState, StaleReason, MAX_BATCH, MAX_RESULTS, PREVIEW_CHARS,
};
pub use panel::ResultsPanel;
