//! In-process retry for one backend call.
//!
//! `Mounted` applies the default [`RetryPolicy`] around each call to a kind, so
//! every operation — reads and the write path alike — is retried there.
//! A kind whose one call reads many items, such as a listing that downloads
//! each object, may also retry one item with the same policy, so that a
//! failure that one retry fixes reads no other item again. When the item still
//! fails, its call fails, and `Mounted` retries the whole call: up to the
//! square of the attempts for that item. Whether a failure is worth retrying is
//! [`BackendError::is_transient`]'s call, never the caller's.
//!
//! [`BackendError::is_transient`]: crate::BackendError::is_transient

use std::future::Future;
use std::time::Duration;

use tokio::time::{Instant, sleep};

use crate::error::Result;

/// The limit on one attempt of a call that its transport can bound. A healthy
/// call to AgentCore Memory answers in well under a second, so an attempt that
/// reaches this limit has lost its connection, and a new attempt is faster.
pub const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Total attempts, including the first. `1` disables retrying.
    pub max_attempts: u32,
    /// Base delay; attempt *n* samples uniformly from `[0, base * 2^(n-1)]`.
    pub base: Duration,
    /// Ceiling on any single delay.
    pub max_delay: Duration,
    /// Wall-clock ceiling across all attempts, the time spent in the calls
    /// themselves included: a call that already took the whole budget is not
    /// retried.
    pub budget: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        RetryPolicy {
            max_attempts: 3,
            base: Duration::from_millis(200),
            max_delay: Duration::from_secs(5),
            // Room for one more attempt after an SDK attempt that timed out at
            // `ATTEMPT_TIMEOUT`.
            budget: ATTEMPT_TIMEOUT.saturating_mul(2),
        }
    }
}

impl RetryPolicy {
    /// Run `op`, retrying transient failures until it succeeds, fails terminally,
    /// or runs out of attempts or budget. The last error is returned as-is.
    pub async fn run<T, F, Fut>(&self, mut op: F) -> Result<T>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let started = Instant::now();
        let mut attempt = 1;

