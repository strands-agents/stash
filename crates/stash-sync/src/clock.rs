use std::time::{SystemTime, UNIX_EPOCH};

/// Absolute wall-clock time, epoch-relative.
pub trait WallClock: Send + Sync {
    /// Seconds since the Unix epoch — event timestamps, `received_ts`.
    fn unix_secs(&self) -> f64;
    /// Nanoseconds since the Unix epoch — pending/failed filename sequencing
    /// (files sort lexically by this prefix, preserving arrival order).
    fn unix_nanos(&self) -> u128;
}

/// The real system clock.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl WallClock for SystemClock {
    fn unix_secs(&self) -> f64 {
        since_epoch().as_secs_f64()
    }
    fn unix_nanos(&self) -> u128 {
        since_epoch().as_nanos()
    }
}

fn since_epoch() -> std::time::Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(std::time::Duration::ZERO)
}

/// A clock frozen at a fixed instant, for deterministic tests across the crate.
#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub struct FixedClock {
    pub nanos: u128,
}

#[cfg(test)]
impl WallClock for FixedClock {
    fn unix_secs(&self) -> f64 {
        self.nanos as f64 / 1_000_000_000.0
    }
    fn unix_nanos(&self) -> u128 {
        self.nanos
    }
}
