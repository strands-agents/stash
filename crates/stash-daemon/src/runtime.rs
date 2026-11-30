//! AgentCore Runtime environment integration.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::OpenOptions;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use stash_path::PathSegment;

use crate::configuration;
use crate::error::DaemonError;
use crate::home::{StashHome, normalize_absolute, prepare_private_directory};

const EXECUTION_ENV: &str = "AWS_EXECUTION_ENV";
const AGENTCORE_RUNTIME: &str = "AWS_BedrockAgentCore_Runtime";
const STORAGE_PREFIX_ENV: &str = "STASH_STORAGE_PREFIX";
const FORMAT_VERSION: u32 = 1;
const RUNTIME_KIND: &str = "agentcore-runtime";
const LOCATOR_FILE: &str = "active-home.json";
const LOCATOR_LOCK: &str = "active-home.lock";
pub const SESSION_ID: &str = "sessionId";

#[derive(Clone, Debug)]
pub struct SessionPlan {
    session_id: String,
    home: StashHome,
    record: RuntimeHome,
    locator: PathBuf,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct RuntimeHome {
    version: u32,
    kind: String,
    session_id: String,
    storage_prefix: PathBuf,
    data_root: PathBuf,
    mount_root: PathBuf,
}

/// Whether this process is running in AgentCore Runtime.
pub fn is_agentcore() -> bool {
    is_agentcore_value(std::env::var_os(EXECUTION_ENV).as_deref())
}

fn is_agentcore_value(value: Option<&OsStr>) -> bool {
    value == Some(OsStr::new(AGENTCORE_RUNTIME))
}

impl SessionPlan {
    /// Resolve the final home of one Runtime invocation without creating it.
    pub fn from_environment(session_id: &str) -> io::Result<Self> {
        let storage_prefix = storage_prefix_from_environment()?;
        let locator = locator_file(&storage_prefix)?;
        Self::from_parts(session_id, &storage_prefix, &locator)
    }

