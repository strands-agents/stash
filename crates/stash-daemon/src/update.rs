//! The steps on disk of `stash update`. The registry runs them after it stops
//! the actor and the queue actor of the mount (`RegistryActor::update`). The
//! save of `config.toml` is the commit point: a daemon that stops before it
//! starts the old config, and one that stops after it starts the new config.
//! Each step before the save leaves files that the old config also reads,
//! other than the records files of the notes, which move just before the save
//! and go back when it fails.

use std::io;
use std::path::{Path, PathBuf};

use stash_backend::WriteBack;
use stash_config::{KindChange, UpdatePlan, WriterChange};
use stash_core::MountDir;
use stash_path::{MountRoot, PathSegment};
use stash_sync::Queue;

use crate::configuration::{self, Bindings};
use crate::home::StashHome;
use crate::sources;

/// The update of mount `name`, whose mount point is `mount_point`, from its
/// stored template `stored` with `bindings` to the template `new`, by `plan`.
/// Call it only while no actor and no queue actor of the mount runs. An error
/// before the save of `config.toml` leaves the stored config.
pub(crate) async fn apply(
    home: &StashHome,
    name: &str,
    mount_point: &Path,
    stored: &str,
    bindings: &Bindings,
    new: &str,
    plan: &UpdatePlan,
) -> Result<(), String> {
    let roots = changed_roots(home, name, stored, bindings, plan);
    let (home, name, new) = (home.clone(), name.to_owned(), new.to_owned());
    let (mount_point, writers) = (mount_point.to_path_buf(), plan.writers.clone());
    tokio::task::spawn_blocking(move || {
        apply_now(&home, &name, &mount_point, &roots, &writers, &new)
    })
    .await
    .unwrap_or_else(|error| Err(error.to_string()))
    .map_err(|error| format!("the update did not apply: {error}"))
}

fn apply_now(
    home: &StashHome,
    name: &str,
    mount_point: &Path,
    roots: &[MountRoot],
    writers: &[WriterChange],
    new: &str,
) -> Result<(), String> {
    let dir = MountDir {
        root: mount_point.to_path_buf(),
        manifest: home.mount_projection_file(name),
    };
    stash_core::remove_roots(&dir, name, roots)
        .map_err(|error| format!("could not remove the files of a source that changes: {error}"))?;
    let queue = Queue::new(home.mount_dir(name));
    let ends = queue
        .log_ends()
        .map_err(|error| format!("could not read the end of each log: {error}"))?;
    for WriterChange { writer, kinds } in writers {
        let ran = source_name(writer).and_then(|()| {
            if kinds.iter().all(|(_, change)| *change == KindChange::Start) {
                return stash_sync::start_writer_at(&queue, writer, &ends);
            }
            stash_sync::dequeue_failed(&queue, writer, &set_aside(kinds))
        });
        ran.map_err(|error| format!("the update of writer {writer:?} failed: {error}"))?;
    }
    // The records files move last, and go back when the save fails: with the
    // old config, a writer with no records file makes a second record of each
    // note at the old destination.
    let mut moved = Vec::new();
    let saved = dequeue_records(&queue, writers, &mut moved)
        .and_then(|()| configuration::save(home, name, new).map_err(|error| error.to_string()));
    if let Err(error) = saved {
        for (writer, at) in &moved {
            if let Err(back) = stash_sync::put_back_records(&queue, writer, at) {
                tracing::error!(
                    "mount {name:?}: could not put back the records file of writer {writer:?} \
                     from {}: {back}",
                    at.display()
                );
            }
        }
        return Err(error);
    }
    // After the commit point, so a failure only leaves a value that no
    // variable uses.
    if let Err(error) = drop_unused_bindings(home, name, new) {
        tracing::warn!("mount {name:?}: could not remove the unused bindings: {error}");
    }
    Ok(())
}

