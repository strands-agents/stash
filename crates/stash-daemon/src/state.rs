//! `daemon.state`: which mounts exist, and which workspace is attached to which
//! mount. A `config.toml` says how a mount is configured. This file says which
//! mounts the daemon restores when it starts, so a config that a person left in
//! `mounts/` does not become a mount by itself. The registry actor is the only
//! writer.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use stash_sync::Harness;

use crate::control::AttachedWorkspace;
use crate::home::StashHome;

const VERSION: u32 = 1;

/// Where the agent sessions of one workspace write back.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceRoute {
    pub mount: String,
    /// The harnesses that `attach` wired there, for `delete` to remove.
    pub harnesses: Vec<Harness>,
    /// Unix seconds. The mount sends only the transcript entries written from
    /// this time on.
    pub attached_at: u64,
}

/// What an attach covers: one workspace directory, or each session
/// (`attach --global`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Global,
    /// A canonical directory.
    Workspace(PathBuf),
}

impl std::fmt::Display for Scope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Scope::Global => f.write_str("global"),
            Scope::Workspace(path) => path.display().fmt(f),
        }
    }
}

/// The route of each attach.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Routes {
    /// Keyed by canonical workspace path.
    pub(crate) workspaces: BTreeMap<PathBuf, WorkspaceRoute>,
    /// The route of `attach --global`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) global: Option<WorkspaceRoute>,
}

impl Routes {
    pub(crate) fn get(&self, scope: &Scope) -> Option<&WorkspaceRoute> {
        match scope {
            Scope::Global => self.global.as_ref(),
            Scope::Workspace(path) => self.workspaces.get(path),
        }
    }

    /// Each route, with what it covers.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (Scope, &WorkspaceRoute)> {
        let workspaces = self
            .workspaces
            .iter()
            .map(|(path, route)| (Scope::Workspace(path.clone()), route));
        workspaces.chain(self.global.iter().map(|route| (Scope::Global, route)))
    }

    /// Forget each route of mount `name`.
    pub(crate) fn forget(&mut self, name: &str) {
        self.workspaces.retain(|_, route| route.mount != name);
        if self
            .global
            .as_ref()
            .is_some_and(|route| route.mount == name)
        {
            self.global = None;
        }
    }

    /// The attach time of the most specific route of `mount` that holds
    /// `cwd`, which is canonical. The global route holds each `cwd`, and each
    /// workspace route is more specific than it.
    pub(crate) fn attached_since(&self, mount: &str, cwd: &Path) -> Option<u64> {
        self.workspaces
            .iter()
            .filter(|(workspace, route)| route.mount == mount && cwd.starts_with(workspace))
            .max_by_key(|(workspace, _)| workspace.components().count())
            .map(|(_, route)| route)
            .or(self.global.as_ref().filter(|route| route.mount == mount))
            .map(|route| route.attached_at)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct MountRecord {
    /// A mount whose config cannot be read still claims this directory.
    pub(crate) mount_point: PathBuf,
    /// The delete of the mount passed its last count. The next daemon
    /// finishes the delete, and does not serve the mount.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) removing: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DaemonState {
    version: u32,
    pub(crate) mounts: BTreeMap<String, MountRecord>,
    #[serde(flatten)]
    pub(crate) routes: Routes,
}

impl Default for DaemonState {
    fn default() -> Self {
        DaemonState {
            version: VERSION,
            mounts: BTreeMap::new(),
            routes: Routes::default(),
        }
    }
}

impl DaemonState {
    /// The state on disk, or an empty one when there is no file. A file that
    /// does not parse, or that has another version, is an error, because an
    /// empty state would forget each mount and each attach.
    pub(crate) fn load(home: &StashHome) -> Result<Self, String> {
        let path = home.daemon_state();
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(format!("could not read {}: {error}", path.display())),
        };
        let state: DaemonState = serde_json::from_slice(&bytes).map_err(|error| {
            format!(
                "{} does not parse: {error}. To recover, move the file away and run \
                 `stash daemon start`. Then run `stash create NAME --config {}` for each \
                 mount, and `stash attach NAME DIR` for each workspace",
                path.display(),
                home.mounts_dir().join("NAME").join("config.toml").display()
            )
        })?;
        if state.version != VERSION {
            return Err(format!(
                "{} has version {}, and this daemon reads version {VERSION}",
                path.display(),
                state.version
            ));
        }
        Ok(state)
    }

    pub(crate) fn save(&self, home: &StashHome) -> Result<(), String> {
        let path = home.daemon_state();
        let bytes = serde_json::to_vec_pretty(self).map_err(|error| error.to_string())?;
        stash_persistence::write_atomic(&path, &bytes)
            .map_err(|error| format!("could not write {}: {error}", path.display()))
    }
}

/// The scopes that `routes` attaches to mount `name`.
pub(crate) fn attached_in(routes: &Routes, name: &str) -> Vec<AttachedWorkspace> {
    routes
        .iter()
        .filter(|(_, route)| route.mount == name)
        .map(|(scope, route)| AttachedWorkspace {
            scope,
            harnesses: route.harnesses.clone(),
        })
        .collect()
}

