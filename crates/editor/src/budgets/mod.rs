//! Rendering budgets for large files and pathological long lines (T081).
//!
//! Expensive GtkSourceView features are gated independently by two configurable
//! thresholds: total document size and longest-line size (in bytes).
//!
//! * **Syntax highlighting** – disabled on the buffer while over budget so the
//!   highlighter never walks a huge file or one multi-megabyte line.
//! * **Folding** – an attached [`FoldManager`] is disabled while over budget;
//!   fold computation and the fold gutter stay idle and no marks are created.
//! * **Word wrap** – forcing `WrapMode::None` on the view prevents GTK from
//!   laying out and wrapping a pathological line.
//! * **Match overlays** – existing `rustpad-search-match` tags are removed
//!   while over budget so painting thousands of ranges cannot freeze the UI.
//!   Callers that run search on large documents should also check
//!   [`RenderBudgetController::allows`] before applying overlays.
//!
//! The module has a pure, headless layer ([`RenderLimits`], [`DocumentMetrics`],
//! [`BudgetEvaluation`]) and a live GTK controller ([`RenderBudgetController`]).
//! Ordinary files are well below the defaults and keep all features enabled.
//! When a document crosses a threshold the controller records exactly which
//! features are paused and why; [`BudgetEvaluation::paused_summary`] and
//! [`RenderBudgetController::status_text`] provide human-readable text for the
//! UI. A deliberate per-feature override ([`FeatureOverride::ForceOn`] or
//! [`FeatureOverride::ForceOff`]) is available for users who still want a
//! feature on a large document. Returning to a small JSON/XML document
//! automatically clears the budget pause and restores highlighting.
//!
//! The controller reacts to `changed`, `notify::highlight-syntax` and
//! `notify::wrap-mode`, so normal `EditorEngine::load`, native typing, undo and
//! the existing View-menu toggles all flow through the same state. All GTK
//! objects stay on the main thread (use [`crate::gtk_thread::run`] in tests).

use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::Rc;

use gtk::glib;
use gtk::prelude::*;
use sourceview5::prelude::BufferExt;

use crate::folding::FoldManager;
use crate::search_marks::{LiveSearchMarks, MATCH_TAG_NAME};

// ---------------------------------------------------------------------------
// Default thresholds
// ---------------------------------------------------------------------------

/// Default maximum document size for syntax highlighting (512 KiB).
pub const DEFAULT_SYNTAX_MAX_BYTES: usize = 512 * 1024;
/// Default maximum line length for syntax highlighting (16 KiB).
pub const DEFAULT_SYNTAX_MAX_LINE_BYTES: usize = 16 * 1024;
/// Default maximum document size for folding (2 MiB).
pub const DEFAULT_FOLDING_MAX_BYTES: usize = 2 * 1024 * 1024;
/// Default maximum line length for folding (8 KiB).
pub const DEFAULT_FOLDING_MAX_LINE_BYTES: usize = 8 * 1024;
/// Default maximum document size for word wrap (2 MiB).
pub const DEFAULT_WRAPPING_MAX_BYTES: usize = 2 * 1024 * 1024;
/// Default maximum line length for word wrap (16 KiB).
pub const DEFAULT_WRAPPING_MAX_LINE_BYTES: usize = 16 * 1024;
/// Default maximum document size for search match overlays (1 MiB).
pub const DEFAULT_MATCH_MAX_BYTES: usize = 1024 * 1024;
/// Default maximum line length for search match overlays (16 KiB).
pub const DEFAULT_MATCH_MAX_LINE_BYTES: usize = 16 * 1024;

// ---------------------------------------------------------------------------
// Features
// ---------------------------------------------------------------------------

/// An expensive rendering feature governed by the budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RenderFeature {
    /// GtkSourceView syntax highlighting.
    Syntax,
    /// Brace/indent code folding and its gutter.
    Folding,
    /// GtkTextView word wrap.
    Wrapping,
    /// Search match highlight overlays.
    MatchOverlays,
}

impl RenderFeature {
    /// All features in stable display order.
    pub const ALL: [RenderFeature; 4] = [
        RenderFeature::Syntax,
        RenderFeature::Folding,
        RenderFeature::Wrapping,
        RenderFeature::MatchOverlays,
    ];

    /// Human-readable label used in paused-feature notices.
    pub fn label(self) -> &'static str {
        match self {
            RenderFeature::Syntax => "syntax highlighting",
            RenderFeature::Folding => "folding",
            RenderFeature::Wrapping => "word wrap",
            RenderFeature::MatchOverlays => "match overlays",
        }
    }

    /// Short stable identifier for configuration and status payloads.
    pub fn key(self) -> &'static str {
        match self {
            RenderFeature::Syntax => "syntax",
            RenderFeature::Folding => "folding",
            RenderFeature::Wrapping => "wrapping",
            RenderFeature::MatchOverlays => "match-overlays",
        }
    }
}

impl fmt::Display for RenderFeature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Deliberate user override for one feature.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FeatureOverride {
    /// Apply the size/long-line budgets automatically (default).
    #[default]
    Auto,
    /// Keep the feature enabled even when the budget says it should pause.
    ForceOn,
    /// Keep the feature disabled even when the document is small enough.
    ForceOff,
}

impl FeatureOverride {
    pub fn label(self) -> &'static str {
        match self {
            FeatureOverride::Auto => "automatic",
            FeatureOverride::ForceOn => "forced on",
            FeatureOverride::ForceOff => "forced off",
        }
    }
}

impl fmt::Display for FeatureOverride {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

// ---------------------------------------------------------------------------
// Limits and overrides
// ---------------------------------------------------------------------------

/// Size and long-line limits for one feature. A document is over budget when
/// `total_bytes > max_bytes` or `longest_line_bytes > max_line_bytes`.
/// Equality is allowed, so the threshold itself is an inclusive budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FeatureLimits {
    pub max_bytes: usize,
    pub max_line_bytes: usize,
}

impl FeatureLimits {
    pub const fn new(max_bytes: usize, max_line_bytes: usize) -> Self {
        Self {
            max_bytes,
            max_line_bytes,
        }
    }

    /// True when `metrics` exceeds either of these limits.
    pub fn exceeded_by(&self, metrics: DocumentMetrics) -> bool {
        metrics.total_bytes > self.max_bytes
            || (metrics.complete && metrics.longest_line_bytes > self.max_line_bytes)
    }
}

impl Default for FeatureLimits {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_SYNTAX_MAX_BYTES,
            max_line_bytes: DEFAULT_SYNTAX_MAX_LINE_BYTES,
        }
    }
}

/// Configurable budget thresholds for all rendering features.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RenderLimits {
    pub syntax: FeatureLimits,
    pub folding: FeatureLimits,
    pub wrapping: FeatureLimits,
    pub match_overlays: FeatureLimits,
}