/// Move the records file of each writer of `writers` whose notes stop or
/// move into `dequeued/`, and add each one that moved to `moved`.
fn dequeue_records<'a>(
    queue: &Queue,
    writers: &'a [WriterChange],
    moved: &mut Vec<(&'a str, PathBuf)>,
) -> Result<(), String> {
    for WriterChange { writer, kinds } in writers {
        if !set_aside(kinds).contains(&WriteBack::Notes) {
            continue;
        }
        let at = stash_sync::dequeue_records(queue, writer).map_err(|error| {
            format!("could not set aside the records file of writer {writer:?}: {error}")
        })?;
        moved.extend(at.map(|at| (writer.as_str(), at)));
    }
    Ok(())
}

/// The kinds of `kinds` that stop or move. Their failed writes go to
/// `dequeued/`, because a redrive would send them to the new destination.
fn set_aside(kinds: &[(WriteBack, KindChange)]) -> Vec<WriteBack> {
    kinds
        .iter()
        .filter(|(_, change)| matches!(change, KindChange::Stop | KindChange::Move))
        .map(|(kind, _)| *kind)
        .collect()
}

/// The root of each source of the stored config whose read identity changes
/// in `plan`.
fn changed_roots(
    home: &StashHome,
    name: &str,
    stored: &str,
    bindings: &Bindings,
    plan: &UpdatePlan,
) -> Vec<MountRoot> {
    sources::roots_of(home, name, stored, bindings, &plan.read_changed)
        .into_iter()
        .map(|(_, root)| root)
        .collect()
}

/// Refuse a writer that is not a source name, so each step stays in the
/// folder of the mount.
fn source_name(writer: &str) -> io::Result<()> {
    PathSegment::new(writer)
        .map(drop)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))
}

/// Save the bindings of mount `name` without each variable that its config
/// `text` does not have.
fn drop_unused_bindings(home: &StashHome, name: &str, text: &str) -> Result<(), String> {
    let mut bindings =
        configuration::load_bindings(home, name).map_err(|error| error.to_string())?;
    let variables =
        configuration::binding_variables(home, name, text).map_err(|error| error.to_string())?;
    let bound = bindings.len();
    bindings.retain(|variable, _| variables.contains(variable));
    if bindings.len() < bound {
        configuration::save_bindings(home, name, &bindings).map_err(|error| error.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use stash_config::CliOverrides;

    #[test]
    fn a_template_whose_read_keys_change_has_the_files_of_its_source_removed() {
        let root =
            std::env::temp_dir().join(format!("stash-update-template-{}", std::process::id()));
        let home = StashHome::new(root.join("data")).unwrap();
        let source = |namespaces: &str| {
            format!(
                "version = 1\nmount_point = \"/tmp/stash\"\n\n[sources.team]\n\
                 kind = \"agentcore-memory\"\narn = \"${{arn}}\"\n\
                 auth = {{ sigv4 = {{}} }}\nnamespaces = [{namespaces:?}]\n"
            )
        };
        let (stored, new) = (source("/a/*"), source("/b/*"));
        let plan =
            stash_config::update_plan(&stored, &new, &Bindings::new(), &CliOverrides::default())
                .unwrap();

        let roots = changed_roots(&home, "team", &stored, &Bindings::new(), &plan);

        let _ = std::fs::remove_dir_all(&root);
        let team = sources::root("agentcore-memory", &PathSegment::new("team").unwrap());
        assert_eq!(
            roots,
            [team],
            "the template keeps the files of the config that served before it"
        );
    }

    #[test]
    fn the_failed_writes_of_a_kind_that_stops_or_moves_are_set_aside() {
        use KindChange::{Move, Same, Start, Stop};
        use WriteBack::{Notes, Trajectory};

        assert_eq!(set_aside(&[(Trajectory, Same), (Notes, Move)]), [Notes]);
        assert_eq!(
            set_aside(&[(Trajectory, Stop), (Notes, Stop)]),
            [Trajectory, Notes]
        );
        assert_eq!(set_aside(&[(Trajectory, Same), (Notes, Start)]), []);
    }
}
