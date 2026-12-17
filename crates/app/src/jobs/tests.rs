//! T083 acceptance tests: bounded workers/queues, interaction priority,
//! superseding searches, stale-result rejection, batched UI drains and the
//! common progress interface.

use super::*;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(5);

fn wait_until(what: &str, timeout: Duration, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while !check() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(1));
    }
}

struct DropFlag(Arc<AtomicUsize>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

struct ActiveGuard {
    current: Arc<AtomicUsize>,
}

impl ActiveGuard {
    fn enter(current: &Arc<AtomicUsize>, peak: &Arc<AtomicUsize>) -> Self {
        let now = current.fetch_add(1, Ordering::SeqCst) + 1;
        let mut observed = peak.load(Ordering::SeqCst);
        while now > observed {
            match peak.compare_exchange(observed, now, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => break,
                Err(actual) => observed = actual,
            }
        }
        Self {
            current: Arc::clone(current),
        }
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.current.fetch_sub(1, Ordering::SeqCst);
    }
}

#[test]
fn t083_bounds_workers_pending_jobs_prioritizes_interactive_and_releases_evicted() {
    let budget = JobBudget {
        max_workers: 2,
        interactive_reserve: 1,
        max_pending_jobs: 2,
        ..JobBudget::default()
    }
    .normalized();
    assert_eq!(budget.background_workers(), 1);
    let scheduler = JobScheduler::new(budget);

    let release_a = Arc::new(AtomicBool::new(false));
    let started_a = Arc::new(AtomicBool::new(false));
    let started_b = Arc::new(AtomicBool::new(false));
    let started_c = Arc::new(AtomicBool::new(false));
    let started_i = Arc::new(AtomicBool::new(false));
    let dropped_c = Arc::new(AtomicUsize::new(0));

    let a = {
        let release = Arc::clone(&release_a);
        let started = Arc::clone(&started_a);
        scheduler
            .submit(JobSpec::background("background-a"), move |ctx| {
                started.store(true, Ordering::SeqCst);
                while !release.load(Ordering::SeqCst) && !ctx.is_cancelled() {
                    thread::sleep(Duration::from_millis(1));
                }
                Ok(())
            })
            .unwrap()
    };
    wait_until("background-a start", TIMEOUT, || {
        started_a.load(Ordering::SeqCst)
    });

    let b = {
        let started = Arc::clone(&started_b);
        scheduler
            .submit(JobSpec::background("background-b"), move |_ctx| {
                started.store(true, Ordering::SeqCst);
                Ok(())
            })
            .unwrap()
    };
    wait_until("background-b queued", TIMEOUT, || {
        scheduler.stats().pending == 1
    });

    let c = {
        let started = Arc::clone(&started_c);
        let dropped = DropFlag(Arc::clone(&dropped_c));
        scheduler
            .submit(JobSpec::background("background-c"), move |_ctx| {
                let _hold = dropped;
                started.store(true, Ordering::SeqCst);
                Ok(())
            })
            .unwrap()
    };
    wait_until("background-c queued", TIMEOUT, || {
        scheduler.stats().pending == 2
    });

    let too_many = scheduler.submit(JobSpec::background("background-d"), |_ctx| Ok(()));
    assert_eq!(too_many.unwrap_err(), SubmitError::QueueFull { limit: 2 });
    assert!(scheduler.stats().rejected >= 1);

    // Queue is full; an interactive submission evicts one queued background
    // job instead of failing, and starts on the reserved worker slot while
    // background-a is still running.
    let i = {
        let started = Arc::clone(&started_i);
        scheduler
            .submit(JobSpec::interactive("open-document"), move |_ctx| {
                started.store(true, Ordering::SeqCst);
                Ok(())
            })
            .unwrap()
    };
    assert_eq!(i.wait_timeout(TIMEOUT), Some(JobOutcome::Completed));
    assert!(started_i.load(Ordering::SeqCst));
    assert_eq!(
        c.wait_timeout(TIMEOUT),
        Some(JobOutcome::Rejected(
            "evicted from the queue by an interactive job".to_owned()
        ))
    );
    assert_eq!(
        dropped_c.load(Ordering::SeqCst),
        1,
        "evicted closure dropped"
    );
    assert!(
        !started_c.load(Ordering::SeqCst),
        "evicted job never starts"
    );
    assert!(
        !started_b.load(Ordering::SeqCst),
        "background reserve holds"
    );

    release_a.store(true, Ordering::SeqCst);
    assert_eq!(a.wait_timeout(TIMEOUT), Some(JobOutcome::Completed));
    assert_eq!(b.wait_timeout(TIMEOUT), Some(JobOutcome::Completed));
    assert!(started_b.load(Ordering::SeqCst));
    wait_until("scheduler idle", TIMEOUT, || {
        let stats = scheduler.stats();
        stats.running == 0 && stats.pending == 0
    });
    let stats = scheduler.stats();
    assert!(stats.peak_running <= 2);
    assert!(stats.peak_running_background <= 1);
    assert!(stats.peak_pending_jobs <= 2);
    assert_eq!(stats.pending, 0);
    assert_eq!(stats.running, 0);
}

#[test]
fn t083_superseded_pending_job_is_dropped_before_it_can_run() {
    let budget = JobBudget {
        max_workers: 1,
        interactive_reserve: 0,
        max_pending_jobs: 4,
        ..JobBudget::default()
    }
    .normalized();
    let scheduler = JobScheduler::new(budget);

    let release = Arc::new(AtomicBool::new(false));
    let blocker_started = Arc::new(AtomicBool::new(false));
    let blocker = {
        let release = Arc::clone(&release);
        let started = Arc::clone(&blocker_started);
        scheduler
            .submit(JobSpec::background("blocker"), move |ctx| {
                started.store(true, Ordering::SeqCst);
                while !release.load(Ordering::SeqCst) && !ctx.is_cancelled() {
                    thread::sleep(Duration::from_millis(1));
                }
                Ok(())
            })
            .unwrap()
    };
    wait_until("blocker start", TIMEOUT, || {
        blocker_started.load(Ordering::SeqCst)
    });

    let dropped_old = Arc::new(AtomicUsize::new(0));
    let old_started = Arc::new(AtomicBool::new(false));
    let old = {
        let dropped = DropFlag(Arc::clone(&dropped_old));
        let started = Arc::clone(&old_started);
        scheduler
            .submit(
                JobSpec::background("old-search").with_supersede_key("search:folder"),
                move |_ctx| {
                    let _hold = dropped;
                    started.store(true, Ordering::SeqCst);
                    Ok(())
                },
            )
            .unwrap()
    };
    wait_until("old search queued", TIMEOUT, || {
        scheduler.stats().pending == 1
    });

    let new_started = Arc::new(AtomicBool::new(false));
    let new = {
        let started = Arc::clone(&new_started);
        scheduler
            .submit(
                JobSpec::background("new-search").with_supersede_key("search:folder"),
                move |_ctx| {
                    started.store(true, Ordering::SeqCst);
                    Ok(())
                },
            )
            .unwrap()
    };
    assert_eq!(old.wait_timeout(TIMEOUT), Some(JobOutcome::Superseded));
    assert_eq!(dropped_old.load(Ordering::SeqCst), 1);
    assert!(!old_started.load(Ordering::SeqCst));
    assert_eq!(scheduler.current_for_key("search:folder"), Some(new.id()));
    assert!(!new_started.load(Ordering::SeqCst));

    release.store(true, Ordering::SeqCst);
    assert_eq!(blocker.wait_timeout(TIMEOUT), Some(JobOutcome::Completed));
    assert_eq!(new.wait_timeout(TIMEOUT), Some(JobOutcome::Completed));
    assert!(new_started.load(Ordering::SeqCst));
    wait_until("scheduler idle", TIMEOUT, || {
        let stats = scheduler.stats();
        stats.running == 0 && stats.pending == 0
    });
    let stats = scheduler.stats();
    assert_eq!(stats.superseded, 1);
    assert!(stats.peak_running <= 1);
}

#[test]
fn t083_superseded_search_releases_stale_results_and_never_updates_newer_request() {
    let budget = JobBudget {
        max_workers: 2,
        interactive_reserve: 1,
        max_pending_jobs: 4,
        max_queued_batches: 2,
        max_queued_items: 8,
        max_queued_bytes: 64,
        default_batch_items: 2,
        default_batch_bytes: 16,
        ..JobBudget::default()
    }
    .normalized();
    let scheduler = JobScheduler::new(budget);

    let (old_receiver_tx, old_receiver_rx) = mpsc::channel();
    let started_a = Arc::new(AtomicBool::new(false));
    let stale_send_ok = Arc::new(AtomicBool::new(false));
    let stale_send_rejected = Arc::new(AtomicUsize::new(0));
    let a = {
        let started = Arc::clone(&started_a);
        let stale_send_ok = Arc::clone(&stale_send_ok);
        let stale_send_rejected = Arc::clone(&stale_send_rejected);
        scheduler
            .submit(
                JobSpec::background("search-a").with_supersede_key("search:folder"),
                move |ctx| {
                    let (mut out, receiver) = ctx.results::<String>(ResultLimits::new(2, 16));
                    let _ = old_receiver_tx.send(receiver);
                    let progress = ctx.progress();
                    progress.set_units(0, Some(1000));
                    started.store(true, Ordering::SeqCst);
                    let mut n = 0u64;
                    while !ctx.is_cancelled() && n < 100_000 {
                        n += 1;
                        if out.send_weighted(format!("stale-{n}"), 8).is_err() {
                            break;
                        }
                        progress.set_units(n, Some(1000));
                        if n.is_multiple_of(4) {
                            let _ = out.try_flush();
                        }
                        thread::sleep(Duration::from_millis(1));
                    }
                    if out.send_weighted("must-not-appear".into(), 8).is_ok() {
                        stale_send_ok.store(true, Ordering::SeqCst);
                    } else {
                        stale_send_rejected.fetch_add(1, Ordering::SeqCst);
                    }
                    progress.set_units(9999, Some(1000));
                    let _ = out.try_flush();
                    Ok(())
                },
            )
            .unwrap()
    };
    let old_receiver = old_receiver_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("old receiver");
    wait_until("stale queue populated", TIMEOUT, || {
        scheduler.stats().queued_items > 0
    });
    let queued_before = scheduler.stats();
    assert!(queued_before.queued_items <= 8);
    assert!(queued_before.queued_batches <= 2);
    assert!(queued_before.queued_bytes <= 64);

    let (new_receiver_tx, new_receiver_rx) = mpsc::channel();
    let release_b = Arc::new(AtomicBool::new(false));
    let ready_b = Arc::new(AtomicBool::new(false));
    let submit_at = Instant::now();
    let b = {
        let release = Arc::clone(&release_b);
        let ready = Arc::clone(&ready_b);
        scheduler
            .submit(
                JobSpec::background("search-b").with_supersede_key("search:folder"),
                move |ctx| {
                    let (mut out, receiver) = ctx.results::<String>(ResultLimits::new(2, 16));
                    let _ = new_receiver_tx.send(receiver);
                    let progress = ctx.progress();
                    progress.set_units(1, Some(1));
                    out.send_weighted("fresh".into(), 5)?;
                    out.flush()?;
                    ready.store(true, Ordering::SeqCst);
                    while !release.load(Ordering::SeqCst) && !ctx.is_cancelled() {
                        thread::sleep(Duration::from_millis(1));
                    }
                    Ok(())
                },
            )
            .unwrap()
    };
    let token_latency = {
        assert!(a.token().is_cancelled());
        submit_at.elapsed()
    };
    assert!(token_latency < Duration::from_millis(250));
    let new_receiver = new_receiver_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("new receiver");
    wait_until("new search ready", TIMEOUT, || {
        ready_b.load(Ordering::SeqCst)
    });
    assert_eq!(scheduler.current_for_key("search:folder"), Some(b.id()));
    assert!(scheduler.is_current(b.id()));
    assert!(!scheduler.is_current(a.id()));
    assert_eq!(a.progress().phase, JobPhase::Superseded);

    // The old receiver has nothing to drain and the old budget quota is gone.
    let stale = old_receiver.drain(4, 64);
    assert!(stale.is_empty(), "stale queue must be cleared: {stale:?}");
    let after_supersede = scheduler.stats();
    assert_eq!(after_supersede.queued_items, 1, "only new search result");
    assert_eq!(after_supersede.queued_batches, 1);
    assert!(after_supersede.dropped_stale_items > 0);
    assert!(after_supersede.dropped_stale_batches > 0);

    let worker_outcome = a
        .wait_timeout(Duration::from_secs(2))
        .expect("old worker observes cancellation");
    let worker_latency = submit_at.elapsed();
    assert_eq!(worker_outcome, JobOutcome::Superseded);
    assert!(worker_latency < Duration::from_secs(2));
    assert!(!stale_send_ok.load(Ordering::SeqCst));
    assert!(stale_send_rejected.load(Ordering::SeqCst) >= 1);
    let old_progress = a.progress();
    assert_eq!(old_progress.phase, JobPhase::Superseded);
    assert_ne!(old_progress.units_done, 9999, "stale progress ignored");
    eprintln!(
        "t083 supersede measured: token_latency={token_latency:?} worker_latency={worker_latency:?}"
    );

    release_b.store(true, Ordering::SeqCst);
    assert_eq!(b.wait_timeout(TIMEOUT), Some(JobOutcome::Completed));
    let drained = new_receiver.drain(4, 64);
    assert_eq!(drained.items, 1);
    assert_eq!(drained.batches.len(), 1);
    assert_eq!(drained.batches[0].job, b.id());
    assert_eq!(drained.batches[0].items, vec!["fresh".to_owned()]);
}

#[test]
fn t083_result_batches_are_drained_in_bounded_ui_batches() {
    let budget = JobBudget {
        max_workers: 1,
        interactive_reserve: 0,
        max_pending_jobs: 2,
        max_queued_batches: 2,
        max_queued_items: 5,
        max_queued_bytes: 32,
        default_batch_items: 2,
        default_batch_bytes: 16,
        ..JobBudget::default()
    }
    .normalized();
    let scheduler = JobScheduler::new(budget);

    let (receiver_tx, receiver_rx) = mpsc::channel();
    let done = Arc::new(AtomicBool::new(false));
    let handle = {
        let done = Arc::clone(&done);
        scheduler
            .submit(JobSpec::background("batch-producer"), move |ctx| {
                let (mut out, receiver) = ctx.results::<u64>(ResultLimits::new(2, 16));
                let _ = receiver_tx.send(receiver);
                for index in 0..10u64 {
                    out.send_weighted(index, 8)?;
                }
                out.flush()?;
                done.store(true, Ordering::SeqCst);
                Ok(())
            })
            .unwrap()
    };
    let receiver = receiver_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("batch receiver");
    wait_until("result budget full", TIMEOUT, || {
        scheduler.stats().queued_items == 4
    });
    thread::sleep(Duration::from_millis(20));
    assert!(!done.load(Ordering::SeqCst), "producer is backpressured");
    let peak_while_blocked = scheduler.stats();
    assert_eq!(peak_while_blocked.queued_batches, 2);
    assert_eq!(peak_while_blocked.queued_items, 4);
    assert!(peak_while_blocked.peak_queued_batches <= 2);
    assert!(peak_while_blocked.peak_queued_items <= 5);
    assert!(peak_while_blocked.peak_queued_bytes <= 32);

    let mut collected = Vec::new();
    let mut drains = 0usize;
    while collected.len() < 10 {
        let max_items = if drains == 0 { 1 } else { 3 };
        let drained = receiver.drain(1, max_items);
        assert!(drained.batches.len() <= 1);
        assert!(drained.items <= max_items);
        for batch in drained.batches {
            assert_eq!(batch.job, handle.id());
            collected.extend(batch.items);
        }
        drains += 1;
        assert!(drains < 100, "bounded drain must make progress");
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(collected, (0..10u64).collect::<Vec<_>>());
    assert_eq!(handle.wait_timeout(TIMEOUT), Some(JobOutcome::Completed));
    wait_until("result budget released", TIMEOUT, || {
        scheduler.stats().queued_items == 0 && scheduler.stats().queued_batches == 0
    });
    let stats = scheduler.stats();
    assert!(stats.peak_queued_batches <= 2);
    assert!(stats.peak_queued_items <= 5);
    assert!(stats.peak_queued_bytes <= 32);
    assert!(stats.peak_queued_batches >= 2);
}

#[test]
fn t083_dropped_receiver_unblocks_backpressured_worker_and_pool_recovers() {
    let budget = JobBudget {
        max_workers: 1,
        interactive_reserve: 0,
        max_pending_jobs: 2,
        max_queued_batches: 1,
        max_queued_items: 2,
        max_queued_bytes: 32,
        default_batch_items: 2,
        default_batch_bytes: 16,
        ..JobBudget::default()
    }
    .normalized();
    let scheduler = JobScheduler::new(budget);
    let (receiver_tx, receiver_rx) = mpsc::channel();
    let handle = scheduler
        .submit(JobSpec::background("blocked-result"), move |ctx| {
            let (mut out, receiver) = ctx.results::<u32>(ResultLimits::new(2, 16));
            let _ = receiver_tx.send(receiver);
            for index in 0..6u32 {
                out.send_weighted(index, 8)?;
            }
            out.flush()?;
            Ok(())
        })
        .unwrap();
    let receiver = receiver_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("blocked receiver");
    wait_until("budget full", TIMEOUT, || {
        scheduler.stats().queued_items == 2
    });
    drop(receiver);
    let outcome = handle
        .wait_timeout(TIMEOUT)
        .expect("dropping receiver unblocks worker");
    assert!(matches!(outcome, JobOutcome::Failed(_)));
    assert!(outcome
        .reason()
        .unwrap_or("")
        .contains("receiver was dropped"));
    wait_until("dropped receiver quota released", TIMEOUT, || {
        scheduler.stats().queued_items == 0
    });
    let stats = scheduler.stats();
    assert!(stats.peak_queued_items <= 2);
    assert!(stats.queued_batches == 0);

    let retry = scheduler
        .submit(JobSpec::background("retry"), |_ctx| Ok(()))
        .unwrap();
    assert_eq!(retry.wait_timeout(TIMEOUT), Some(JobOutcome::Completed));
    wait_until("pool recovered", TIMEOUT, || scheduler.stats().running == 0);
}

#[test]
fn t083_common_progress_interface_coalesces_updates_and_reports_terminal_phases() {
    let budget = JobBudget {
        max_workers: 1,
        interactive_reserve: 0,
        max_pending_jobs: 4,
        recent_progress_limit: 8,
        ..JobBudget::default()
    }
    .normalized();
    let scheduler = JobScheduler::new(budget);

    let (reporter_tx, reporter_rx) = mpsc::channel();
    let release = Arc::new(AtomicBool::new(false));
    let handle = {
        let release = Arc::clone(&release);
        scheduler
            .submit(JobSpec::interactive("open-document"), move |ctx| {
                let reporter = ctx.progress();
                reporter.set_units(1, Some(10));
                reporter.set_bytes(100, Some(1000));
                reporter.set_message("reading");
                let _ = reporter_tx.send(reporter);
                while !release.load(Ordering::SeqCst) && !ctx.is_cancelled() {
                    thread::sleep(Duration::from_millis(1));
                }
                Ok(())
            })
            .unwrap()
    };
    let reporter = reporter_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("progress reporter");
    wait_until("initial progress visible", TIMEOUT, || {
        handle.progress().units_done == 1
    });
    let snapshot = ProgressSource::progress(&reporter);
    assert_eq!(snapshot.job, handle.id());
    assert_eq!(snapshot.phase, JobPhase::Running);
    assert_eq!(snapshot.units_done, 1);
    assert_eq!(snapshot.units_total, Some(10));
    assert_eq!(snapshot.bytes_done, 100);
    assert_eq!(snapshot.bytes_total, Some(1000));
    assert_eq!(snapshot.message.as_deref(), Some("reading"));
    assert!((snapshot.fraction().unwrap() - 0.1).abs() < 1e-9);
    assert!((snapshot.bytes_fraction().unwrap() - 0.1).abs() < 1e-9);
    assert_eq!(snapshot, handle.progress());

    ProgressSink::report(
        &reporter,
        ProgressValues {
            units_done: 5,
            units_total: Some(10),
            bytes_done: 500,
            bytes_total: Some(1000),
            message: Some("indexed".to_owned()),
        },
    );
    reporter.advance_units(2);
    reporter.advance_bytes(25);
    wait_until("coalesced progress", TIMEOUT, || {
        let progress = handle.progress();
        progress.units_done == 7 && progress.bytes_done == 525
    });
    let batched = scheduler.take_progress(4);
    assert!(batched.len() <= 4);
    let latest = batched
        .iter()
        .find(|progress| progress.job == handle.id())
        .expect("progress snapshot")
        .clone();
    assert_eq!(latest.units_done, 7);
    assert_eq!(latest.bytes_done, 525);
    assert_eq!(latest.message.as_deref(), Some("indexed"));
    assert!(scheduler
        .take_progress(4)
        .iter()
        .all(|progress| progress.job != handle.id()));

    reporter.set_units(8, Some(10));
    wait_until("unit update", TIMEOUT, || handle.progress().units_done == 8);
    assert!(scheduler.take_progress(0).is_empty());
    let one = {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let batch = scheduler.take_progress(1);
            if !batch.is_empty() {
                break batch;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for progress update"
            );
            thread::sleep(Duration::from_millis(1));
        }
    };
    assert_eq!(one.len(), 1);
    assert_eq!(one[0].job, handle.id());
    assert_eq!(one[0].units_done, 8);

    release.store(true, Ordering::SeqCst);
    assert_eq!(handle.wait_timeout(TIMEOUT), Some(JobOutcome::Completed));
    let terminal = handle.progress();
    assert_eq!(terminal.phase, JobPhase::Completed);
    assert!(terminal.is_terminal());
    let terminal_batch = scheduler.take_progress(8);
    assert!(terminal_batch
        .iter()
        .any(|progress| progress.job == handle.id() && progress.phase == JobPhase::Completed));
    assert_eq!(
        scheduler.progress(handle.id()).unwrap().phase,
        JobPhase::Completed
    );

    let failed = scheduler
        .submit(JobSpec::background("fail"), |_ctx| {
            Err(JobError::Failed("boom".into()))
        })
        .unwrap();
    assert_eq!(
        failed.wait_timeout(TIMEOUT),
        Some(JobOutcome::Failed("boom".into()))
    );
    assert_eq!(failed.progress().phase, JobPhase::Failed);

    let panicked = scheduler
        .submit(JobSpec::background("panic"), |_ctx| {
            panic!("test panic payload");
        })
        .unwrap();
    let outcome = panicked.wait_timeout(TIMEOUT).unwrap();
    assert!(matches!(outcome, JobOutcome::Failed(_)));
    assert!(outcome
        .reason()
        .unwrap_or("")
        .contains("worker panicked: test panic payload"));
    let recovered = scheduler
        .submit(JobSpec::background("recovered"), |_ctx| Ok(()))
        .unwrap();
    assert_eq!(recovered.wait_timeout(TIMEOUT), Some(JobOutcome::Completed));
    wait_until("pool idle", TIMEOUT, || {
        let stats = scheduler.stats();
        stats.running == 0 && stats.pending == 0
    });
    let stats = scheduler.stats();
    assert_eq!(stats.worker_panics, 1);
    assert!(stats.failed >= 2);
}

#[test]
fn t083_shutdown_releases_pending_jobs_and_rejects_new_submissions() {
    let budget = JobBudget {
        max_workers: 1,
        interactive_reserve: 0,
        max_pending_jobs: 2,
        ..JobBudget::default()
    }
    .normalized();
    let scheduler = JobScheduler::new(budget);
    let started = Arc::new(AtomicBool::new(false));
    let running = {
        let started = Arc::clone(&started);
        scheduler
            .submit(JobSpec::background("running"), move |ctx| {
                started.store(true, Ordering::SeqCst);
                while !ctx.is_cancelled() {
                    thread::sleep(Duration::from_millis(1));
                }
                Ok(())
            })
            .unwrap()
    };
    wait_until("running start", TIMEOUT, || started.load(Ordering::SeqCst));
    let dropped_pending = Arc::new(AtomicUsize::new(0));
    let pending = {
        let dropped = DropFlag(Arc::clone(&dropped_pending));
        scheduler
            .submit(JobSpec::background("pending"), move |_ctx| {
                let _hold = dropped;
                Ok(())
            })
            .unwrap()
    };
    wait_until("pending queued", TIMEOUT, || scheduler.stats().pending == 1);

    scheduler.shutdown();
    assert_eq!(
        pending.wait_timeout(TIMEOUT),
        Some(JobOutcome::Rejected("scheduler shut down".to_owned()))
    );
    assert_eq!(dropped_pending.load(Ordering::SeqCst), 1);
    assert_eq!(running.wait_timeout(TIMEOUT), Some(JobOutcome::Cancelled));
    assert_eq!(
        scheduler
            .submit(JobSpec::background("late"), |_ctx| Ok(()))
            .unwrap_err(),
        SubmitError::Shutdown
    );
    let stats = scheduler.stats();
    assert_eq!(stats.running, 0);
    assert_eq!(stats.pending, 0);
}

#[test]
fn t083_repeated_searches_while_opening_documents_measure_peak_queue_and_cancellation() {
    let budget = JobBudget {
        max_workers: 3,
        interactive_reserve: 1,
        max_pending_jobs: 16,
        max_queued_batches: 8,
        max_queued_items: 32,
        max_queued_bytes: 512,
        default_batch_items: 4,
        default_batch_bytes: 64,
        recent_progress_limit: 32,
    }
    .normalized();
    assert_eq!(budget.background_workers(), 2);
    let scheduler = JobScheduler::new(budget.clone());

    let current_active = Arc::new(AtomicUsize::new(0));
    let peak_active = Arc::new(AtomicUsize::new(0));
    let release_blocker = Arc::new(AtomicBool::new(false));
    let blocker_started = Arc::new(AtomicBool::new(false));
    let blocker = {
        let release = Arc::clone(&release_blocker);
        let started = Arc::clone(&blocker_started);
        let current = Arc::clone(&current_active);
        let peak = Arc::clone(&peak_active);
        scheduler
            .submit(JobSpec::background("workspace-prefetch"), move |ctx| {
                let _guard = ActiveGuard::enter(&current, &peak);
                started.store(true, Ordering::SeqCst);
                while !release.load(Ordering::SeqCst) && !ctx.is_cancelled() {
                    thread::sleep(Duration::from_millis(1));
                }
                Ok(())
            })
            .unwrap()
    };
    wait_until("blocker start", TIMEOUT, || {
        blocker_started.load(Ordering::SeqCst)
    });

    let mut prev_search: Option<JobHandle> = None;
    let mut prev_receiver: Option<ResultReceiver<String>> = None;
    let mut search_handles: Vec<JobHandle> = Vec::new();
    let mut open_handles: Vec<JobHandle> = Vec::new();
    let mut max_cancel_request = Duration::ZERO;
    let mut max_cancel_worker = Duration::ZERO;
    let mut stale_updates_applied = 0usize;
    let mut observed_batched = 0usize;

    for round in 0..12usize {
        let (receiver_tx, receiver_rx) = mpsc::channel();
        let started_search = Arc::new(AtomicBool::new(false));
        let current = Arc::clone(&current_active);
        let peak = Arc::clone(&peak_active);
        let started_task = Arc::clone(&started_search);
        let submit_at = Instant::now();
        let search = scheduler
            .submit(
                JobSpec::background(format!("folder-search-{round}"))
                    .with_supersede_key("search:folder"),
                move |ctx| {
                    let _guard = ActiveGuard::enter(&current, &peak);
                    started_task.store(true, Ordering::SeqCst);
                    let (mut out, receiver) = ctx.results::<String>(ResultLimits::new(4, 64));
                    let _ = receiver_tx.send(receiver);
                    let progress = ctx.progress();
                    progress.set_units(0, None);
                    let mut n = 0u64;
                    while !ctx.is_cancelled() && n < 100_000 {
                        n += 1;
                        progress.set_units(n, None);
                        if out
                            .send_weighted(format!("search-{round}-{n}"), 12)
                            .is_err()
                        {
                            break;
                        }
                        if n.is_multiple_of(4) {
                            let _ = out.try_flush();
                        }
                        if out.is_cancelled() {
                            break;
                        }
                        thread::sleep(Duration::from_millis(1));
                    }
                    let _ = out.try_flush();
                    Ok(())
                },
            )
            .unwrap();

        if let Some(prev) = prev_search.take() {
            assert!(prev.token().is_cancelled());
            let request_latency = submit_at.elapsed();
            max_cancel_request = max_cancel_request.max(request_latency);
            let outcome = prev
                .wait_timeout(Duration::from_secs(2))
                .expect("superseded search exits");
            assert_eq!(outcome, JobOutcome::Superseded);
            let worker_latency = submit_at.elapsed();
            max_cancel_worker = max_cancel_worker.max(worker_latency);
            assert!(!scheduler.is_current(prev.id()));
            if let Some(old_receiver) = prev_receiver.take() {
                let stale = old_receiver.drain(4, 64);
                if !stale.is_empty() {
                    stale_updates_applied += stale.items;
                }
                assert!(stale.is_empty(), "stale search results cleared");
            }
            search_handles.push(prev);
        }

        wait_until("new search start", TIMEOUT, || {
            started_search.load(Ordering::SeqCst)
        });
        let receiver = receiver_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("new search receiver");
        prev_search = Some(search);
        prev_receiver = Some(receiver);

        wait_until("search queued results", TIMEOUT, || {
            scheduler.stats().queued_items >= 8
        });
        assert_eq!(
            scheduler.current_for_key("search:folder"),
            prev_search.as_ref().map(JobHandle::id)
        );
        let drained = prev_receiver.as_ref().unwrap().drain(1, 4);
        assert!(drained.items <= 4);
        assert!(drained.batches.len() <= 1);
        for batch in &drained.batches {
            assert_eq!(batch.job, prev_search.as_ref().unwrap().id());
            if prev_search.as_ref().unwrap().is_current() {
                observed_batched += batch.items.len();
            } else {
                stale_updates_applied += batch.items.len();
            }
        }

        if round == 0 {
            let wave_release = Arc::new(AtomicBool::new(false));
            for index in 0..4u64 {
                let current = Arc::clone(&current_active);
                let peak = Arc::clone(&peak_active);
                let release = Arc::clone(&wave_release);
                let open = scheduler
                    .submit(JobSpec::interactive(format!("open-{index}")), move |ctx| {
                        let _guard = ActiveGuard::enter(&current, &peak);
                        let progress = ctx.progress();
                        progress.set_units(0, Some(1));
                        while !release.load(Ordering::SeqCst) && !ctx.is_cancelled() {
                            thread::sleep(Duration::from_millis(1));
                        }
                        progress.set_units(1, Some(1));
                        Ok(())
                    })
                    .expect("interactive submit");
                open_handles.push(open);
            }
            wait_until("interactive pending depth", TIMEOUT, || {
                scheduler.stats().pending >= 2
            });
            wave_release.store(true, Ordering::SeqCst);
            for open in open_handles.drain(..) {
                assert_eq!(open.wait_timeout(TIMEOUT), Some(JobOutcome::Completed));
            }
        } else {
            for index in 0..2u64 {
                let current = Arc::clone(&current_active);
                let peak = Arc::clone(&peak_active);
                let open = scheduler
                    .submit(
                        JobSpec::interactive(format!("open-{round}-{index}")),
                        move |ctx| {
                            let _guard = ActiveGuard::enter(&current, &peak);
                            let progress = ctx.progress();
                            progress.set_units(0, Some(1));
                            thread::sleep(Duration::from_millis(1));
                            let _ = ctx.check_current();
                            progress.set_units(1, Some(1));
                            Ok(())
                        },
                    )
                    .expect("interactive submit");
                open_handles.push(open);
            }
        }
    }
    for open in open_handles.drain(..) {
        assert_eq!(open.wait_timeout(TIMEOUT), Some(JobOutcome::Completed));
    }
    if let Some(prev) = prev_search.take() {
        let before = Instant::now();
        assert!(scheduler.cancel_key("search:folder"));
        let outcome = prev
            .wait_timeout(Duration::from_secs(2))
            .expect("latest search cancels");
        assert_eq!(outcome, JobOutcome::Cancelled);
        max_cancel_worker = max_cancel_worker.max(before.elapsed());
        if let Some(receiver) = prev_receiver.take() {
            let stale = receiver.drain(4, 64);
            if !stale.is_empty() {
                stale_updates_applied += stale.items;
            }
            assert!(stale.is_empty(), "cancelled results cleared");
        }
        search_handles.push(prev);
    }
    release_blocker.store(true, Ordering::SeqCst);
    assert_eq!(blocker.wait_timeout(TIMEOUT), Some(JobOutcome::Completed));
    wait_until("all jobs idle", TIMEOUT, || {
        let stats = scheduler.stats();
        stats.running == 0 && stats.pending == 0
    });
    let stats = scheduler.stats();
    let peak = stats.peak_queue_depth();
    assert_eq!(stale_updates_applied, 0);
    assert!(observed_batched > 0);
    assert!(
        peak_active.load(Ordering::SeqCst) <= budget.max_workers,
        "observed concurrency cap"
    );
    assert!(stats.peak_running <= budget.max_workers);
    assert!(stats.peak_running_background <= budget.background_workers());
    assert!(stats.peak_pending_jobs <= budget.max_pending_jobs);
    assert!(peak.jobs >= 2);
    assert!(peak.batches <= budget.max_queued_batches);
    assert!(peak.items <= budget.max_queued_items);
    assert!(peak.bytes <= budget.max_queued_bytes);
    assert_eq!(stats.running, 0);
    assert_eq!(stats.pending, 0);
    assert!(stats.dropped_stale_items > 0);
    assert!(max_cancel_request < Duration::from_millis(250));
    assert!(max_cancel_worker < Duration::from_secs(2));
    eprintln!(
        "t083 measured: peak_queue={peak:?} peak_running={} peak_background={} max_cancel_request={max_cancel_request:?} max_cancel_worker={max_cancel_worker:?}",
        stats.peak_running, stats.peak_running_background
    );
    let superseded = search_handles
        .iter()
        .filter(|handle| handle.outcome() == Some(JobOutcome::Superseded))
        .count();
    assert!(superseded >= 10);
}