impl Default for RenderLimits {
    fn default() -> Self {
        Self {
            syntax: FeatureLimits::new(DEFAULT_SYNTAX_MAX_BYTES, DEFAULT_SYNTAX_MAX_LINE_BYTES),
            folding: FeatureLimits::new(DEFAULT_FOLDING_MAX_BYTES, DEFAULT_FOLDING_MAX_LINE_BYTES),
            wrapping: FeatureLimits::new(
                DEFAULT_WRAPPING_MAX_BYTES,
                DEFAULT_WRAPPING_MAX_LINE_BYTES,
            ),
            match_overlays: FeatureLimits::new(
                DEFAULT_MATCH_MAX_BYTES,
                DEFAULT_MATCH_MAX_LINE_BYTES,
            ),
        }
    }
}

impl RenderLimits {
    /// Limits for one feature.
    pub fn for_feature(&self, feature: RenderFeature) -> FeatureLimits {
        match feature {
            RenderFeature::Syntax => self.syntax,
            RenderFeature::Folding => self.folding,
            RenderFeature::Wrapping => self.wrapping,
            RenderFeature::MatchOverlays => self.match_overlays,
        }
    }

    /// Mutable limits for one feature.
    pub fn for_feature_mut(&mut self, feature: RenderFeature) -> &mut FeatureLimits {
        match feature {
            RenderFeature::Syntax => &mut self.syntax,
            RenderFeature::Folding => &mut self.folding,
            RenderFeature::Wrapping => &mut self.wrapping,
            RenderFeature::MatchOverlays => &mut self.match_overlays,
        }
    }

    pub fn set_feature(&mut self, feature: RenderFeature, limits: FeatureLimits) {
        *self.for_feature_mut(feature) = limits;
    }

    pub fn with_feature(mut self, feature: RenderFeature, limits: FeatureLimits) -> Self {
        self.set_feature(feature, limits);
        self
    }

    /// Largest size threshold across all features.
    pub fn max_bytes_limit(&self) -> usize {
        RenderFeature::ALL
            .iter()
            .map(|feature| self.for_feature(*feature).max_bytes)
            .max()
            .unwrap_or(0)
    }

    /// Evaluate `text` with automatic (no override) feature state.
    pub fn evaluate(&self, text: &str) -> BudgetEvaluation {
        self.evaluate_with_overrides(text, &BudgetOverrides::default())
    }

    /// Evaluate `text` applying explicit per-feature overrides.
    pub fn evaluate_with_overrides(
        &self,
        text: &str,
        overrides: &BudgetOverrides,
    ) -> BudgetEvaluation {
        self.evaluate_metrics(measure_text(text), overrides)
    }

    /// Evaluate already-measured document metrics.
    pub fn evaluate_metrics(
        &self,
        metrics: DocumentMetrics,
        overrides: &BudgetOverrides,
    ) -> BudgetEvaluation {
        let decisions = RenderFeature::ALL.map(|feature| {
            let limits = self.for_feature(feature);
            let size_exceeded = metrics.total_bytes > limits.max_bytes;
            let line_exceeded =
                metrics.complete && metrics.longest_line_bytes > limits.max_line_bytes;
            let limited_by_budget = size_exceeded || line_exceeded;
            let reason = match (size_exceeded, line_exceeded) {
                (false, false) => None,
                (true, false) => Some(PauseReason::Size {
                    bytes: metrics.total_bytes,
                    limit: limits.max_bytes,
                }),
                (false, true) => Some(PauseReason::LongLine {
                    bytes: metrics.longest_line_bytes,
                    limit: limits.max_line_bytes,
                }),
                (true, true) => Some(PauseReason::SizeAndLongLine {
                    bytes: metrics.total_bytes,
                    size_limit: limits.max_bytes,
                    line_bytes: metrics.longest_line_bytes,
                    line_limit: limits.max_line_bytes,
                }),
            };
            let override_state = overrides.get(feature);
            let enabled = match override_state {
                FeatureOverride::Auto => !limited_by_budget,
                FeatureOverride::ForceOn => true,
                FeatureOverride::ForceOff => false,
            };
            FeatureDecision {
                feature,
                limits,
                limited_by_budget,
                reason,
                override_state,
                enabled,
            }
        });
        BudgetEvaluation {
            metrics,
            limits: *self,
            decisions,
        }
    }
}

/// Per-feature deliberate overrides. Defaults to [`FeatureOverride::Auto`] for
/// every feature.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BudgetOverrides {
    pub syntax: FeatureOverride,
    pub folding: FeatureOverride,
    pub wrapping: FeatureOverride,
    pub match_overlays: FeatureOverride,
}

impl BudgetOverrides {
    pub fn get(&self, feature: RenderFeature) -> FeatureOverride {
        match feature {
            RenderFeature::Syntax => self.syntax,
            RenderFeature::Folding => self.folding,
            RenderFeature::Wrapping => self.wrapping,
            RenderFeature::MatchOverlays => self.match_overlays,
        }
    }

    pub fn set(&mut self, feature: RenderFeature, state: FeatureOverride) {
        match feature {
            RenderFeature::Syntax => self.syntax = state,
            RenderFeature::Folding => self.folding = state,
            RenderFeature::Wrapping => self.wrapping = state,
            RenderFeature::MatchOverlays => self.match_overlays = state,
        }
    }

    pub fn with(mut self, feature: RenderFeature, state: FeatureOverride) -> Self {
        self.set(feature, state);
        self
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

// ---------------------------------------------------------------------------
// Document measurement and evaluation
// ---------------------------------------------------------------------------

/// Measured size of one document snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DocumentMetrics {
    /// Total UTF-8 byte length. When `complete` is false this is only a lower
    /// bound (for example `GtkTextBuffer::char_count` on a huge multibyte
    /// document) used to avoid copying an enormous buffer just to measure it.
    pub total_bytes: usize,
    /// Length in bytes of the longest line, excluding `\n`. Zero when the
    /// measurement was skipped (`complete == false`).
    pub longest_line_bytes: usize,
    /// Number of logical lines (`\n` separators plus one). Zero when skipped.
    pub line_count: usize,
    /// False when the live controller short-circuited measurement because the
    /// document already exceeds every feature's byte limit.
    pub complete: bool,
}

impl DocumentMetrics {
    /// Measure a text snapshot exactly.
    pub fn measure(text: &str) -> Self {
        measure_text(text)
    }
}

/// Measure total bytes, longest line (excluding `\n`) and logical line count.
pub fn measure_text(text: &str) -> DocumentMetrics {
    let bytes = text.as_bytes();
    let mut current_line = 0usize;
    let mut longest_line = 0usize;
    let mut line_count = 1usize;
    for &byte in bytes {
        if byte == b'\n' {
            longest_line = longest_line.max(current_line);
            current_line = 0;
            line_count += 1;
        } else {
            current_line += 1;
        }
    }
    longest_line = longest_line.max(current_line);
    DocumentMetrics {
        total_bytes: bytes.len(),
        longest_line_bytes: longest_line,
        line_count,
        complete: true,
    }
}

/// why a feature is paused by the budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PauseReason {
    Size {
        bytes: usize,
        limit: usize,
    },
    LongLine {
        bytes: usize,
        limit: usize,
    },
    SizeAndLongLine {
        bytes: usize,
        size_limit: usize,
        line_bytes: usize,
        line_limit: usize,
    },
}