    pub(crate) fn from_parts(
        session_id: &str,
        storage_prefix: &Path,
        locator: &Path,
    ) -> io::Result<Self> {
        let session_id = PathSegment::new(session_id)
            .map_err(|error| invalid_input(format!("invalid --session-id: {error}")))?;
        let storage_prefix = normalize_absolute(storage_prefix)?;
        let metadata = std::fs::symlink_metadata(&storage_prefix).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!(
                    "Runtime storage prefix {} is not available: {error}",
                    storage_prefix.display()
                ),
            )
        })?;
        if !metadata.file_type().is_dir() {
            return Err(invalid_input(format!(
                "Runtime storage prefix {} is not a directory",
                storage_prefix.display()
            )));
        }

        let session_root = storage_prefix.join("sessions").join(session_id.as_str());
        let data_root = session_root.join(".stash");
        let mount_root = session_root.join("mounts");
        let control_root = locator.parent().ok_or_else(|| {
            invalid_input(format!(
                "Runtime home locator {} has no parent directory",
                locator.display()
            ))
        })?;
        let home = StashHome::with_control_root(&data_root, control_root)?;
        let record = RuntimeHome {
            version: FORMAT_VERSION,
            kind: RUNTIME_KIND.to_string(),
            session_id: session_id.to_string(),
            storage_prefix,
            data_root: home.root().to_path_buf(),
            mount_root: normalize_absolute(&mount_root)?,
        };
        Ok(Self {
            session_id: session_id.to_string(),
            home,
            record,
            locator: locator.to_path_buf(),
        })
    }

    pub fn home(&self) -> &StashHome {
        &self.home
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub(crate) fn mount_point(&self, name: &str) -> PathBuf {
        self.record.mount_root.join(name)
    }

    /// The Runtime half of `create`: check config `text` of mount `name` at the
    /// mount point of this session, commit the session, and return the
    /// variables of the config. The check comes before the commit, so a bad
    /// config selects no session. The bind of the last value checks a config
    /// with a variable.
    pub fn prepare_create(&self, name: &str, text: &str) -> crate::error::Result<BTreeSet<String>> {
        let variables = configuration::runtime_binding_variables(text)?;
        let mount_point = self.mount_point(name);
        let authored = stash_config::authored_mount_point(text)
            .map_err(|error| DaemonError::Configuration(error.to_string()))?;
        if let Some(authored) = authored {
            tracing::warn!(
                "create: mount_point {authored:?} is ignored on AgentCore Runtime; \
                 using {}",
                mount_point.display()
            );
        }
        if variables.is_empty() {
            configuration::parse_runtime(&self.home, text, mount_point)?;
        }
        self.commit()?;
        Ok(variables)
    }

    /// Commit the session identity before the daemon starts.
    pub(crate) fn commit(&self) -> io::Result<()> {
        let parent = self.locator.parent().ok_or_else(|| {
            invalid_input(format!(
                "Runtime home locator {} has no parent directory",
                self.locator.display()
            ))
        })?;
        prepare_private_directory(parent, "Stash Runtime coordination root")?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(parent.join(LOCATOR_LOCK))?;
        lock.lock()?;

        match read_record(&self.locator) {
            Ok(found) if found != self.record => {
                return Err(session_conflict(&self.locator, &found, &self.record));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        self.home.prepare_data_root()?;
        write_or_verify(&self.home.runtime_session_file(), &self.record)?;
        write_or_verify(&self.locator, &self.record)
    }
}

pub(crate) fn active_home() -> io::Result<StashHome> {
    active_home_from(&default_locator_file()?)
}

fn active_home_from(locator: &Path) -> io::Result<StashHome> {
    let record = read_record(locator).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            invalid_input(
                "no active AgentCore Runtime session is configured; run \
                 `stash create NAME --session-id ID --config PATH` first",
            )
        } else {
            error
        }
    })?;
    validate_record(&record)?;
    let control_root = locator.parent().ok_or_else(|| {
        invalid_input(format!(
            "Runtime home locator {} has no parent directory",
            locator.display()
        ))
    })?;
    let home = StashHome::with_control_root(&record.data_root, control_root)?;
    let durable = read_record(&home.runtime_session_file()).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            invalid_data(format!(
                "Runtime session metadata {} is missing; the session home cannot be restored",
                home.runtime_session_file().display()
            ))
        } else {
            error
        }
    })?;
    validate_record(&durable)?;
    if durable != record {
        return Err(invalid_data(format!(
            "Runtime session metadata {} does not match {}",
            home.runtime_session_file().display(),
            locator.display()
        )));
    }
    Ok(home)
}

pub fn mount_point(home: &StashHome, name: &str) -> io::Result<Option<PathBuf>> {
    mount_point_for_environment(home, name, is_agentcore())
}

fn mount_point_for_environment(
    home: &StashHome,
    name: &str,
    agentcore_runtime: bool,
) -> io::Result<Option<PathBuf>> {
    let record = match read_record(&home.runtime_session_file()) {
        Ok(record) => record,
        Err(error) if error.kind() == io::ErrorKind::NotFound && !agentcore_runtime => {
            return Ok(None);
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(invalid_data(format!(
                "Runtime session metadata {} is missing; refusing the authored mount path",
                home.runtime_session_file().display()
            )));
        }
        Err(error) => return Err(error),
    };
    validate_record(&record)?;
    if record.data_root != home.root() {
        return Err(invalid_data(format!(
            "Runtime session metadata selects data root {}, not {}",
            record.data_root.display(),
            home.root().display()
        )));
    }
    Ok(Some(record.mount_root.join(name)))
}

fn write_or_verify(path: &Path, expected: &RuntimeHome) -> io::Result<()> {
    match read_record(path) {
        Ok(found) if found == *expected => return Ok(()),
        Ok(found) => return Err(session_conflict(path, &found, expected)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let bytes = serde_json::to_vec_pretty(expected).map_err(|error| {
        invalid_data(format!("could not encode Runtime session state: {error}"))
    })?;
    stash_persistence::write_atomic(path, &bytes)
}

fn session_conflict(path: &Path, found: &RuntimeHome, expected: &RuntimeHome) -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!(
            "{} already selects Runtime session {} at {}; this process cannot switch to session \
             {} at {}",
            path.display(),
            found.session_id,
            found.storage_prefix.display(),
            expected.session_id,
            expected.storage_prefix.display()
        ),
    )
}

