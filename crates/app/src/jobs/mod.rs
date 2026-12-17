//! Bounded background jobs for RustPad v0.6 (T083).
//!
//! Every background operation (folder/open-tab search, replacement preview,
//! async open, large-file scan and workspace enumeration) shares one bounded
//! scheduler:
//!
//! * **Bounded workers** — a fixed pool of `JobBudget::max_workers` threads.
//! * **Bounded queues** — at most `max_pending_jobs` queued jobs and one
//!   scheduler-wide result budget (`max_queued_batches`, `max_queued_items`,
//!   `max_queued_bytes`) shared by every worker's result channel.
//! * **Interaction first** — interactive jobs run ahead of queued background
//!   jobs and keep `interactive_reserve` worker slots free.
//! * **Superseding searches** — jobs with the same `supersede_key` cancel the
//!   previous request synchronously; pending work is dropped with its closure,
//!   queued results are cleared and released from the budget, and late progress
//!   or result writes from the stale worker are rejected.
//! * **Batched UI updates** — workers stage results into bounded batches;
//!   [`ResultReceiver::drain`] limits how many batches/items the GTK thread
//!   applies per tick, and [`JobScheduler::take_progress`] coalesces progress
//!   updates to one latest snapshot per job.
//! * **Common progress** — every worker uses [`ProgressReporter`],
//!   [`ProgressSink`], [`ProgressSource`] and [`JobProgress`], independent of
//!   its operation type. Budgets and observed peaks are visible through
//!   [`JobScheduler::budget`] and [`JobScheduler::stats`].
//!
//! All GTK work stays on the main thread: worker contexts only hold plain
//! data, cancellation tokens, progress reporters and channel senders.
//!
//! # Example
//!
//! ```
//! use rustpad_app::jobs::{JobOutcome, JobScheduler, JobSpec, ResultLimits};
//!
//! let scheduler = JobScheduler::with_defaults();
//! let handle = scheduler
//!     .submit(
//!         JobSpec::background("search").with_supersede_key("search:folder"),
//!         |ctx| {
//!             let progress = ctx.progress();
//!             let (mut results, _receiver) = ctx.results::<String>(ResultLimits::default());
//!             progress.set_units(0, Some(1));
//!             results.send_weighted("hit".into(), 3)?;
//!             results.flush()?;
//!             progress.set_units(1, Some(1));
//!             Ok(())
//!         },
//!     )
//!     .expect("queue has room");
//! assert_eq!(handle.wait(), JobOutcome::Completed);
//! ```

pub mod batch;
pub mod progress;
pub mod scheduler;

#[cfg(test)]
mod tests;

pub use batch::{
    Drain, QueueError, RecvError, ResultBatch, ResultLimits, ResultReceiver, ResultSender,
};
pub use progress::{
    JobId, JobPhase, JobPriority, JobProgress, ProgressSink, ProgressSource, ProgressValues,
    QueueDepth,
};
pub use rustpad_search::Cancellation;
pub use scheduler::{
    JobBudget, JobContext, JobError, JobHandle, JobOutcome, JobScheduler, JobSpec,
    ProgressReporter, SchedulerStats, SubmitError,
};
