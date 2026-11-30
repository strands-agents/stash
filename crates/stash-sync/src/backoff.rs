//! How long a stream waits before its writer sends the same group again, and
//! how many sends the group gets.

use std::time::Duration;

const MULTIPLIER: u32 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BackoffPolicy {
    pub base: Duration,
    pub max_delay: Duration,
    /// The sends a group gets before it goes to `terminal/`. With the default
    /// delays, the last one is at most about an hour after the first.
    pub max_attempts: u32,
}

impl Default for BackoffPolicy {
    fn default() -> Self {
        BackoffPolicy {
            base: Duration::from_secs(1),
            max_delay: Duration::from_secs(300),
            max_attempts: 16,
        }
    }
}

impl BackoffPolicy {
    /// Return a jittered delay capped at `max_delay`.
    pub fn delay_after(&self, attempts: u32) -> Duration {
        let exponent = attempts.saturating_sub(1).min(15);
        let ceiling = self
            .base
            .saturating_mul(MULTIPLIER.saturating_pow(exponent))
            .min(self.max_delay);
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

    fn ceiling(policy: &BackoffPolicy, attempts: u32) -> Duration {
        let exponent = attempts.saturating_sub(1).min(15);
        policy
            .base
            .saturating_mul(MULTIPLIER.saturating_pow(exponent))
            .min(policy.max_delay)
    }

    #[test]
    fn the_default_ladder_climbs_to_the_cap() {
        let policy = BackoffPolicy::default();
        let secs: Vec<u64> = (1..=8).map(|n| ceiling(&policy, n).as_secs()).collect();
        assert_eq!(secs, [1, 4, 16, 64, 256, 300, 300, 300]);
    }

    #[test]
    fn a_delay_never_exceeds_its_ceiling() {
        let policy = BackoffPolicy::default();
        for attempts in 1..=8 {
            for _ in 0..64 {
                assert!(policy.delay_after(attempts) <= ceiling(&policy, attempts));
            }
        }
    }

    #[test]
    fn the_cap_holds_far_past_the_last_attempt() {
        let policy = BackoffPolicy::default();
        assert_eq!(ceiling(&policy, 40), Duration::from_secs(300));
    }

    #[test]
    fn the_default_attempts_end_within_an_hour_of_the_first() {
        let policy = BackoffPolicy::default();
        let longest: Duration = (1..policy.max_attempts)
            .map(|attempts| ceiling(&policy, attempts))
            .sum();
        assert!(longest > Duration::from_secs(50 * 60), "{longest:?}");
        assert!(longest <= Duration::from_secs(60 * 60), "{longest:?}");
    }

    #[test]
    fn a_zero_base_yields_no_delay() {
        let policy = BackoffPolicy {
            base: Duration::ZERO,
            max_delay: Duration::from_secs(3600),
            ..BackoffPolicy::default()
        };
        assert_eq!(policy.delay_after(1), Duration::ZERO);
    }
}