impl PauseReason {
    /// Compact human-readable explanation for status messages.
    pub fn summary(self) -> String {
        match self {
            PauseReason::Size { bytes, limit } => {
                format!("file is {bytes} bytes (limit {limit} bytes)")
            }
            PauseReason::LongLine { bytes, limit } => {
                format!("longest line is {bytes} bytes (limit {limit} bytes)")
            }
            PauseReason::SizeAndLongLine {
                bytes,
                size_limit,
                line_bytes,
                line_limit,
            } => format!(
                "file is {bytes} bytes (limit {size_limit} bytes) and longest line is \
                 {line_bytes} bytes (limit {line_limit} bytes)"
            ),
        }
    }
}

impl fmt::Display for PauseReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.summary())
    }
}

/// Budget decision for one feature.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FeatureDecision {
    pub feature: RenderFeature,
    pub limits: FeatureLimits,
    /// True when the document exceeds this feature's size or long-line limit.
    pub limited_by_budget: bool,
    /// Why the feature was limited, if it was.
    pub reason: Option<PauseReason>,
    pub override_state: FeatureOverride,
    /// Whether the budget/override permits the feature to be used. The live
    /// controller additionally ANDs this with whether the user requested the
    /// feature to be on (see [`RenderBudgetController::is_active`]).
    pub enabled: bool,
}

impl FeatureDecision {
    /// True when the feature is automatically paused by the budget (no
    /// deliberate override is active).
    pub fn is_paused(&self) -> bool {
        self.limited_by_budget && self.override_state == FeatureOverride::Auto
    }

    /// True when a deliberate override is active for this feature.
    pub fn is_overridden(&self) -> bool {
        self.override_state != FeatureOverride::Auto
    }
}

/// Full budget evaluation for one document snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BudgetEvaluation {
    pub metrics: DocumentMetrics,
    pub limits: RenderLimits,
    /// Decisions in [`RenderFeature::ALL`] order.
    pub decisions: [FeatureDecision; RenderFeature::ALL.len()],
}

impl BudgetEvaluation {
    /// Decision for one feature.
    pub fn decision(&self, feature: RenderFeature) -> &FeatureDecision {
        self.decisions
            .iter()
            .find(|decision| decision.feature == feature)
            .expect("every RenderFeature has a decision")
    }

    pub fn is_limited(&self, feature: RenderFeature) -> bool {
        self.decision(feature).limited_by_budget
    }

    /// True when the feature is paused automatically (limited and in Auto
    /// override mode).
    pub fn is_paused(&self, feature: RenderFeature) -> bool {
        self.decision(feature).is_paused()
    }

    /// Whether the budget/override permits this feature.
    pub fn is_enabled(&self, feature: RenderFeature) -> bool {
        self.decision(feature).enabled
    }

    /// Features paused automatically by the budget, in stable order.
    pub fn paused_features(&self) -> Vec<RenderFeature> {
        RenderFeature::ALL
            .into_iter()
            .filter(|feature| self.is_paused(*feature))
            .collect()
    }

    /// Features whose configured limits were exceeded, regardless of override.
    pub fn limited_features(&self) -> Vec<RenderFeature> {
        RenderFeature::ALL
            .into_iter()
            .filter(|feature| self.is_limited(*feature))
            .collect()
    }

    /// Features deliberately forced on while their limits are exceeded.
    pub fn forced_on_features(&self) -> Vec<RenderFeature> {
        RenderFeature::ALL
            .into_iter()
            .filter(|feature| {
                let decision = self.decision(*feature);
                decision.limited_by_budget && decision.override_state == FeatureOverride::ForceOn
            })
            .collect()
    }

