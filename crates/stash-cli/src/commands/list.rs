//! Listing the daemon-owned projections.
use stash_daemon::{ControlClient, ControlError, home::StashHome};

pub fn run(home: &StashHome) -> i32 {
    match ControlClient::new(home.control_socket()).list_mounts() {
        Ok(mounts) => {
            print_mount_table(&mounts);
            0
        }
        Err(ControlError::NoDaemon(_)) => {
            outln!("no mounts (daemon not running)");
            0
        }
        Err(error) => {
            tracing::error!("{error}");
            1
        }
    }
}

use crate::output::{DIM, outln, state_style};
use stash_daemon::control::MountResponse;

fn print_mount_table(mounts: &[MountResponse]) {
    let rows: Vec<[String; 4]> = mounts
        .iter()
        .map(|m| {
            [
                m.name.clone(),
                m.mount_point.clone(),
                m.state.to_string(),
                format_uptime(m.uptime_seconds),
            ]
        })
        .collect();

    const HEADERS: [&str; 4] = ["NAME", "MOUNT POINT", "STATE", "UPTIME"];
    let mut widths = HEADERS.map(str::len);
    for row in &rows {
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max(cell.len());
        }
    }

    // Two-space gutter between columns; the last column is not padded.
    let [w0, w1, w2, _] = widths;
    let [name, mount_point, state, uptime] = HEADERS;
    outln!("{DIM}{name:<w0$}  {mount_point:<w1$}  {state:<w2$}  {uptime}{DIM:#}");
    for ([name, mount_point, state, uptime], mount) in rows.iter().zip(mounts) {
        let style = state_style(mount.state);
        outln!("{name:<w0$}  {mount_point:<w1$}  {style}{state:<w2$}{style:#}  {uptime}");
    }
}

/// Compact, coarse uptime: the two largest non-zero units (`3d4h`, `5m12s`,
/// `8s`). Precision below seconds is noise for an `ls` view.
pub(super) fn format_uptime(seconds: f64) -> String {
    let total = seconds.max(0.0) as u64;
    let (d, h, m, s) = (
        total / 86_400,
        total / 3_600 % 24,
        total / 60 % 60,
        total % 60,
    );
    match (d, h, m, s) {
        (0, 0, 0, s) => format!("{s}s"),
        (0, 0, m, s) => format!("{m}m{s}s"),
        (0, h, m, _) => format!("{h}h{m}m"),
        (d, h, _, _) => format!("{d}d{h}h"),
    }
}

#[cfg(test)]
mod tests {
    use super::format_uptime;

    #[test]
    fn uptime_shows_the_two_largest_nonzero_units() {
        assert_eq!(format_uptime(0.0), "0s");
        assert_eq!(format_uptime(8.9), "8s"); // sub-second truncates, never rounds up
        assert_eq!(format_uptime(72.0), "1m12s");
        assert_eq!(format_uptime(3600.0), "1h0m");
        assert_eq!(format_uptime(3600.0 + 25.0 * 60.0), "1h25m");
        assert_eq!(format_uptime(86_400.0 + 4.0 * 3600.0), "1d4h");
    }

    #[test]
    fn a_negative_uptime_from_a_clock_skew_does_not_panic() {
        assert_eq!(format_uptime(-5.0), "0s");
    }
}
