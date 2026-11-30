/// `refresh_interval_seconds`: no record is fetched again.
pub const REFRESH_INTERVAL_SECONDS: u64 = 0;

/// `expiry_interval_seconds`: no file leaves by its age.
pub const EXPIRY_INTERVAL_SECONDS: u64 = 0;

/// `cache_max_bytes` — 1 GiB.
pub const CACHE_MAX_BYTES: u64 = 1024 * 1024 * 1024;

/// The least that `cache_max_bytes` may be: 10 MB.
pub const CACHE_MAX_BYTES_MIN: u64 = 10_000_000;

/// `telemetry.export.timeout_seconds`.
pub const TELEMETRY_TIMEOUT_SECONDS: u64 = 10;

/// The most that `telemetry.export.timeout_seconds` may be: the post runs
/// on the reader thread of the metrics, so a long wait would hold the next one.
pub const TELEMETRY_TIMEOUT_SECONDS_MAX: u64 = 120;