/// The workspaces attached to mount `name`, from `daemon.state` of `home`.
/// `None` when the file records no such mount, or records that a delete
/// removes it. A command reads the file; only the registry writes it.
pub fn recorded_mount(
    home: &StashHome,
    name: &str,
) -> Result<Option<Vec<AttachedWorkspace>>, String> {
    let state = DaemonState::load(home)?;
    let recorded = state
        .mounts
        .get(name)
        .is_some_and(|record| !record.removing);
    Ok(recorded.then(|| attached_in(&state.routes, name)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home(tag: &str) -> StashHome {
        let root = std::env::temp_dir().join(format!("stash-state-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        StashHome::new(root).unwrap()
    }

    fn route(mount: &str, attached_at: u64) -> WorkspaceRoute {
        WorkspaceRoute {
            mount: mount.into(),
            harnesses: vec![Harness::Claude],
            attached_at,
        }
    }

    #[test]
    fn a_saved_state_loads_back_and_no_file_is_an_empty_state() {
        let home = home("roundtrip");
        assert_eq!(DaemonState::load(&home), Ok(DaemonState::default()));
        let mut state = DaemonState::default();
        state.mounts.insert(
            "team".into(),
            MountRecord {
                mount_point: "/mnt/team".into(),
                removing: false,
            },
        );
        state.mounts.insert(
            "old".into(),
            MountRecord {
                mount_point: "/mnt/old".into(),
                removing: true,
            },
        );
        state
            .routes
            .workspaces
            .insert("/w".into(), route("team", 7));
        state.routes.global = Some(route("old", 8));
        state.save(&home).unwrap();
        assert_eq!(DaemonState::load(&home), Ok(state));
        std::fs::remove_dir_all(home.root()).unwrap();
    }

    #[test]
    fn a_command_reads_a_recorded_mount_with_its_workspaces_and_not_one_that_a_delete_removes() {
        let home = home("recorded");
        let record = |removing| MountRecord {
            mount_point: "/mnt".into(),
            removing,
        };
        let mut state = DaemonState::default();
        state.mounts.insert("team".into(), record(false));
        state.mounts.insert("old".into(), record(true));
        state
            .routes
            .workspaces
            .insert("/w".into(), route("team", 7));
        state
            .routes
            .workspaces
            .insert("/v".into(), route("other", 7));
        state.save(&home).unwrap();

        let read = ["team", "old", "none"].map(|name| recorded_mount(&home, name));

        std::fs::remove_dir_all(home.root()).unwrap();
        let team = AttachedWorkspace {
            scope: Scope::Workspace("/w".into()),
            harnesses: vec![Harness::Claude],
        };
        assert_eq!(read, [Ok(Some(vec![team])), Ok(None), Ok(None)]);
    }

    #[test]
    fn an_unreadable_or_future_daemon_state_is_an_error_not_an_empty_state() {
        let home = home("unreadable");
        std::fs::create_dir_all(home.root()).unwrap();
        std::fs::write(home.daemon_state(), b"not json").unwrap();
        assert!(DaemonState::load(&home).is_err());
        std::fs::write(
            home.daemon_state(),
            br#"{"version":2,"mounts":{},"workspaces":{}}"#,
        )
        .unwrap();
        let error = DaemonState::load(&home).unwrap_err();
        assert!(error.contains("version 2"), "{error}");
        std::fs::remove_dir_all(home.root()).unwrap();
    }

    #[test]
    fn a_daemon_state_that_does_not_parse_names_the_file_and_how_to_recover() {
        let home = home("recover");
        std::fs::create_dir_all(home.root()).unwrap();
        std::fs::write(home.daemon_state(), b"").unwrap();

        let error = DaemonState::load(&home).unwrap_err();

        let config = home.mounts_dir().join("NAME").join("config.toml");
        assert!(
            error.starts_with(&format!("{} does not parse", home.daemon_state().display())),
            "{error}"
        );
        assert!(error.contains("stash daemon start"), "{error}");
        assert!(
            error.contains(&format!("stash create NAME --config {}", config.display())),
            "{error}"
        );
        assert!(error.contains("stash attach NAME DIR"), "{error}");
        std::fs::remove_dir_all(home.root()).unwrap();
    }

    #[test]
    fn the_attach_time_is_the_one_of_the_most_specific_workspace_of_the_mount_then_the_global_one()
    {
        let mut routes = Routes {
            global: Some(route("team", 1)),
            ..Routes::default()
        };
        routes.workspaces.insert("/w".into(), route("team", 2));
        routes
            .workspaces
            .insert("/w/inner".into(), route("other", 3));
        assert_eq!(
            routes.attached_since("team", Path::new("/w/inner/src")),
            Some(2)
        );
        assert_eq!(
            routes.attached_since("team", Path::new("/elsewhere")),
            Some(1)
        );
        assert_eq!(
            routes.attached_since("other", Path::new("/elsewhere")),
            None,
            "the global route of another mount"
        );
        assert_eq!(routes.attached_since("none", Path::new("/w")), None);
    }

    #[test]
    fn a_workspace_at_the_filesystem_root_and_the_global_route_are_two_routes() {
        let mut routes = Routes {
            global: Some(route("team", 1)),
            ..Routes::default()
        };
        routes.workspaces.insert("/".into(), route("other", 2));

        assert_eq!(
            routes.iter().collect::<Vec<_>>(),
            [
                (Scope::Workspace("/".into()), &route("other", 2)),
                (Scope::Global, &route("team", 1)),
            ]
        );
        routes.forget("team");
        assert_eq!(routes.global, None);
        assert_eq!(routes.workspaces.len(), 1);
    }
}
