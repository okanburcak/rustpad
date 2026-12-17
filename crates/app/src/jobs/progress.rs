//! Common identifiers, priorities and progress types shared by every
//! background worker (folder/open-tab search, async open, large-file scans).
//!
//! A worker only owns the counters and message in [`ProgressValues`]; the
//! scheduler owns the job's lifecycle [`JobPhase`]. This keeps a stale worker
//! from moving a newer request back to `Running` while still giving the UI one
//! uniform, pollable progress shape.

use std::fmt;

/// Monotonically increasing identifier for one submitted job.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct JobId(u64);

impl JobId {
    pub fn new(raw: u64) -> Self {
        Self(raw)
    }

    pub fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for JobId {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "{}", self.0)
    }
}

/// Scheduling class. `Interactive` work (opening a document, applying a user
/// action) runs ahead of queued background work and has a reserved worker
/// slot, so a burst of searches cannot starve the window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum JobPriority {
    Interactive,
    #[default]
    Background,
}

impl JobPriority {
    pub fn is_interactive(self) -> bool {
        self == Self::Interactive
    }
}

impl fmt::Display for JobPriority {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::Interactive => "interactive",
            Self::Background => "background",
        })
    }
}

/// Lifecycle phase of a job. Only `Queued`, `Running` and `Cancelling` are
/// non-terminal; `Superseded`, `Rejected` and `Cancelled` are all ways stale
/// work can end without updating the UI.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum JobPhase {
    #[default]
    Queued,
    Running,
    Cancelling,
    Completed,
    Cancelled,
    Superseded,
    Rejected,
    Failed,
}

impl JobPhase {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Cancelled | Self::Superseded | Self::Rejected | Self::Failed
        )
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Running)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Queued => "Queued",
            Self::Running => "Running",
            Self::Cancelling => "Cancelling",
            Self::Completed => "Completed",
            Self::Cancelled => "Cancelled",
            Self::Superseded => "Superseded",
            Self::Rejected => "Rejected",
            Self::Failed => "Failed",
        }
    }
}

impl fmt::Display for JobPhase {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(self.label())
    }
}

/// Worker-supplied progress counters. Replacing the whole value is the common
/// contract implemented by every worker type through [`ProgressSink`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProgressValues {
    pub units_done: u64,
    pub units_total: Option<u64>,
    pub bytes_done: u64,
    pub bytes_total: Option<u64>,
    pub message: Option<String>,
}

/// Snapshot combining scheduler lifecycle with worker progress. This is the
/// common shape shown by progress UI for searches, opens and large-file scans.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct JobProgress {
    pub job: JobId,
    pub name: String,
    pub priority: JobPriority,
    pub phase: JobPhase,
    pub units_done: u64,
    pub units_total: Option<u64>,
    pub bytes_done: u64,
    pub bytes_total: Option<u64>,
    pub message: Option<String>,
}

impl JobProgress {
    /// Fraction complete by work units, when a total is known and non-zero.
    pub fn fraction(&self) -> Option<f64> {
        ratio(self.units_done, self.units_total)
    }

    /// Fraction complete by bytes, when a total is known and non-zero.
    pub fn bytes_fraction(&self) -> Option<f64> {
        ratio(self.bytes_done, self.bytes_total)
    }

    pub fn is_terminal(&self) -> bool {
        self.phase.is_terminal()
    }

    pub fn is_active(&self) -> bool {
        self.phase.is_active()
    }
}

fn ratio(done: u64, total: Option<u64>) -> Option<f64> {
    let total = total.filter(|total| *total > 0)?;
    Some((done as f64 / total as f64).clamp(0.0, 1.0))
}

/// Common write interface for progress. Workers hold a reporter (or another
/// implementation) and report counters without touching scheduler state.
pub trait ProgressSink: Send + Sync {
    /// Replace the worker-owned counters and message.
    fn report(&self, values: ProgressValues);
}

/// Common read interface for progress consumers (UI, tests, job handles).
pub trait ProgressSource: Send + Sync {
    fn progress(&self) -> JobProgress;
}

/// Visible queue and result-budget depths.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QueueDepth {
    /// Jobs waiting for a worker slot.
    pub jobs: usize,
    /// Result batches currently queued for the UI.
    pub batches: usize,
    /// Result items currently queued for the UI.
    pub items: usize,
    /// Result bytes currently queued for the UI.
    pub bytes: usize,
}

impl QueueDepth {
    pub fn is_empty(&self) -> bool {
        self.jobs == 0 && self.batches == 0 && self.items == 0 && self.bytes == 0
    }
}
