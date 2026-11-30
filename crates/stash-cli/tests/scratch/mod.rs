use std::path::PathBuf;

/// A folder that goes away when the test ends, also when an assertion fails.
pub struct Removed(pub PathBuf);

impl Drop for Removed {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
