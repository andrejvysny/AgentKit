//! What the two durable budgets ([`crate::budget`] and
//! [`crate::workspace_budget`]) share: counts saved in blocks ahead of
//! their use, a window kept when its length changes, and disk writes made
//! off the async threads.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{Mutex, MutexGuard};

/// Most bytes one save reserves ahead of their use.
const BLOCK_MAX: u64 = 1 << 20;
/// A block is at most this part of its budget, so a crash cannot cost a
/// small budget much, and a tiny one is counted byte by byte.
const BLOCKS_MIN: u64 = 64;

/// The count to save before `used` of `limit` bytes are spent: `used`
/// rounded up to a whole block, never over the limit. After a crash the
/// saved count is the used one, so less than a block is lost.
pub(crate) fn reserved(limit: u64, used: u64) -> u64 {
    let block = (limit / BLOCKS_MIN).clamp(1, BLOCK_MAX);
    used.div_ceil(block).saturating_mul(block).min(limit)
}

/// The length of a budget window in milliseconds, at least one.
pub(crate) fn window_ms(window: Duration) -> i64 {
    i64::try_from(window.as_millis()).unwrap_or(i64::MAX).max(1)
}

/// The window of `to_ms` a count of window `index` of `from_ms` (positive)
/// belongs to once the window length changed: the one holding the old
/// window's last moment, so the count is never dropped earlier than before.
pub(crate) fn carried(from_ms: i64, index: i64, to_ms: i64) -> i64 {
    let last = (i128::from(index) + 1) * i128::from(from_ms) - 1;
    i64::try_from(last.div_euclid(i128::from(to_ms))).unwrap_or(i64::MAX)
}

/// A budget whose changes may write its file.
pub(crate) struct Offload<T>(Arc<Mutex<T>>);

impl<T: Send + 'static> Offload<T> {
    pub(crate) fn new(budget: T) -> Self {
        Self(Arc::new(Mutex::new(budget)))
    }

    /// The budget, once no change is running.
    pub(crate) async fn lock(&self) -> MutexGuard<'_, T> {
        self.0.lock().await
    }

    /// Run `change` under the lock: here, or on a blocking thread when
    /// `writes` says it will write the file. There it runs to its end and
    /// keeps the lock even if the caller is dropped, so a count is never
    /// behind its file. `None` when that thread failed.
    pub(crate) async fn run<R: Send + 'static>(
        &self,
        writes: impl FnOnce(&mut T) -> bool,
        change: impl FnOnce(&mut T) -> R + Send + 'static,
    ) -> Option<R> {
        let mut budget = self.0.clone().lock_owned().await;
        if !writes(&mut budget) {
            return Some(change(&mut budget));
        }
        tokio::task::spawn_blocking(move || change(&mut budget))
            .await
            .ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reservation_is_a_block_ahead_and_never_over_the_limit() {
        const LARGE: u64 = 1 << 34;
        assert_eq!(reserved(LARGE, 1), BLOCK_MAX);
        assert_eq!(reserved(LARGE, BLOCK_MAX), BLOCK_MAX);
        assert_eq!(reserved(LARGE, BLOCK_MAX + 1), 2 * BLOCK_MAX);
        assert_eq!(reserved(LARGE + 5, LARGE + 1), LARGE + 5);
        assert_eq!(reserved(u64::MAX, u64::MAX), u64::MAX);
        for used in 0..=20 {
            assert_eq!(reserved(20, used), used, "a small budget is exact");
        }
    }

    #[test]
    fn a_carried_count_is_never_dropped_before_its_old_window_ends() {
        const HOUR: i64 = 3_600_000;
        const DAY: i64 = 24 * HOUR;
        assert_eq!(carried(DAY, 7, DAY), 7);
        assert_eq!(carried(DAY, 7, HOUR), 7 * 24 + 23, "the day's last hour");
        assert_eq!(carried(HOUR, 7 * 24 + 3, DAY), 7);
        assert_eq!(carried(DAY, -1, HOUR), -1);
        assert_eq!(carried(i64::MAX, i64::MAX, 1), i64::MAX);
        for (from, to) in [(DAY, HOUR), (HOUR, DAY), (7_000, 3_000), (3_000, 7_000)] {
            for index in [-3, 0, 1, 11] {
                let kept_until = (carried(from, index, to) + 1) * to;
                assert!(kept_until >= (index + 1) * from, "{from} {to} {index}");
            }
        }
    }

    #[tokio::test]
    async fn a_write_leaves_the_async_thread_and_outlives_its_caller() {
        let here = std::thread::current().id();
        let count = Offload::new(0_u32);
        let ran_on = |_: &mut u32| std::thread::current().id();
        assert_eq!(count.run(|_| false, ran_on).await, Some(here));
        assert_ne!(count.run(|_| true, ran_on).await, Some(here));

        let (started, running) = tokio::sync::oneshot::channel();
        let (finish, wait) = std::sync::mpsc::channel::<()>();
        let write = count.run(
            |_| true,
            move |count| {
                let _ = started.send(());
                let _ = wait.recv();
                *count = 7;
            },
        );
        tokio::select! {
            _ = write => panic!("the write ended by itself"),
            started = running => started.expect("the write starts"),
        }
        assert!(count.0.try_lock().is_err(), "the dropped caller's write");
        finish.send(()).expect("the write still runs");
        assert_eq!(*count.lock().await, 7);
    }
}
