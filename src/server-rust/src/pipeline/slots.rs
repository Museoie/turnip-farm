//! Bounded concurrency (`src/slots.ts`, `src/heavy-jobs.ts`).
//!
//! The machine-driven jobs that each hold tens of MiB at their caps — an
//! export page and one source's ingest — take turns, so their peaks never
//! add up; the rest wait in arrival order.

use std::collections::VecDeque;
use std::sync::Arc;
use tokio::sync::{Mutex, oneshot};

/// Thrown by `Slots::run` when every slot is taken and the wait list is full.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotsFullError;

impl std::fmt::Display for SlotsFullError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("every slot is taken and the wait list is full")
    }
}

impl std::error::Error for SlotsFullError {}

struct SlotsState {
    free: usize,
    waiting: VecDeque<oneshot::Sender<()>>,
}

/// Runs at most `size` tasks at once; the rest wait their turn in arrival
/// order, up to `max_waiting` of them, and past that `run` returns
/// `SlotsFullError`.
///
/// The Bun original is `Slots::use`; `use` is a Rust keyword, so the
/// method is `run`.
pub struct Slots {
    size: usize,
    max_waiting: usize,
    state: Mutex<SlotsState>,
}

impl Slots {
    pub fn new(size: usize, max_waiting: usize) -> Self {
        Slots {
            size,
            max_waiting,
            state: Mutex::new(SlotsState {
                free: size,
                waiting: VecDeque::new(),
            }),
        }
    }

    /// Runs `task` in a slot, waiting its turn in arrival order.
    pub async fn run<T, F, Fut>(&self, task: F) -> Result<T, SlotsFullError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = T>,
    {
        let mut receiver = {
            let mut state = self.state.lock().await;
            if state.free > 0 {
                state.free -= 1;
                None
            } else if state.waiting.len() >= self.max_waiting {
                return Err(SlotsFullError);
            } else {
                let (sender, receiver) = oneshot::channel();
                state.waiting.push_back(sender);
                Some(receiver)
            }
        };
        if let Some(receiver) = receiver.take() {
            // The sender only drops if the Slots is dropped while we wait;
            // treat that as taking the slot anyway rather than hanging.
            let _ = receiver.await;
        }
        let outcome = task().await;
        let mut state = self.state.lock().await;
        if let Some(next) = state.waiting.pop_front() {
            let _ = next.send(());
        } else {
            state.free += 1;
            debug_assert!(state.free <= self.size);
        }
        Ok(outcome)
    }
}

/// The machine-driven jobs that each hold tens of MiB at their caps: an
/// export page and one source's ingest. They take turns, so their peaks
/// never add up; the rest wait in arrival order.
pub static HEAVY_JOBS: std::sync::LazyLock<Arc<Slots>> =
    std::sync::LazyLock::new(|| Arc::new(Slots::new(1, usize::MAX)));

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[tokio::test]
    async fn at_most_size_run_at_once_in_arrival_order() {
        let slots = Arc::new(Slots::new(1, 10));
        let running = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut handles = Vec::new();
        for i in 0..5 {
            let slots = Arc::clone(&slots);
            let running = Arc::clone(&running);
            let peak = Arc::clone(&peak);
            let order = Arc::clone(&order);
            handles.push(tokio::spawn(async move {
                slots
                    .run(|| async {
                        let n = running.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(n, Ordering::SeqCst);
                        order.lock().await.push(i);
                        tokio::time::sleep(Duration::from_millis(5)).await;
                        running.fetch_sub(1, Ordering::SeqCst);
                    })
                    .await
                    .unwrap();
            }));
        }
        for handle in handles {
            handle.await.unwrap();
        }
        assert_eq!(peak.load(Ordering::SeqCst), 1);
        assert_eq!(*order.lock().await, vec![0, 1, 2, 3, 4]);
    }

    #[tokio::test]
    async fn past_a_full_wait_list_is_an_error() {
        let slots = Arc::new(Slots::new(1, 1));
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let s1 = started.clone();
        let r1 = release.clone();
        let slots1 = Arc::clone(&slots);
        let first = tokio::spawn(async move {
            slots1
                .run(|| async {
                    s1.notify_one();
                    r1.notified().await;
                })
                .await
        });
        started.notified().await;
        // One waiter fits: it queues behind the running task.
        let slots2 = Arc::clone(&slots);
        let second = tokio::spawn(async move { slots2.run(|| async {}).await });
        // Let the waiter enqueue before probing the list.
        tokio::time::sleep(Duration::from_millis(20)).await;
        // A third call now finds the wait list full and errors at once.
        let third = slots.run(|| async {}).await;
        assert_eq!(third, Err(SlotsFullError));
        release.notify_one();
        first.await.unwrap().unwrap();
        second.await.unwrap().unwrap();
    }
}