        loop {
            let err = match op().await {
                Ok(value) => return Ok(value),
                Err(err) => err,
            };
            if err.is_terminal() || attempt >= self.max_attempts {
                return Err(err);
            }

            let delay = self.delay_for(attempt);
            if started.elapsed() + delay >= self.budget {
                return Err(err);
            }

            sleep(delay).await;
            attempt += 1;
        }
    }

    /// Full jitter: uniform over `[0, base * 2^(attempt-1)]`, capped.
    pub fn delay_for(&self, attempt: u32) -> Duration {
        let shift = attempt.saturating_sub(1).min(31);
        let ceiling = self.base.saturating_mul(1u32 << shift).min(self.max_delay);
        let nanos = u64::try_from(ceiling.as_nanos()).unwrap_or(u64::MAX);
        if nanos == 0 {
            return Duration::ZERO;
        }
        Duration::from_nanos(fastrand::u64(0..=nanos))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::BackendError;
    use std::sync::atomic::{AtomicU32, Ordering};

    // Every async test runs on paused time: sleeps resolve instantly and advance
    // the clock, so backoff and budget are observable without waiting.

    fn policy() -> RetryPolicy {
        RetryPolicy {
            max_attempts: 4,
            base: Duration::from_millis(200),
            max_delay: Duration::from_secs(5),
            budget: Duration::from_secs(30),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn success_on_first_attempt_never_sleeps() {
        let started = Instant::now();
        let calls = AtomicU32::new(0);

        let got: u32 = policy()
            .run(|| {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Ok(7) }
            })
            .await
            .unwrap();

        assert_eq!(got, 7);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(started.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn transient_failure_is_retried_then_succeeds() {
        let calls = AtomicU32::new(0);

        let got: u32 = policy()
            .run(|| {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                async move {
                    if n < 2 {
                        Err(BackendError::throttled())
                    } else {
                        Ok(42)
                    }
                }
            })
            .await
            .unwrap();

        assert_eq!(got, 42);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn terminal_failure_is_not_retried() {
        // Retrying an AccessDenied cannot succeed; it only delays the caller.
        let started = Instant::now();
        let calls = AtomicU32::new(0);

        let result: Result<u32> = policy()
            .run(|| {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Err(BackendError::access_denied()) }
            })
            .await;

        assert_eq!(result.unwrap_err(), BackendError::access_denied());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(started.elapsed(), Duration::ZERO, "no backoff was slept");
    }

    #[tokio::test(start_paused = true)]
    async fn attempts_are_capped() {
        let calls = AtomicU32::new(0);

        let result: Result<u32> = policy()
            .run(|| {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Err(BackendError::throttled()) }
            })
            .await;

        assert_eq!(result.unwrap_err(), BackendError::throttled());
        assert_eq!(
            calls.load(Ordering::SeqCst),
            4,
            "max_attempts includes the first"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn budget_stops_retrying_before_sleeping_past_it() {
        let tight = RetryPolicy {
            max_attempts: 100,
            base: Duration::from_secs(1),
            max_delay: Duration::from_secs(10),
            budget: Duration::from_secs(2),
        };
        let started = Instant::now();
        let calls = AtomicU32::new(0);

        let result: Result<u32> = tight
            .run(|| {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Err(BackendError::throttled()) }
            })
            .await;

        assert!(result.is_err());
        assert!(
            calls.load(Ordering::SeqCst) < 100,
            "the budget, not max_attempts, must be what stops it"
        );
        assert!(
            started.elapsed() < tight.budget,
            "slept {:?}, past the {:?} budget",
            started.elapsed(),
            tight.budget
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_call_that_used_up_the_budget_is_not_retried() {
        // The budget bounds the whole operation, not only the sleeps: a request
        // that timed out after the full budget must not start another.
        let calls = AtomicU32::new(0);
        let policy = RetryPolicy::default();

        let result: Result<u32> = policy
            .run(|| {
                calls.fetch_add(1, Ordering::SeqCst);
                async move {
                    sleep(policy.budget).await;
                    Err(BackendError::timeout())
                }
            })
            .await;

        assert_eq!(result.unwrap_err(), BackendError::timeout());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn jitter_stays_within_the_capped_ceiling() {
        let p = policy();
        for attempt in 1..=10 {
            let ceiling = p.base.saturating_mul(1 << (attempt - 1)).min(p.max_delay);
            for _ in 0..64 {
                let d = p.delay_for(attempt);
                assert!(d <= ceiling, "attempt {attempt}: {d:?} exceeds {ceiling:?}");
            }
        }
    }

    #[test]
    fn jitter_can_sample_below_the_ceiling() {
        // Full jitter's whole point: two clients throttled together must not
        // pick the same delay. A constant would defeat it.
        let p = policy();
        let ceiling = p.base.saturating_mul(1 << 3).min(p.max_delay);
        assert!(
            (0..256).any(|_| p.delay_for(4) < ceiling),
            "delays are not jittered"
        );
    }

    #[test]
    fn large_attempt_counts_do_not_overflow() {
        // A caller with max_attempts in the hundreds must not shift past u32 or
        // overflow the `base * 2^n` multiply. Saturating at `max_delay` is the
        // whole contract here — the value is random, so it cannot be compared to
        // another sample.
        let p = policy();
        for attempt in [32, 64, 1_000, u32::MAX] {
            assert!(
                p.delay_for(attempt) <= p.max_delay,
                "attempt {attempt} exceeded the cap"
            );
        }
    }

    /// One attempt that hangs until `ATTEMPT_TIMEOUT`, as a stalled connection does.
    async fn timed_out<T>() -> Result<T> {
        sleep(ATTEMPT_TIMEOUT).await;
        Err(BackendError::timeout())
    }

    #[tokio::test(start_paused = true)]
    async fn the_default_policy_tries_again_after_an_attempt_that_timed_out() {
        let calls = AtomicU32::new(0);

        let got: u32 = RetryPolicy::default()
            .run(|| {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                async move { if n == 0 { timed_out().await } else { Ok(7) } }
            })
            .await
            .unwrap();

        assert_eq!(got, 7);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn the_default_policy_stops_after_two_timed_out_attempts() {
        let calls = AtomicU32::new(0);

        let result: Result<u32> = RetryPolicy::default()
            .run(|| {
                calls.fetch_add(1, Ordering::SeqCst);
                timed_out()
            })
            .await;

        assert_eq!(result.unwrap_err(), BackendError::timeout());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
}