fn read_record(path: &Path) -> io::Result<RuntimeHome> {
    let bytes = std::fs::read(path)?;
    serde_json::from_slice(&bytes).map_err(|error| {
        invalid_data(format!(
            "malformed Runtime session state {}: {error}",
            path.display()
        ))
    })
}

fn validate_record(record: &RuntimeHome) -> io::Result<()> {
    if record.version != FORMAT_VERSION || record.kind != RUNTIME_KIND {
        return Err(invalid_data(format!(
            "unsupported Runtime session state version {} and kind {:?}",
            record.version, record.kind
        )));
    }
    PathSegment::new(record.session_id.as_str()).map_err(|error| {
        invalid_data(format!(
            "Runtime session state contains an invalid session ID: {error}"
        ))
    })?;
    if !record.storage_prefix.is_absolute()
        || !record.data_root.is_absolute()
        || !record.mount_root.is_absolute()
    {
        return Err(invalid_data(
            "Runtime session state contains a relative filesystem path",
        ));
    }
    let session_root = record
        .storage_prefix
        .join("sessions")
        .join(&record.session_id);
    if record.data_root != session_root.join(".stash")
        || record.mount_root != session_root.join("mounts")
    {
        return Err(invalid_data(
            "Runtime session state contains paths outside its session namespace",
        ));
    }
    Ok(())
}

fn default_locator_file() -> io::Result<PathBuf> {
    locator_file(&storage_prefix_from_environment()?)
}

fn storage_prefix_from_environment() -> io::Result<PathBuf> {
    let storage_prefix = std::env::var_os(STORAGE_PREFIX_ENV)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            invalid_input(format!(
                "{STORAGE_PREFIX_ENV} is required on AgentCore Runtime; configure the Runtime \
                 storage mount and redeploy before using Stash"
            ))
        })?;
    normalize_absolute(Path::new(&storage_prefix))
}

fn locator_file(storage_prefix: &Path) -> io::Result<PathBuf> {
    Ok(coordination_root(storage_prefix)?.join(LOCATOR_FILE))
}

fn coordination_root(storage_prefix: &Path) -> io::Result<PathBuf> {
    let base = normalize_absolute(Path::new("/tmp"))?;
    let digest = Sha256::digest(storage_prefix.as_os_str().as_bytes());
    let instance = digest
        .iter()
        .take(12)
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    // SAFETY: geteuid(2) takes no arguments, cannot fail, and touches no memory.
    let uid = unsafe { libc::geteuid() };
    Ok(base.join(format!("stash-runtime-{uid}-{instance}")))
}

