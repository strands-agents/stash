//! `create` and `bind` return before the mount serves, so a test that needs a
//! serving mount waits for it here.

use std::io;
use std::time::{Duration, Instant};

/// The `status` text of mount `name` when it shows `state: ready`. `run`
/// runs the CLI with the environment of the test.
pub fn await_ready(
    run: impl Fn(&[&str]) -> io::Result<(i32, String)>,
    name: &str,
) -> io::Result<String> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let (code, text) = run(&["status", name])?;
        if code == 0 && text.lines().any(|line| line.trim() == "state: ready") {
            return Ok(text);
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "mount {name:?} is not ready after 30s:\n{text}"
            )));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}
