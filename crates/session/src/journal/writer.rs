//! Background snapshot writer, so the GTK thread never waits for disk I/O.
//!
//! The UI thread calls [`JournalWriter::submit`], which only replaces the
//! pending text for that draft (newest editor revision wins) and returns.
//! A worker thread waits `debounce` to coalesce bursts of typing, writes
//! through [`Journal::snapshot`] and reports every outcome on the event
//! channel, which the UI can poll from a GLib timeout. Dropping the writer
//! writes whatever is still pending before the thread exits.

use std::io;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::{
    DraftId, DraftMeta, Journal, JournalRevision, SkipReason, SnapshotOutcome, SnapshotRequest,
};

/// Owned copy of a buffer taken on the UI thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingSnapshot {
    pub id: DraftId,
    pub source_revision: u64,
    pub meta: DraftMeta,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WriterEvent {
    /// `source_revision` is durable as `revision`. `written` is false when
    /// the text equalled the previous durable revision.
    Confirmed {
        id: DraftId,
        source_revision: u64,
        revision: JournalRevision,
        written: bool,
        meta: DraftMeta,
    },
    Skipped {
        id: DraftId,
        source_revision: u64,
        reason: SkipReason,
        meta: DraftMeta,
    },
    /// Show `message` to the user; the buffer is only in memory.
    Failed {
        id: DraftId,
        source_revision: u64,
        disk_full: bool,
        message: String,
    },
}

#[derive(Default)]
struct Queue {
    pending: Vec<PendingSnapshot>,
    busy: bool,
    urgent: bool,
    stop: bool,
    alive: bool,
}

struct Shared {
    queue: Mutex<Queue>,
    wake: Condvar,
    idle: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub struct JournalWriter {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
}

impl JournalWriter {
    pub fn spawn(
        journal: Arc<Journal>,
        debounce: Duration,
    ) -> io::Result<(Self, Receiver<WriterEvent>)> {
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue {
                alive: true,
                ..Queue::default()
            }),
            wake: Condvar::new(),
            idle: Condvar::new(),
        });
        let (events, receiver) = mpsc::channel();
        let worker_shared = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("rustpad-journal".into())
            .spawn(move || run(&worker_shared, &journal, debounce, &events))?;
        Ok((
            Self {
                shared,
                worker: Some(worker),
            },
            receiver,
        ))
    }

    /// Queue the buffer text. Never blocks on disk I/O.
    pub fn submit(&self, snapshot: PendingSnapshot) {
        let mut queue = self.shared.lock();
        if let Some(i) = queue.pending.iter().position(|p| p.id == snapshot.id) {
            let pending = &queue.pending[i];
            if pending.source_revision > snapshot.source_revision {
                return;
            }
            // A metadata-only update (encoding, BOM, conflict base, rename)
            // keeps the same editor revision and must replace the older
            // pending request rather than being dropped as stale.
            if pending.source_revision == snapshot.source_revision
                && pending.meta == snapshot.meta
                && pending.text == snapshot.text
            {
                return;
            }
            queue.pending[i] = snapshot;
        } else {
            queue.pending.push(snapshot);
        }
        drop(queue);
        self.shared.wake.notify_all();
    }

    /// Drop a pending write, e.g. before [`Journal::discard`].
    pub fn cancel(&self, id: DraftId) {
        let mut queue = self.shared.lock();
        queue.pending.retain(|p| p.id != id);
        // A snapshot already taken out of the queue may still write this
        // draft. Finish that batch before the caller removes its journal.
        while queue.busy {
            queue = self
                .shared
                .idle
                .wait(queue)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    pub fn pending(&self) -> usize {
        self.shared.lock().pending.len()
    }

    /// Write everything pending now and wait until it is done.
    pub fn flush(&self) {
        let mut queue = self.shared.lock();
        queue.urgent = true;
        self.shared.wake.notify_all();
        while queue.alive && (!queue.pending.is_empty() || queue.busy) {
            queue = self
                .shared
                .idle
                .wait(queue)
                .unwrap_or_else(PoisonError::into_inner);
        }
        // Later submissions get the normal debounce again.
        queue.urgent = false;
    }
}

impl Drop for JournalWriter {
    fn drop(&mut self) {
        {
            let mut queue = self.shared.lock();
            queue.stop = true;
        }
        self.shared.wake.notify_all();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn run(shared: &Shared, journal: &Journal, debounce: Duration, events: &Sender<WriterEvent>) {
    struct Exit<'a>(&'a Shared);

    impl Drop for Exit<'_> {
        fn drop(&mut self) {
            let mut queue = self.0.lock();
            queue.alive = false;
            queue.busy = false;
            drop(queue);
            self.0.idle.notify_all();
        }
    }

    let _exit = Exit(shared);
    loop {
        let batch = {
            let mut queue = shared.lock();
            while queue.pending.is_empty() && !queue.stop {
                queue = shared
                    .wake
                    .wait(queue)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            if queue.pending.is_empty() {
                return;
            }
            let deadline = Instant::now() + debounce;
            while !queue.stop && !queue.urgent {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                queue = shared
                    .wake
                    .wait_timeout(queue, deadline - now)
                    .map(|(guard, _)| guard)
                    .unwrap_or_else(|poisoned| poisoned.into_inner().0);
            }
            queue.urgent = false;
            queue.busy = true;
            std::mem::take(&mut queue.pending)
        };
        for item in batch {
            let _ = events.send(write_one(journal, &item));
        }
        let mut queue = shared.lock();
        queue.busy = false;
        drop(queue);
        shared.idle.notify_all();
    }
}

fn write_one(journal: &Journal, item: &PendingSnapshot) -> WriterEvent {
    let PendingSnapshot {
        id,
        source_revision,
        meta,
        text,
    } = item;
    let (id, source_revision) = (*id, *source_revision);
    let request = SnapshotRequest {
        id,
        source_revision,
        meta,
        text,
    };
    match journal.snapshot(request) {
        Ok(SnapshotOutcome::Written(receipt)) => WriterEvent::Confirmed {
            id,
            source_revision,
            revision: receipt.revision,
            written: true,
            meta: meta.clone(),
        },
        Ok(SnapshotOutcome::Unchanged(revision)) => WriterEvent::Confirmed {
            id,
            source_revision,
            revision,
            written: false,
            meta: meta.clone(),
        },
        Ok(SnapshotOutcome::Skipped(reason)) => WriterEvent::Skipped {
            id,
            source_revision,
            reason,
            meta: meta.clone(),
        },
        Err(error) => WriterEvent::Failed {
            id,
            source_revision,
            disk_full: error.is_disk_full(),
            message: error.to_string(),
        },
    }
}