    /// Human-readable summary naming every paused feature and its reason.
    /// Returns `"All rendering features enabled"` when nothing is paused.
    pub fn paused_summary(&self) -> String {
        let paused = self.paused_features();
        if paused.is_empty() {
            let forced = self.forced_on_features();
            if forced.is_empty() {
                return "All rendering features enabled".to_owned();
            }
            let labels = forced
                .iter()
                .map(|feature| feature.label())
                .collect::<Vec<_>>()
                .join(", ");
            return format!("All rendering features enabled (forced despite limits: {labels})");
        }
        let details = paused
            .iter()
            .map(|feature| {
                let decision = self.decision(*feature);
                match decision.reason {
                    Some(reason) => format!("{} ({reason})", feature.label()),
                    None => feature.label().to_owned(),
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        format!("Paused for large file: {details}. Override available.")
    }

    /// Alias for [`Self::paused_summary`] intended for status-bar labels.
    pub fn status_text(&self) -> String {
        self.paused_summary()
    }
}

/// Measure the live buffer cheaply. If the character count already exceeds
/// the largest configured byte limit we avoid copying the buffer: UTF-8 bytes
/// are at least the character count, so every feature is size-limited anyway.
/// Otherwise the bounded buffer text is measured exactly (at most four times
/// the largest configured byte limit in the worst multibyte case).
fn measure_buffer(buffer: &sourceview5::Buffer, limits: &RenderLimits) -> DocumentMetrics {
    let char_count = usize::try_from(buffer.char_count()).unwrap_or(0);
    let max_bytes = limits.max_bytes_limit();
    // UTF-8 bytes >= chars, so char_count > max_bytes guarantees the byte
    // length is over every configured limit without copying the buffer.
    if char_count > max_bytes {
        return DocumentMetrics {
            total_bytes: char_count,
            longest_line_bytes: 0,
            line_count: 0,
            complete: false,
        };
    }
    let text = buffer.text(&buffer.start_iter(), &buffer.end_iter(), true);
    measure_text(text.as_str())
}

// ---------------------------------------------------------------------------
// Live GTK controller
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct RequestedState {
    syntax: bool,
    folding: bool,
    wrapping: bool,
    match_overlays: bool,
}

struct BudgetInner {
    buffer: sourceview5::Buffer,
    view: sourceview5::View,
    limits: RefCell<RenderLimits>,
    overrides: RefCell<BudgetOverrides>,
    requested: RefCell<RequestedState>,
    evaluation: RefCell<BudgetEvaluation>,
    applying: Cell<bool>,
    /// Shared with the match-overlay idle cleanup.
    match_suppressed: Rc<Cell<bool>>,
    match_cleanup_pending: Rc<Cell<bool>>,
    fold_manager: RefCell<Option<Rc<RefCell<FoldManager>>>>,
    search_marks: RefCell<Option<Rc<LiveSearchMarks>>>,
    /// Kept separate so `track_search_marks` can reconnect it after the
    /// search controller's own `changed` handler and suppress overlays
    /// synchronously on the same change.
    changed_handler: RefCell<Option<glib::SignalHandlerId>>,
    buffer_handlers: RefCell<Vec<glib::SignalHandlerId>>,
    view_handlers: RefCell<Vec<glib::SignalHandlerId>>,
}

fn connect_changed(inner: &Rc<BudgetInner>) -> glib::SignalHandlerId {
    let weak = Rc::downgrade(inner);
    inner.buffer.connect_changed(move |_| {
        if let Some(inner) = weak.upgrade() {
            inner.refresh();
        }
    })
}

impl BudgetInner {
    /// Recompute budgets from the live buffer and apply the resulting state.
    /// Never copies a buffer larger than every configured size limit.
    fn refresh(&self) {
        let limits = *self.limits.borrow();
        let overrides = *self.overrides.borrow();
        let metrics = measure_buffer(&self.buffer, &limits);
        let evaluation = limits.evaluate_metrics(metrics, &overrides);
        *self.evaluation.borrow_mut() = evaluation.clone();
        self.apply(&evaluation);
    }

    fn apply(&self, evaluation: &BudgetEvaluation) {
        let requested = *self.requested.borrow();

        // Syntax highlighting: only change the property when needed and keep
        // the modified flag stable (visual-only change).
        let syntax_on = requested.syntax && evaluation.is_enabled(RenderFeature::Syntax);
        let syntax_current: bool = self.buffer.property("highlight-syntax");
        if syntax_current != syntax_on {
            let was_modified = self.buffer.is_modified();
            self.applying.set(true);
            self.buffer.set_highlight_syntax(syntax_on);
            self.applying.set(false);
            if self.buffer.is_modified() != was_modified {
                self.buffer.set_modified(was_modified);
            }
        }

        // Word wrap: suppress while over budget, restore the user's requested
        // wrap mode when the document fits again.
        let wrap_on = requested.wrapping && evaluation.is_enabled(RenderFeature::Wrapping);
        let wrap_mode = if wrap_on {
            gtk::WrapMode::WordChar
        } else {
            gtk::WrapMode::None
        };
        if self.view.wrap_mode() != wrap_mode {
            let was_modified = self.buffer.is_modified();
            self.applying.set(true);
            self.view.set_wrap_mode(wrap_mode);
            self.applying.set(false);
            if self.buffer.is_modified() != was_modified {
                self.buffer.set_modified(was_modified);
            }
        }

        // Folding: disable the attached manager so it neither computes regions
        // nor draws a gutter while over budget.
        let folding_on = requested.folding && evaluation.is_enabled(RenderFeature::Folding);
        let manager = self.fold_manager.borrow().as_ref().cloned();
        if let Some(manager) = manager {
            if let Ok(mut manager) = manager.try_borrow_mut() {
                if manager.enabled() != folding_on {
                    manager.set_enabled(folding_on);
                }
            }
        }

        // Search overlays: hide all match tags while paused; re-apply the
        // tracked query when the document fits again.
        let overlays_on =
            requested.match_overlays && evaluation.is_enabled(RenderFeature::MatchOverlays);
        if !overlays_on {
            self.match_suppressed.set(true);
            remove_match_tag(&self.buffer);
            if self.search_marks.borrow().is_some() {
                self.schedule_match_cleanup();
            }
        } else if self.match_suppressed.replace(false) {
            let marks = self.search_marks.borrow().as_ref().cloned();
            if let Some(marks) = marks {
                marks.mark_all();
            }
        }
    }

    /// Remove the search overlay tag once more after the current signal
    /// emission finishes, in case a `LiveSearchMarks` handler connected after
    /// this controller re-applied tags on the same change.
    fn schedule_match_cleanup(&self) {
        if self.match_cleanup_pending.replace(true) {
            return;
        }
        let buffer = self.buffer.clone();
        let suppressed = Rc::clone(&self.match_suppressed);
        let pending = Rc::clone(&self.match_cleanup_pending);
        glib::idle_add_local_once(move || {
            pending.set(false);
            if suppressed.get() {
                remove_match_tag(&buffer);
            }
        });
    }
}

impl Drop for BudgetInner {
    fn drop(&mut self) {
        if let Some(handler) = self.changed_handler.borrow_mut().take() {
            self.buffer.disconnect(handler);
        }
        let buffer_handlers = std::mem::take(&mut *self.buffer_handlers.borrow_mut());
        for handler in buffer_handlers {
            self.buffer.disconnect(handler);
        }
        let view_handlers = std::mem::take(&mut *self.view_handlers.borrow_mut());
        for handler in view_handlers {
            self.view.disconnect(handler);
        }

        // Restore the user's requested state only for features that are not
        // currently over budget. Re-enabling a huge file's highlighter or wrap
        // at teardown would defeat the budget just as the tab closes.
        let evaluation = self.evaluation.borrow().clone();
        let requested = *self.requested.borrow();
        self.applying.set(true);
        if !evaluation.is_limited(RenderFeature::Syntax) {
            let current: bool = self.buffer.property("highlight-syntax");
            if current != requested.syntax {
                self.buffer.set_highlight_syntax(requested.syntax);
            }
        }
        if !evaluation.is_limited(RenderFeature::Wrapping) {
            let mode = if requested.wrapping {
                gtk::WrapMode::WordChar
            } else {
                gtk::WrapMode::None
            };
            if self.view.wrap_mode() != mode {
                self.view.set_wrap_mode(mode);
            }
        }
        let manager = self.fold_manager.borrow().as_ref().cloned();
        if let Some(manager) = manager {
            if !evaluation.is_limited(RenderFeature::Folding) {
                if let Ok(mut manager) = manager.try_borrow_mut() {
                    if manager.enabled() != requested.folding {
                        manager.set_enabled(requested.folding);
                    }
                }
            }
        }
        if !evaluation.is_limited(RenderFeature::MatchOverlays) && self.match_suppressed.get() {
            let marks = self.search_marks.borrow().as_ref().cloned();
            if let Some(marks) = marks {
                marks.mark_all();
            }
        }
        self.applying.set(false);
    }
}

/// Live rendering-budget controller for one editor buffer/view pair.
///
/// Keep the returned handle alive for as long as the tab is open (or store it
/// in the tab's view metadata map); dropping it disconnects the signal
/// handlers and restores the requested state for features that are not over
/// budget.
#[derive(Clone)]
pub struct RenderBudgetController {
    inner: Rc<BudgetInner>,
}

/// Convenience alias for callers that name the per-tab manager generically.
pub type BudgetController = RenderBudgetController;

impl RenderBudgetController {
    /// Attach to a buffer/view with default thresholds and automatic overrides.
    pub fn attach(buffer: &sourceview5::Buffer, view: &sourceview5::View) -> Self {
        Self::attach_with_options(
            buffer,
            view,
            RenderLimits::default(),
            BudgetOverrides::default(),
        )
    }

    /// Attach with explicit configurable thresholds and overrides. Must be
    /// called on the GTK main thread.
    pub fn attach_with_options(
        buffer: &sourceview5::Buffer,
        view: &sourceview5::View,
        limits: RenderLimits,
        overrides: BudgetOverrides,
    ) -> Self {
        let requested = RequestedState {
            syntax: buffer.property::<bool>("highlight-syntax"),
            folding: true,
            wrapping: view.wrap_mode() != gtk::WrapMode::None,
            match_overlays: true,
        };
        let evaluation = limits.evaluate_metrics(measure_buffer(buffer, &limits), &overrides);
        let inner = Rc::new(BudgetInner {
            buffer: buffer.clone(),
            view: view.clone(),
            limits: RefCell::new(limits),
            overrides: RefCell::new(overrides),
            requested: RefCell::new(requested),
            evaluation: RefCell::new(evaluation),
            applying: Cell::new(false),
            match_suppressed: Rc::new(Cell::new(false)),
            match_cleanup_pending: Rc::new(Cell::new(false)),
            fold_manager: RefCell::new(None),
            search_marks: RefCell::new(None),
            changed_handler: RefCell::new(None),
            buffer_handlers: RefCell::new(Vec::new()),
            view_handlers: RefCell::new(Vec::new()),
        });

        // Re-evaluate whenever the buffer content changes (load, typing, undo,
        // redo, paste). Attach leaves small files untouched except for the
        // local evaluation snapshot.
        let changed = connect_changed(&inner);

        // Track external user changes to syntax highlighting so a paused
        // document cannot permanently lose the user's preference, and so a
        // deliberate user toggle on a small file is preserved across reloads.
        let weak = Rc::downgrade(&inner);
        let syntax_notify =
            buffer.connect_notify_local(Some("highlight-syntax"), move |buffer, _| {
                if let Some(inner) = weak.upgrade() {
                    if inner.applying.get() {
                        return;
                    }
                    inner.requested.borrow_mut().syntax =
                        buffer.property::<bool>("highlight-syntax");
                    inner.refresh();
                }
            });

        // Track View > Word Wrap changes (display::toggle_wrap) the same way.
        let weak = Rc::downgrade(&inner);
        let wrap_notify = view.connect_notify_local(Some("wrap-mode"), move |view, _| {
            if let Some(inner) = weak.upgrade() {
                if inner.applying.get() {
                    return;
                }
                inner.requested.borrow_mut().wrapping = view.wrap_mode() != gtk::WrapMode::None;
                inner.refresh();
            }
        });

        *inner.changed_handler.borrow_mut() = Some(changed);
        inner.buffer_handlers.borrow_mut().push(syntax_notify);
        inner.view_handlers.borrow_mut().push(wrap_notify);
        inner.refresh();
        Self { inner }
    }

    /// Attach to a live [`crate::SourceEngine`] with default thresholds.
    pub fn attach_to_engine(engine: &crate::SourceEngine) -> Self {
        Self::attach(engine.buffer(), engine.view())
    }

    /// Attach to a live [`crate::SourceEngine`] with explicit thresholds.
    pub fn attach_to_engine_with_limits(
        engine: &crate::SourceEngine,
        limits: RenderLimits,
    ) -> Self {
        Self::attach_with_options(
            engine.buffer(),
            engine.view(),
            limits,
            BudgetOverrides::default(),
        )
    }

    /// Current configured thresholds.
    pub fn limits(&self) -> RenderLimits {
        *self.inner.limits.borrow()
    }

    /// Replace the thresholds and immediately re-evaluate the live buffer.
    pub fn set_limits(&self, limits: RenderLimits) {
        *self.inner.limits.borrow_mut() = limits;
        self.inner.refresh();
    }

    /// Current per-feature overrides.
    pub fn overrides(&self) -> BudgetOverrides {
        *self.inner.overrides.borrow()
    }

    /// Deliberately override one feature (`Auto`, `ForceOn` or `ForceOff`) and
    /// re-apply immediately.
    pub fn set_override(&self, feature: RenderFeature, state: FeatureOverride) {
        self.inner.overrides.borrow_mut().set(feature, state);
        self.inner.refresh();
    }

    /// Override for one feature.
    pub fn override_for(&self, feature: RenderFeature) -> FeatureOverride {
        self.inner.overrides.borrow().get(feature)
    }

    /// Return every feature to automatic budget handling.
    pub fn clear_overrides(&self) {
        self.inner.overrides.borrow_mut().clear();
        self.inner.refresh();
    }

    /// Convenience: deliberately force a paused feature on despite the budget.
    pub fn force_on(&self, feature: RenderFeature) {
        self.set_override(feature, FeatureOverride::ForceOn);
    }

    /// Convenience: return a feature to automatic budget handling.
    pub fn use_auto(&self, feature: RenderFeature) {
        self.set_override(feature, FeatureOverride::Auto);
    }

    /// Current budget evaluation (including metrics, reasons and overrides).
    pub fn evaluation(&self) -> BudgetEvaluation {
        self.inner.evaluation.borrow().clone()
    }

    /// Whether the budget/override permits `feature` on the current content.
    /// For a paused feature in automatic mode this is false; a caller that is
    /// about to start expensive work (for example search overlays) should
    /// check this and show [`Self::status_text`] instead.
    pub fn allows(&self, feature: RenderFeature) -> bool {
        self.inner.evaluation.borrow().is_enabled(feature)
    }

    /// True when the budget automatically pauses `feature` (override `Auto`).
    pub fn is_paused(&self, feature: RenderFeature) -> bool {
        self.inner.evaluation.borrow().is_paused(feature)
    }

    /// Whether the user currently wants `feature` enabled (independent of the
    /// budget). For syntax and wrapping this tracks the live GTK properties;
    /// folding and match overlays default to true and can be changed with
    /// [`Self::set_feature_requested`].
    pub fn feature_requested(&self, feature: RenderFeature) -> bool {
        let requested = *self.inner.requested.borrow();
        match feature {
            RenderFeature::Syntax => requested.syntax,
            RenderFeature::Folding => requested.folding,
            RenderFeature::Wrapping => requested.wrapping,
            RenderFeature::MatchOverlays => requested.match_overlays,
        }
    }

    /// Change the user's requested state for a feature and re-apply. This is
    /// the programmatic equivalent of the View menu toggles and also covers
    /// folding and search overlays, which have no native buffer property.
    pub fn set_feature_requested(&self, feature: RenderFeature, enabled: bool) {
        {
            let mut requested = self.inner.requested.borrow_mut();
            match feature {
                RenderFeature::Syntax => requested.syntax = enabled,
                RenderFeature::Folding => requested.folding = enabled,
                RenderFeature::Wrapping => requested.wrapping = enabled,
                RenderFeature::MatchOverlays => requested.match_overlays = enabled,
            }
        }
        self.inner.refresh();
    }

    /// True when both the budget/override and the user request allow the
    /// feature to be active right now.
    pub fn is_active(&self, feature: RenderFeature) -> bool {
        self.feature_requested(feature) && self.allows(feature)
    }

    /// Recompute immediately (normally automatic through GTK signals).
    pub fn refresh(&self) {
        self.inner.refresh();
    }

    /// Features currently paused automatically, in stable order.
    pub fn paused_features(&self) -> Vec<RenderFeature> {
        self.inner.evaluation.borrow().paused_features()
    }

    /// Human-readable status naming the paused features and reasons.
    pub fn status_text(&self) -> String {
        self.inner.evaluation.borrow().paused_summary()
    }

    /// Attach a live [`FoldManager`] so folding is paused and restored with
    /// the other features. May be called after `attach`.
    pub fn set_fold_manager(&self, manager: Option<Rc<RefCell<FoldManager>>>) {
        *self.inner.fold_manager.borrow_mut() = manager;
        self.inner.refresh();
    }

    /// Convenience constructor for a tab that already owns a fold manager.
    pub fn attach_engine_with_fold_manager(
        engine: &crate::SourceEngine,
        manager: Rc<RefCell<FoldManager>>,
    ) -> Self {
        let controller = Self::attach_to_engine(engine);
        controller.set_fold_manager(Some(manager));
        controller
    }

    /// Track a live [`LiveSearchMarks`] controller. While match overlays are
    /// paused its tag is removed from the buffer; when the document fits again
    /// the active query is re-applied with `mark_all`. The query and search
    /// bookmarks are preserved while paused.
    ///
    /// Callers that start a new search should still check
    /// [`Self::allows`] for [`RenderFeature::MatchOverlays`] — and explain the
    /// paused reason in the UI — before running an unbounded match computation.
    ///
    /// Call this after attaching the `LiveSearchMarks` controller so budget
    /// suppression runs after the search controller's own `changed` handler.
    pub fn track_search_marks(&self, marks: Rc<LiveSearchMarks>) {
        *self.inner.search_marks.borrow_mut() = Some(marks);
        if let Some(handler) = self.inner.changed_handler.borrow_mut().take() {
            self.inner.buffer.disconnect(handler);
        }
        *self.inner.changed_handler.borrow_mut() = Some(connect_changed(&self.inner));
        self.inner.refresh();
    }
}

fn remove_match_tag(buffer: &sourceview5::Buffer) {
    if let Some(tag) = buffer.tag_table().lookup(MATCH_TAG_NAME) {
        buffer.remove_tag(&tag, &buffer.start_iter(), &buffer.end_iter());
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display;
    use crate::folding::FoldManager;
    use crate::search_marks::LiveSearchMarks;
    use crate::{gtk_thread, EditorEngine, SourceEngine};
    use rustpad_contracts::Language;
    use rustpad_search::SearchQuery;

    fn literal_query(text: &str) -> SearchQuery {
        SearchQuery {
            text: text.into(),
            case_sensitive: true,
            whole_word: false,
            regex: false,
            multiline: false,
        }
    }

    /// Byte ranges covered by a tag in an ASCII-only test buffer.
    fn tagged_ranges(
        buffer: &sourceview5::Buffer,
        tag: &gtk::TextTag,
        text: &str,
    ) -> Vec<std::ops::Range<usize>> {
        let mut ranges = Vec::new();
        let mut start: Option<usize> = None;
        for (index, _) in text.char_indices() {
            let marked = buffer.iter_at_offset(index as i32).has_tag(tag);
            match (start, marked) {
                (None, true) => start = Some(index),
                (Some(begin), false) => {
                    ranges.push(begin..index);
                    start = None;
                }
                _ => {}
            }
        }
        if let Some(begin) = start {
            ranges.push(begin..text.len());
        }
        ranges
    }

    #[test]
    fn t081_default_limits_keep_ordinary_json_and_xml_highlighted() {
        gtk_thread::run(|| {
            let engine = SourceEngine::new();
            let controller = RenderBudgetController::attach_to_engine(&engine);

            // Ordinary JSON stays highlighted by default.
            assert!(engine.set_language(Some(Language::Json)));
            engine.load("{\n  \"greeting\": \"hello\",\n  \"items\": [1, 2, 3]\n}\n");
            assert!(controller.allows(RenderFeature::Syntax));
            assert!(!controller.is_paused(RenderFeature::Syntax));
            assert!(engine.buffer().property::<bool>("highlight-syntax"));
            assert_eq!(controller.status_text(), "All rendering features enabled");

            // Ordinary XML also stays highlighted.
            assert!(engine.set_language(Some(Language::Xml)));
            engine.load("<root>\n  <item id=\"1\">text</item>\n</root>\n");
            assert!(controller.allows(RenderFeature::Syntax));
            assert!(engine.buffer().property::<bool>("highlight-syntax"));
            assert!(controller.paused_features().is_empty());
        });
    }

    #[test]
    fn t081_pathological_long_line_pauses_rendering_without_freezing() {
        gtk_thread::run(|| {
            let engine = SourceEngine::new();
            assert!(engine.set_language(Some(Language::Json)));
            let fold = Rc::new(RefCell::new(FoldManager::new(engine.buffer())));
            let controller = RenderBudgetController::attach_to_engine(&engine);
            controller.set_fold_manager(Some(fold.clone()));
            controller.set_feature_requested(RenderFeature::Wrapping, true);
            let search = Rc::new(LiveSearchMarks::attach(engine.buffer()));
            controller.track_search_marks(search.clone());

            engine.load("{\n  \"name\": \"small\"\n}\n");
            fold.borrow_mut().sync();
            assert!(fold.borrow().enabled());
            assert!(!fold.borrow().regions().is_empty());
            assert!(display::wrap_enabled(engine.view()));
            search.set_query(&literal_query("small")).unwrap();
            let small = "{\n  \"name\": \"small\"\n}\n";
            assert!(!tagged_ranges(engine.buffer(), search.match_tag(), small).is_empty());

            // One huge line with no line breaks. Applying it through the normal
            // load path must finish promptly and pause every expensive feature.
            let long_line = "x".repeat(DEFAULT_SYNTAX_MAX_LINE_BYTES * 8 + 1);
            let started = std::time::Instant::now();
            engine.load(&long_line);
            controller.refresh();
            let elapsed = started.elapsed();
            assert!(
                elapsed < std::time::Duration::from_secs(2),
                "pathological line load took {elapsed:?}"
            );

            let evaluation = controller.evaluation();
            assert!(evaluation.metrics.total_bytes > DEFAULT_SYNTAX_MAX_LINE_BYTES);
            for feature in RenderFeature::ALL {
                assert!(
                    evaluation.is_paused(feature),
                    "{feature:?} should be paused on a pathological line: {evaluation:?}"
                );
            }
            assert!(!engine.buffer().property::<bool>("highlight-syntax"));
            assert!(!display::wrap_enabled(engine.view()));
            assert!(!fold.borrow().enabled());
            let end_offset = i32::try_from(long_line.len() - 1).unwrap();
            assert!(!engine
                .buffer()
                .iter_at_offset(0)
                .has_tag(search.match_tag()));
            assert!(!engine
                .buffer()
                .iter_at_offset(end_offset)
                .has_tag(search.match_tag()));
            let status = controller.status_text();
            assert!(status.contains("syntax highlighting"), "{status}");
            assert!(status.contains("folding"), "{status}");
            assert!(status.contains("word wrap"), "{status}");
            assert!(status.contains("match overlays"), "{status}");
            assert!(status.contains("longest line"), "{status}");

            // Switching back to a small XML file restores highlighting,
            // wrapping, folding and match overlays.
            assert!(engine.set_language(Some(Language::Xml)));
            engine.load("<root>\n  <item>small</item>\n</root>\n");
            let small_xml = "<root>\n  <item>small</item>\n</root>\n";
            assert!(controller.paused_features().is_empty());
            assert!(engine.buffer().property::<bool>("highlight-syntax"));
            assert!(display::wrap_enabled(engine.view()));
            assert!(fold.borrow().enabled());
            fold.borrow_mut().sync();
            assert!(!fold.borrow().regions().is_empty());
            assert_eq!(search.match_count(), 1);
            assert!(
                !tagged_ranges(engine.buffer(), search.match_tag(), small_xml).is_empty(),
                "match overlays should be re-applied after returning to a small file"
            );
            assert_eq!(controller.status_text(), "All rendering features enabled");
        });
    }

    #[test]
    fn t081_thresholds_are_configurable_and_checked_per_feature() {
        // Text: 7 bytes total, lines of 4 and 2 bytes.
        let text = "aaaa\nbb";
        let mut limits = RenderLimits::default();
        limits.syntax = FeatureLimits::new(7, 4); // exactly at both limits -> allowed
        limits.folding = FeatureLimits::new(6, 100); // size exceeded
        limits.wrapping = FeatureLimits::new(100, 3); // long line exceeded
        limits.match_overlays = FeatureLimits::new(6, 3); // both exceeded

        let evaluation = limits.evaluate(text);
        assert_eq!(evaluation.metrics.total_bytes, 7);
        assert_eq!(evaluation.metrics.longest_line_bytes, 4);
        assert_eq!(evaluation.metrics.line_count, 2);
        assert!(evaluation.metrics.complete);

        assert!(evaluation.decision(RenderFeature::Syntax).enabled);
        assert!(!evaluation.is_limited(RenderFeature::Syntax));
        assert!(matches!(
            evaluation.decision(RenderFeature::Folding).reason,
            Some(PauseReason::Size { bytes: 7, limit: 6 })
        ));
        assert!(matches!(
            evaluation.decision(RenderFeature::Wrapping).reason,
            Some(PauseReason::LongLine { bytes: 4, limit: 3 })
        ));
        assert!(matches!(
            evaluation.decision(RenderFeature::MatchOverlays).reason,
            Some(PauseReason::SizeAndLongLine {
                bytes: 7,
                size_limit: 6,
                line_bytes: 4,
                line_limit: 3
            })
        ));
        assert_eq!(
            evaluation.paused_features(),
            vec![
                RenderFeature::Folding,
                RenderFeature::Wrapping,
                RenderFeature::MatchOverlays
            ]
        );

        // One byte over each limit flips the syntax feature to paused.
        let bigger = "aaaaa\nbb";
        let syntax_only = RenderLimits {
            syntax: FeatureLimits::new(7, 4),
            ..RenderLimits::default()
        };
        let one_over = syntax_only.evaluate(bigger);
        assert_eq!(one_over.metrics.total_bytes, 8);
        assert_eq!(one_over.metrics.longest_line_bytes, 5);
        assert!(matches!(
            one_over.decision(RenderFeature::Syntax).reason,
            Some(PauseReason::SizeAndLongLine {
                bytes: 8,
                size_limit: 7,
                line_bytes: 5,
                line_limit: 4
            })
        ));

        // Live controller thresholds can be changed at runtime.
        gtk_thread::run(|| {
            let engine = SourceEngine::new();
            let controller = RenderBudgetController::attach_to_engine(&engine);
            assert!(engine.set_language(Some(Language::Json)));
            engine.load("{\"k\":1}\n");
            assert!(engine.buffer().property::<bool>("highlight-syntax"));

            let tiny = RenderLimits {
                syntax: FeatureLimits::new(2, 2),
                ..RenderLimits::default()
            };
            controller.set_limits(tiny);
            assert_eq!(controller.limits(), tiny);
            assert!(controller.is_paused(RenderFeature::Syntax));
            assert!(!engine.buffer().property::<bool>("highlight-syntax"));

            controller.set_limits(RenderLimits::default());
            assert!(!controller.is_paused(RenderFeature::Syntax));
            assert!(engine.buffer().property::<bool>("highlight-syntax"));
        });
    }

    #[test]
    fn t081_deliberate_override_enables_paused_features_and_auto_restores() {
        gtk_thread::run(|| {
            let engine = SourceEngine::new();
            let fold = Rc::new(RefCell::new(FoldManager::new(engine.buffer())));
            let controller =
                RenderBudgetController::attach_engine_with_fold_manager(&engine, fold.clone());
            controller.set_feature_requested(RenderFeature::Wrapping, true);
            let search = Rc::new(LiveSearchMarks::attach(engine.buffer()));
            controller.track_search_marks(search.clone());
            search.set_query(&literal_query("z")).unwrap();

            let long_line = format!("{}\n{}", "a".repeat(DEFAULT_SYNTAX_MAX_LINE_BYTES + 1), "z");
            engine.load(&long_line);
            assert!(controller.is_paused(RenderFeature::Syntax));
            assert!(controller.is_paused(RenderFeature::Folding));
            assert!(controller.is_paused(RenderFeature::Wrapping));
            assert!(controller.is_paused(RenderFeature::MatchOverlays));

            // Deliberate ForceOn overrides the budget for each paused feature.
            controller.force_on(RenderFeature::Syntax);
            assert!(engine.buffer().property::<bool>("highlight-syntax"));
            assert!(controller.allows(RenderFeature::Syntax));
            assert!(!controller.is_paused(RenderFeature::Syntax));
            assert!(!controller
                .paused_features()
                .contains(&RenderFeature::Syntax));

            controller.force_on(RenderFeature::Folding);
            assert!(fold.borrow().enabled());

            controller.force_on(RenderFeature::Wrapping);
            assert!(display::wrap_enabled(engine.view()));

            controller.force_on(RenderFeature::MatchOverlays);
            assert!(controller.allows(RenderFeature::MatchOverlays));
            assert_eq!(search.match_count(), 1);
            let end_offset = i32::try_from(long_line.len() - 1).unwrap();
            assert!(
                engine
                    .buffer()
                    .iter_at_offset(end_offset)
                    .has_tag(search.match_tag()),
                "forced-on match overlays are re-applied"
            );
            assert!(controller.status_text().contains("forced despite limits"));

            // Returning to Auto pauses everything again.
            controller.clear_overrides();
            assert!(controller.is_paused(RenderFeature::Syntax));
            assert!(!engine.buffer().property::<bool>("highlight-syntax"));
            assert!(!fold.borrow().enabled());
            assert!(!display::wrap_enabled(engine.view()));
            assert!(controller.is_paused(RenderFeature::MatchOverlays));
            assert!(!engine
                .buffer()
                .iter_at_offset(end_offset)
                .has_tag(search.match_tag()));

            // ForceOff also disables a feature on an ordinary small file.
            engine.load("{\"z\": 1}\n");
            assert!(!controller.is_paused(RenderFeature::Syntax));
            assert!(engine.buffer().property::<bool>("highlight-syntax"));
            controller.set_override(RenderFeature::Syntax, FeatureOverride::ForceOff);
            assert!(!engine.buffer().property::<bool>("highlight-syntax"));
            assert!(!controller.allows(RenderFeature::Syntax));
            controller.use_auto(RenderFeature::Syntax);
            assert!(engine.buffer().property::<bool>("highlight-syntax"));
        });
    }

    #[test]
    fn t081_external_view_toggles_and_reload_preserve_requested_state() {
        gtk_thread::run(|| {
            let engine = SourceEngine::new();
            let controller = RenderBudgetController::attach_to_engine(&engine);
            engine.load("small\n");
            assert!(!display::wrap_enabled(engine.view()));

            // Normal View-menu toggle path (display::toggle_wrap) flows into
            // the controller and survives a large-file round trip.
            assert!(display::toggle_wrap(engine.view()));
            assert!(display::wrap_enabled(engine.view()));
            assert!(controller.feature_requested(RenderFeature::Wrapping));

            let long_line = "b".repeat(DEFAULT_SYNTAX_MAX_LINE_BYTES * 4);
            engine.load(&long_line);
            assert!(!display::wrap_enabled(engine.view()));
            assert!(controller.is_paused(RenderFeature::Wrapping));

            engine.load("small again\n");
            assert!(display::wrap_enabled(engine.view()));

            // External syntax-property toggle on a small file is also preserved
            // and re-enables once returned to automatic budget handling.
            engine.buffer().set_highlight_syntax(false);
            assert!(!controller.feature_requested(RenderFeature::Syntax));
            assert!(!engine.buffer().property::<bool>("highlight-syntax"));
            controller.set_feature_requested(RenderFeature::Syntax, true);
            assert!(engine.buffer().property::<bool>("highlight-syntax"));
        });
    }

    #[test]
    fn t081_paused_summary_names_features_and_reasons_for_each_limit_type() {
        let size_limits = RenderLimits {
            syntax: FeatureLimits::new(2, 100),
            folding: FeatureLimits::new(100, 2),
            wrapping: FeatureLimits::new(100, 100),
            match_overlays: FeatureLimits::new(2, 2),
        };
        let evaluation = size_limits.evaluate("abcd\nef");
        assert!(evaluation.is_limited(RenderFeature::Syntax));
        assert!(evaluation.is_limited(RenderFeature::Folding));
        assert!(evaluation.is_limited(RenderFeature::MatchOverlays));
        assert!(!evaluation.is_limited(RenderFeature::Wrapping));
        let summary = evaluation.paused_summary();
        assert!(summary.contains("syntax highlighting"), "{summary}");
        assert!(
            summary.contains("file is 7 bytes (limit 2 bytes)"),
            "{summary}"
        );
        assert!(summary.contains("folding"), "{summary}");
        assert!(
            summary.contains("longest line is 4 bytes (limit 2 bytes)"),
            "{summary}"
        );
        assert!(summary.contains("match overlays"), "{summary}");
        assert!(!summary.contains("word wrap"), "{summary}");

        // No limits exceeded -> ordinary files stay enabled.
        assert_eq!(
            RenderLimits::default()
                .evaluate("ordinary file\n")
                .status_text(),
            "All rendering features enabled"
        );
    }

    #[test]
    fn t081_large_line_is_not_copied_just_to_measure_it() {
        // Pure measurement still reports exact metrics for headless callers.
        let long = "x".repeat(DEFAULT_SYNTAX_MAX_LINE_BYTES * 2 + 5);
        let metrics = measure_text(&long);
        assert_eq!(metrics.total_bytes, long.len());
        assert_eq!(metrics.longest_line_bytes, long.len());
        assert_eq!(metrics.line_count, 1);
        assert!(metrics.complete);

        // The live controller short-circuits when the character count already
        // proves the document is larger than every configured byte limit.
        gtk_thread::run(|| {
            let engine = SourceEngine::new();
            let limits = RenderLimits {
                syntax: FeatureLimits::new(64, 64),
                folding: FeatureLimits::new(64, 64),
                wrapping: FeatureLimits::new(64, 64),
                match_overlays: FeatureLimits::new(64, 64),
            };
            let controller = RenderBudgetController::attach_to_engine_with_limits(&engine, limits);
            let large = "x".repeat(100);
            engine.load(&large);
            let evaluation = controller.evaluation();
            assert!(!evaluation.metrics.complete);
            assert_eq!(evaluation.metrics.total_bytes, 100);
            assert_eq!(evaluation.metrics.longest_line_bytes, 0);
            for feature in RenderFeature::ALL {
                assert!(evaluation.is_paused(feature));
            }
            assert!(!engine.buffer().property::<bool>("highlight-syntax"));
        });
    }
}
