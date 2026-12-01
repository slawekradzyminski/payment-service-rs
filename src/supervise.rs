//! Background tasks that survive their own panics. A panic in a scheduled job or a long-running
//! task is caught, logged at ERROR (the panic hook in [`crate::logging`] has already logged the
//! message and location), and the task carries on after a backoff that doubles from
//! [`FIRST_BACKOFF`] to [`MAX_BACKOFF`] while the failures repeat. Without this, a panicking
//! `tokio` task would end silently while the health endpoint still answers UP.

use std::any::Any;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::time::Duration;

use futures_util::FutureExt;
use tokio::task::JoinSet;
use tokio::time::Instant;

pub const FIRST_BACKOFF: Duration = Duration::from_secs(1);
pub const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// A long-running task that ran this long before failing starts again from [`FIRST_BACKOFF`].
const HEALTHY_RUN: Duration = Duration::from_secs(60);

/// Doubling backoff for consecutive failures.
#[derive(Debug, Clone, Copy)]
pub struct Backoff {
    next: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            next: FIRST_BACKOFF,
        }
    }
}

impl Backoff {
    /// The delay before the next restart; each call doubles the following one up to the cap.
    pub fn next_delay(&mut self) -> Duration {
        let delay = self.next;
        self.next = self.next.saturating_mul(2).min(MAX_BACKOFF);
        delay
    }

    pub fn reset(&mut self) {
        self.next = FIRST_BACKOFF;
    }
}

/// The panic payload as text (`panic!` with a literal or a formatted message).
#[must_use]
pub fn panic_message(payload: &(dyn Any + Send)) -> &str {
    if let Some(text) = payload.downcast_ref::<&'static str>() {
        text
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text
    } else {
        "non-text panic payload"
    }
}

/// Runs `future`, turning a panic into `Err` with the panic message.
///
/// # Errors
/// The future panicked.
pub async fn catch<T>(future: impl Future<Output = T>) -> Result<T, String> {
    AssertUnwindSafe(future)
        .catch_unwind()
        .await
        .map_err(|payload| panic_message(payload.as_ref()).to_owned())
}

/// Runs `job` every `interval` after the previous run finished, first after one interval
/// (Spring's `@Scheduled(fixedDelay, initialDelay)`). A run that panics is logged and the
/// schedule goes on, after an extra backoff while the panics repeat.
pub fn every<F, Fut>(jobs: &mut JoinSet<()>, name: &'static str, interval: Duration, mut job: F)
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send,
{
    jobs.spawn(async move {
        let mut backoff = Backoff::default();
        loop {
            tokio::time::sleep(interval).await;
            match catch(job()).await {
                Ok(()) => backoff.reset(),
                Err(panic) => {
                    let delay = backoff.next_delay();
                    tracing::error!(
                        error = %panic,
                        "Background job '{name}' panicked; next run in {} s",
                        (interval + delay).as_secs()
                    );
                    tokio::time::sleep(delay).await;
                }
            }
        }
    });
}

/// Keeps a long-running task alive: whenever the future made by `task` ends or panics, it is
/// logged and started again after a backoff.
pub fn forever<F, Fut>(jobs: &mut JoinSet<()>, name: &'static str, mut task: F)
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send,
{
    jobs.spawn(async move {
        let mut backoff = Backoff::default();
        loop {
            let started = Instant::now();
            let outcome = catch(task()).await;
            if started.elapsed() >= HEALTHY_RUN {
                backoff.reset();
            }
            let delay = backoff.next_delay();
            match outcome {
                Ok(()) => tracing::warn!(
                    "Background task '{name}' ended unexpectedly; restarting in {} s",
                    delay.as_secs()
                ),
                Err(panic) => tracing::error!(
                    error = %panic,
                    "Background task '{name}' panicked; restarting in {} s",
                    delay.as_secs()
                ),
            }
            tokio::time::sleep(delay).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn the_backoff_doubles_up_to_the_cap_and_resets() {
        let mut backoff = Backoff::default();
        let delays: Vec<u64> = (0..8).map(|_| backoff.next_delay().as_secs()).collect();
        assert_eq!(delays, [1, 2, 4, 8, 16, 32, 60, 60]);
        backoff.reset();
        assert_eq!(backoff.next_delay(), FIRST_BACKOFF);
    }

    #[tokio::test]
    async fn a_panic_becomes_an_error_with_its_message() {
        assert_eq!(catch(async { 7 }).await, Ok(7));
        let formatted = catch(async {
            let n = 3;
            panic!("boom {n}");
        })
        .await;
        assert_eq!(formatted, Err::<(), _>("boom 3".to_owned()));
        assert_eq!(
            catch(async { panic!("literal") }).await,
            Err::<(), _>("literal".to_owned())
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_panicking_scheduled_job_keeps_running() {
        let runs = Arc::new(AtomicUsize::new(0));
        let mut jobs = JoinSet::new();
        let counter = runs.clone();
        every(&mut jobs, "test", Duration::from_secs(1), move || {
            let counter = counter.clone();
            async move {
                let run = counter.fetch_add(1, Ordering::SeqCst);
                assert!(!run.is_multiple_of(2), "every other run fails");
            }
        });
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert!(runs.load(Ordering::SeqCst) >= 5, "{runs:?}");
        jobs.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_long_running_task_is_restarted_after_a_panic() {
        let starts = Arc::new(AtomicUsize::new(0));
        let mut jobs = JoinSet::new();
        let counter = starts.clone();
        forever(&mut jobs, "test", move || {
            let counter = counter.clone();
            async move {
                assert!(counter.fetch_add(1, Ordering::SeqCst) >= 2, "crash");
                std::future::pending::<()>().await;
            }
        });
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(starts.load(Ordering::SeqCst), 3);
        jobs.shutdown().await;
    }

    #[test]
    fn panic_messages_of_every_payload_type() {
        let text: Box<dyn Any + Send> = Box::new("literal");
        assert_eq!(panic_message(text.as_ref()), "literal");
        let owned: Box<dyn Any + Send> = Box::new(String::from("owned"));
        assert_eq!(panic_message(owned.as_ref()), "owned");
        let other: Box<dyn Any + Send> = Box::new(42_u8);
        assert_eq!(panic_message(other.as_ref()), "non-text panic payload");
    }

    #[test]
    fn a_reset_in_the_middle_starts_over() {
        let mut backoff = Backoff::default();
        backoff.next_delay();
        backoff.next_delay();
        backoff.reset();
        let delays: Vec<u64> = (0..3).map(|_| backoff.next_delay().as_secs()).collect();
        assert_eq!(delays, [1, 2, 4]);
    }
}
