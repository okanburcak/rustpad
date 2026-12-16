//! Background persistence of workspace snapshots.
//!
//! The GTK thread calls [`StateWriter::submit`], which only replaces the
//! pending snapshot under a short lock. A worker thread writes the newest
//! pending snapshot, so bursts of cursor or scroll updates coalesce into one
//! write. Dropping the writer writes whatever is still pending.

use std::io;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::{StateStore, WorkspaceState};

#[derive(Default)]
struct Slot {
    pending: Option<WorkspaceState>,
    submitted: u64,
    /// Highest ticket whose write was attempted.
    attempted: u64,
    /// Highest ticket written successfully.
    written: u64,
    writes: u64,
    last_error: Option<String>,
    shutdown: bool,
}

struct Shared {
    slot: Mutex<Slot>,
    wake: Condvar,
    done: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Slot> {
        self.slot.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub struct StateWriter {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl StateWriter {
    pub fn spawn(store: Arc<StateStore>) -> io::Result<Self> {
        let shared = Arc::new(Shared {
            slot: Mutex::new(Slot::default()),
            wake: Condvar::new(),
            done: Condvar::new(),
        });
        let worker = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("rustpad-state".into())
            .spawn(move || run(&worker, &store))?;
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    /// Queue `state` for writing, replacing any unwritten snapshot. Returns a
    /// ticket for [`Self::flush`]. Never waits for the disk.
    pub fn submit(&self, state: WorkspaceState) -> u64 {
        let mut slot = self.shared.lock();
        slot.submitted += 1;
        slot.pending = Some(state);
        let ticket = slot.submitted;
        drop(slot);
        self.shared.wake.notify_one();
        ticket
    }

    /// Wait until every submitted snapshot was attempted. Returns the error
    /// of the latest attempt, or a timeout error. Intended for shutdown and
    /// tests, not for the GTK thread during editing.
    pub fn flush(&self, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        let mut slot = self.shared.lock();
        while slot.attempted < slot.submitted {
            let now = Instant::now();
            if now >= deadline {
                return Err("timed out waiting for the workspace to be saved".to_owned());
            }
            slot = self
                .shared
                .done
                .wait_timeout(slot, deadline - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        if slot.written < slot.submitted {
            return Err(slot
                .last_error
                .clone()
                .unwrap_or_else(|| "the workspace was not saved".to_owned()));
        }
        Ok(())
    }

    /// The last write error, cleared by the next successful write.
    pub fn last_error(&self) -> Option<String> {
        self.shared.lock().last_error.clone()
    }

    /// Number of snapshots actually written (after coalescing).
    pub fn writes(&self) -> u64 {
        self.shared.lock().writes
    }
}

impl Drop for StateWriter {
    fn drop(&mut self) {
        self.shared.lock().shutdown = true;
        self.shared.wake.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run(shared: &Shared, store: &StateStore) {
    loop {
        let (state, ticket) = {
            let mut slot = shared.lock();
            while slot.pending.is_none() && !slot.shutdown {
                slot = shared.wake.wait(slot).unwrap_or_else(|e| e.into_inner());
            }
            match slot.pending.take() {
                Some(state) => (state, slot.submitted),
                None => return,
            }
        };
        let result = store.save(&state);
        let mut slot = shared.lock();
        slot.attempted = slot.attempted.max(ticket);
        match result {
            Ok(()) => {
                slot.written = slot.written.max(ticket);
                slot.writes += 1;
                slot.last_error = None;
            }
            Err(error) => slot.last_error = Some(error.to_string()),
        }
        drop(slot);
        shared.done.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::store::STATE_FILE;
    use crate::state::test_support::Scratch;
    use crate::state::{TabKey, TabState};

    fn with_tabs(n: u64) -> WorkspaceState {
        let mut state = WorkspaceState::default();
        for i in 0..n {
            state
                .tabs
                .push(TabState::untitled(TabKey(i + 1), format!("t{i}")));
        }
        state.normalize();
        state
    }

    #[test]
    fn t052_writer_coalesces_bursts_and_flushes_latest_state() {
        let scratch = Scratch::new("writer");
        let store = Arc::new(StateStore::open(scratch.path()).unwrap());
        let writer = StateWriter::spawn(Arc::clone(&store)).unwrap();
        for n in 1..=200 {
            writer.submit(with_tabs(n % 7 + 1));
        }
        let last = with_tabs(9);
        writer.submit(last.clone());
        writer.flush(Duration::from_secs(10)).unwrap();
        assert!(writer.writes() >= 1 && writer.writes() <= 201);
        assert_eq!(store.load().state, last);
        assert_eq!(writer.last_error(), None);
    }

    #[test]
    fn t052_writer_reports_errors_and_persists_pending_on_drop() {
        let scratch = Scratch::new("writer-drop");
        let store = Arc::new(StateStore::open(scratch.path()).unwrap());
        // A directory where the snapshot belongs makes saves fail.
        std::fs::create_dir(scratch.path().join(STATE_FILE)).unwrap();
        let writer = StateWriter::spawn(Arc::clone(&store)).unwrap();
        writer.submit(with_tabs(1));
        assert!(writer.flush(Duration::from_secs(10)).is_err());
        assert!(writer.last_error().is_some());

        std::fs::remove_dir(scratch.path().join(STATE_FILE)).unwrap();
        writer.submit(with_tabs(3));
        drop(writer);
        assert_eq!(store.load().state, with_tabs(3));
    }
}
