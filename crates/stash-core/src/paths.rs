use std::io;
use std::path::{Component, Path, PathBuf};

/// The most symbolic links that one [`canonical`] follows, as the `ELOOP`
/// limit of Linux.
const MAX_LINKS: usize = 40;

/// `canonicalize` for a path that need not exist yet: the path that the OS
/// gives after Stash makes the missing directories. Each part resolves in
/// order, as the OS resolves it, so a `..` after a symlink goes to the parent
/// of its target, also of a target that does not exist yet. A part that does
/// not exist stays as written.
pub fn canonical(path: &Path) -> io::Result<PathBuf> {
    resolve(path, &mut 0)
}

fn resolve(path: &Path, links: &mut usize) -> io::Result<PathBuf> {
    let mut resolved = PathBuf::new();
    for component in std::path::absolute(path)?.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(name) => {
                resolved.push(name);
                if resolved.is_symlink() {
                    *links += 1;
                    if *links > MAX_LINKS {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!(
                                "{} goes through more than {MAX_LINKS} symbolic links",
                                path.display()
                            ),
                        ));
                    }
                    let target = std::fs::read_link(&resolved)?;
                    resolved.pop();
                    resolved = resolve(&resolved.join(target), links)?;
                }
            }
            other => resolved.push(other),
        }
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicU64, Ordering};

    use proptest::prelude::*;

    use super::*;

    /// A new scratch directory, removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("stash-paths-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Scratch(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_link_to_a_folder_that_the_path_makes_resolves_to_that_folder() {
        let scratch = Scratch::new();
        symlink("later", scratch.0.join("link")).unwrap();
        let path = scratch.0.join("later/../link/foo");

        let resolved = canonical(&path).unwrap();

        fs::create_dir_all(&path).unwrap();
        assert_eq!(resolved, fs::canonicalize(&path).unwrap());
    }

    #[test]
    fn a_loop_of_links_is_an_error() {
        let scratch = Scratch::new();
        symlink("missing/../link", scratch.0.join("link")).unwrap();

        let looped = canonical(&scratch.0.join("link/foo")).expect_err("the link names itself");

        assert!(looped.to_string().contains("symbolic links"), "{looped}");
    }

    #[test]
    fn a_parent_after_a_symlink_is_the_parent_of_its_target() {
        let scratch = Scratch::new();
        let (elsewhere, home) = (scratch.0.join("elsewhere"), scratch.0.join("home"));
        fs::create_dir_all(home.join("mounts")).unwrap();
        fs::create_dir_all(&elsewhere).unwrap();
        symlink(home.join("mounts"), elsewhere.join("link")).unwrap();

        assert_eq!(
            canonical(&elsewhere.join("link/../mounts/foo")).unwrap(),
            fs::canonicalize(&home).unwrap().join("mounts/foo")
        );
    }

    /// Where each generated link can be, what it can be called, and where it
    /// can point. `@` is the top of the tree.
    const PLACES: [&str; 2] = ["", "a"];
    const NAMES: [&str; 2] = ["l", "m"];
    const TARGETS: [&str; 7] = ["a", "a/b", "..", "../a", "b", "missing", "@/a/b"];
    const PARTS: [&str; 7] = [".", "..", "a", "b", "l", "m", "new"];

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        #[test]
        fn canonical_equals_the_real_path_after_the_directories_are_made(
            links in prop::collection::vec(
                (0..PLACES.len(), 0..NAMES.len(), 0..TARGETS.len()),
                0..4,
            ),
            parts in prop::collection::vec(0..PARTS.len(), 1..7),
        ) {
            let scratch = Scratch::new();
            // Deeper than the most `..` that a path can climb, so that each
            // directory that a path makes is in the scratch directory.
            let top = scratch.0.join("1/2/3/4/5/6/top");
            fs::create_dir_all(top.join("a/b")).unwrap();
            for (place, name, target) in links {
                let target = TARGETS[target].replace('@', top.to_str().unwrap());
                // A link that is already there keeps its first target.
                let _ = symlink(target, top.join(PLACES[place]).join(NAMES[name]));
            }
            let path = top.join(parts.iter().map(|part| PARTS[*part]).collect::<Vec<_>>().join("/"));

            let resolved = canonical(&path);

            if fs::create_dir_all(&path).is_ok() {
                prop_assert_eq!(resolved.ok(), fs::canonicalize(&path).ok(), "{}", path.display());
            }
        }
    }

    #[test]
    fn equivalent_spellings_of_one_directory_resolve_alike() {
        let root = std::env::temp_dir().join("stash-normalize/absent");
        assert_eq!(
            canonical(&root).unwrap(),
            canonical(&root.join(".")).unwrap()
        );
        assert_eq!(
            canonical(&root).unwrap(),
            canonical(&root.join("child/..")).unwrap()
        );
        assert_ne!(
            canonical(&root).unwrap(),
            canonical(&root.join("other")).unwrap()
        );
    }
}