fn invalid_input(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn invalid_data(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::sync::{Arc, Barrier};

    use super::*;

    #[test]
    fn recognizes_the_agentcore_runtime_value() {
        assert!(is_agentcore_value(Some(OsStr::new(
            "AWS_BedrockAgentCore_Runtime"
        ))));
    }

    #[test]
    fn an_absent_execution_environment_is_not_agentcore_runtime() {
        assert!(!is_agentcore_value(None));
    }

    #[test]
    fn near_matches_are_not_agentcore_runtime() {
        assert!(!is_agentcore_value(Some(OsStr::new(
            "aws_bedrockagentcore_runtime"
        ))));
        assert!(!is_agentcore_value(Some(OsStr::new(
            "AWS_BedrockAgentCore_Runtime_v2"
        ))));
    }

    #[test]
    fn a_runtime_session_uses_its_exact_id_for_the_data_and_projection_namespace() {
        // Under `/tmp`, not the long macOS temp folder: the control socket must
        // fit the 104 bytes of a macOS socket path for each process id.
        let root = std::path::Path::new("/tmp").join(format!("stash-plan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("storage")).unwrap();
        std::fs::create_dir_all(root.join("local")).unwrap();
        let locator = root.join("local/active-home.json");
        let session_id = "runtime-session-123";

        let plan = SessionPlan::from_parts(session_id, &root.join("storage"), &locator).unwrap();
        let storage = std::fs::canonicalize(root.join("storage")).unwrap();

        assert_eq!(plan.record.session_id, session_id);
        assert_eq!(
            plan.home().root(),
            storage.join("sessions").join(session_id).join(".stash")
        );
        assert_eq!(
            plan.record.mount_root.join("team"),
            storage
                .join("sessions")
                .join(session_id)
                .join("mounts/team")
        );
        assert_eq!(
            plan.home().control_root(),
            std::fs::canonicalize(root.join("local")).unwrap()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_runtime_session_id_must_be_one_posix_path_component() {
        let root =
            std::env::temp_dir().join(format!("stash-runtime-session-id-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("storage")).unwrap();
        let locator = root.join("local/active-home.json");

        for session_id in ["", ".", "..", "session/other", "session\0other"] {
            let error =
                SessionPlan::from_parts(session_id, &root.join("storage"), &locator).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert!(error.to_string().contains("invalid --session-id"));
        }

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn committing_a_session_is_idempotent_and_refuses_another_session() {
        let root = Path::new("/tmp").join(format!("stash-runtime-commit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("storage")).unwrap();
        let locator = root.join("local/active-home.json");
        let first = SessionPlan::from_parts("session-a", &root.join("storage"), &locator).unwrap();
        let other = SessionPlan::from_parts("session-b", &root.join("storage"), &locator).unwrap();

        first.commit().unwrap();
        first.commit().unwrap();
        let refused = other.commit().unwrap_err();

        assert_eq!(refused.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(read_record(&locator).unwrap(), first.record);
        assert_eq!(
            active_home_from(&locator).unwrap().root(),
            first.home().root()
        );

        std::fs::remove_file(first.home().runtime_session_file()).unwrap();
        let missing = active_home_from(&locator).unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::InvalidData);
        assert!(missing.to_string().contains("cannot be restored"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn runtime_never_falls_back_to_an_authored_mount_without_session_metadata() {
        let root =
            std::env::temp_dir().join(format!("stash-runtime-missing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = StashHome::new(root.join("home")).unwrap();

        assert_eq!(
            mount_point_for_environment(&home, "team", false).unwrap(),
            None
        );
        let error = mount_point_for_environment(&home, "team", true).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(
            error
                .to_string()
                .contains("refusing the authored mount path")
        );
    }

    #[test]
    fn a_locator_and_durable_session_record_must_select_the_same_home() {
        let root = Path::new("/tmp").join(format!("stash-runtime-mismatch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("storage")).unwrap();
        let locator = root.join("local/active-home.json");
        let first = SessionPlan::from_parts("session-a", &root.join("storage"), &locator).unwrap();
        let other = SessionPlan::from_parts("session-b", &root.join("storage"), &locator).unwrap();
        first.commit().unwrap();
        std::fs::write(
            first.home().runtime_session_file(),
            serde_json::to_vec_pretty(&other.record).unwrap(),
        )
        .unwrap();

        let mismatch = active_home_from(&locator).unwrap_err();

        assert_eq!(mismatch.kind(), io::ErrorKind::InvalidData);
        assert!(mismatch.to_string().contains("does not match"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn concurrent_different_sessions_select_only_one_home() {
        let root =
            Path::new("/tmp").join(format!("stash-runtime-concurrent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("storage")).unwrap();
        let locator = root.join("local/active-home.json");
        let first = SessionPlan::from_parts("session-a", &root.join("storage"), &locator).unwrap();
        let second = SessionPlan::from_parts("session-b", &root.join("storage"), &locator).unwrap();
        let barrier = Arc::new(Barrier::new(2));

        let threads: Vec<_> = [first, second]
            .into_iter()
            .map(|plan| {
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    (plan.record.clone(), plan.commit())
                })
            })
            .collect();
        let commits: Vec<_> = threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect();

        assert_eq!(
            commits.iter().filter(|(_, result)| result.is_ok()).count(),
            1
        );
        assert_eq!(
            commits
                .iter()
                .filter(|(_, result)| matches!(result, Err(error) if error.kind() == io::ErrorKind::AlreadyExists))
                .count(),
            1
        );
        let selected = read_record(&locator).unwrap();
        assert!(
            commits
                .iter()
                .any(|(record, result)| { result.is_ok() && *record == selected })
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
