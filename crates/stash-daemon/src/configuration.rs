//! The mount folders: `mounts/<name>/config.toml` is the configuration of mount
//! `name`, and a folder whose config loads is a mount.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use crate::home::StashHome;
use crate::runtime;
use stash_config::{CliOverrides, MountConfig, PathSegment, load_config_str, template};
use stash_core::Limits;
use stash_persistence::write_atomic;
use stash_sync::ConsumerId;
use std::time::Duration;

use crate::error::{DaemonError, Result};

/// Load every configured mount in stable name order. A folder with no config
/// is not a mount.
pub fn load_all(home: &StashHome) -> Result<Vec<(String, MountConfig)>> {
    let mut mounts = Vec::new();
    for name in mount_names(home)? {
        if let Some(config) = load_named(home, &name)? {
            mounts.push((name, config));
        }
    }
    Ok(mounts)
}

/// The name of each folder under `mounts/` that can be a mount, in name order.
/// Each other entry, such as a `.DS_Store` file, is skipped.
pub fn mount_names(home: &StashHome) -> Result<Vec<String>> {
    let entries = match std::fs::read_dir(home.mounts_dir()) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().into_string().ok();
        match name {
            Some(name) if entry.file_type()?.is_dir() && validate_name(&name).is_ok() => {
                names.push(name);
            }
            _ => tracing::debug!("{} is no mount; skipping it", entry.path().display()),
        }
    }
    names.sort();
    Ok(names)
}

/// Load one configured mount by name, or `None` when it has no config. A mount
/// that waits for `bind` is an error.
pub fn load_named(home: &StashHome, name: &str) -> Result<Option<MountConfig>> {
    match resolve_named(home, name)? {
        None => Ok(None),
        Some(Resolution::Ready(config)) => Ok(Some(*config)),
        Some(Resolution::Pending { unbound, .. }) => {
            Err(DaemonError::Configuration(pending_message(name, &unbound)))
        }
    }
}

/// The values of the template variables of a mount, by variable name.
pub type Bindings = BTreeMap<String, String>;

/// A config template with the values bound to it.
pub enum Resolution {
    /// Each variable has a value, or the config has none: the config parsed.
    Ready(Box<MountConfig>),
    /// The config waits for a value of each variable in `unbound`.
    Pending {
        mount_point: PathBuf,
        unbound: Vec<String>,
    },
}

/// What a task or a command for a pending mount gets.
pub fn pending_message(name: &str, unbound: &[String]) -> String {
    let flags: Vec<String> = unbound
        .iter()
        .map(|variable| format!("--set {variable}=VALUE"))
        .collect();
    format!(
        "mount {name:?} waits for its config values; run `stash bind {name} {}`",
        flags.join(" ")
    )
}

/// The config template of mount `name` with its bindings, or `None` when the
/// folder has no config.
pub fn resolve_named(home: &StashHome, name: &str) -> Result<Option<Resolution>> {
    let Some(text) = read_named(home, name)? else {
        return Ok(None);
    };
    resolve(home, name, &text, &load_bindings(home, name)?).map(Some)
}

pub(crate) fn binding_variables(
    home: &StashHome,
    name: &str,
    text: &str,
) -> Result<BTreeSet<String>> {
    let text = template_text(home, name, text)?;
    template::variables(&text).map_err(|error| DaemonError::Configuration(error.to_string()))
}

pub(crate) fn runtime_binding_variables(text: &str) -> Result<BTreeSet<String>> {
    let text = runtime_template_text(text)?;
    template::variables(&text).map_err(|error| DaemonError::Configuration(error.to_string()))
}

/// Fill `bindings` into the config template `text`, and parse the result once
/// no variable is unbound.
pub fn resolve(
    home: &StashHome,
    name: &str,
    text: &str,
    bindings: &Bindings,
) -> Result<Resolution> {
    let configuration =
        |error: stash_config::ConfigError| DaemonError::Configuration(error.to_string());
    let text = template_text(home, name, text)?;
    let unbound: Vec<String> = template::variables(&text)
        .map_err(configuration)?
        .into_iter()
        .filter(|variable| !bindings.contains_key(variable))
        .collect();
    if unbound.is_empty() {
        let text = template::substitute(&text, bindings).map_err(configuration)?;
        return Ok(Resolution::Ready(Box::new(parse_named(home, name, &text)?)));
    }
    let mount_point = effective_mount_point(home, name, &text)?;
    check_mount_point(home, &mount_point)?;
    Ok(Resolution::Pending {
        mount_point,
        unbound,
    })
}

/// The identity of a config template. Formatting, comments, and key order do
/// not change it, and the bound values are not part of it.
pub(crate) fn fingerprint(home: &StashHome, name: &str, text: &str) -> Result<String> {
    let text = template_text(home, name, text)?;
    stash_config::configuration_fingerprint(name, &text)
        .map_err(|error| DaemonError::Configuration(error.to_string()))
}

/// The base of an update of mount `name` from its config template `text`
/// with `bindings` ([`stash_config::update_base`]), from the same text that
/// [`fingerprint`] reads.
pub fn update_base(
    home: &StashHome,
    name: &str,
    text: &str,
    bindings: &Bindings,
) -> Result<String> {
    let text = template_text(home, name, text)?;
    stash_config::update_base(name, &text, bindings).map_err(configuration_error)
}

/// The config text of mount `name` as it was created, or `None` when the
/// folder has no config.
pub fn read_named(home: &StashHome, name: &str) -> Result<Option<String>> {
    validate_name(name)?;
    let path = home.mount_config_file(name);
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(DaemonError::Configuration(format!(
            "could not read configuration {}: {error}",
            path.display()
        ))),
    }
}

/// The values that `bind` gave to mount `name`. A folder with no bindings file
/// has none.
pub fn load_bindings(home: &StashHome, name: &str) -> Result<Bindings> {
    validate_name(name)?;
    let path = home.mount_bindings_file(name);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Bindings::new()),
        Err(error) => {
            return Err(DaemonError::Configuration(format!(
                "could not read bindings {}: {error}",
                path.display()
            )));
        }
    };
    serde_json::from_str(&text).map_err(|error| {
        DaemonError::Configuration(format!("malformed bindings {}: {error}", path.display()))
    })
}

/// Persist the bindings of mount `name`, whose folder `create` made.
pub(crate) fn save_bindings(home: &StashHome, name: &str, bindings: &Bindings) -> Result<()> {
    validate_name(name)?;
    let json = serde_json::to_vec_pretty(bindings).map_err(|error| {
        DaemonError::Configuration(format!("could not encode bindings: {error}"))
    })?;
    write_atomic(&home.mount_bindings_file(name), &json)?;
    Ok(())
}

pub fn read_config(source: &Path) -> Result<String> {
    std::fs::read_to_string(source).map_err(|error| {
        DaemonError::Configuration(format!(
            "could not read configuration {}: {error}",
            source.display()
        ))
    })
}

/// Parse and validate customer TOML into the runtime configuration.
pub fn parse(home: &StashHome, text: &str) -> Result<MountConfig> {
    let config = load_config_str(text, &Default::default())
        .map_err(|error| DaemonError::Configuration(error.to_string()))?;
    check_mount_point(home, &config.mount_point)?;
    Ok(config)
}

/// The check of config `text` before `create`, and the variables it holds. A
/// config with a template variable is checked only for its mount point, and
/// the bind of its last value checks the rest. A config with no variable is
/// checked whole.
pub fn check_create(home: &StashHome, text: &str) -> Result<BTreeSet<String>> {
    let variables = template::variables(text).map_err(configuration_error)?;
    if variables.is_empty() {
        parse(home, text)?;
    } else {
        let mount_point = stash_config::mount_point_of(text).map_err(configuration_error)?;
        check_mount_point(home, &mount_point)?;
    }
    Ok(variables)
}

fn parse_named(home: &StashHome, name: &str, text: &str) -> Result<MountConfig> {
    if let Some(mount_point) = runtime::mount_point(home, name)? {
        return parse_runtime(home, text, mount_point);
    }
    parse(home, text)
}

pub(crate) fn parse_runtime(
    home: &StashHome,
    text: &str,
    mount_point: PathBuf,
) -> Result<MountConfig> {
    let overrides = CliOverrides {
        mount_point: Some(mount_point),
    };
    let config = load_config_str(text, &overrides).map_err(configuration_error)?;
    check_mount_point(home, &config.mount_point)?;
    Ok(config)
}

fn effective_mount_point(home: &StashHome, name: &str, text: &str) -> Result<PathBuf> {
    if let Some(mount_point) = runtime::mount_point(home, name)? {
        return Ok(mount_point);
    }
    stash_config::mount_point_of(text)
        .map_err(|error| DaemonError::Configuration(error.to_string()))
}

fn configuration_error(error: stash_config::ConfigError) -> DaemonError {
    DaemonError::Configuration(error.to_string())
}

fn runtime_template_text(text: &str) -> Result<String> {
    stash_config::without_mount_point(text).map_err(configuration_error)
}

fn template_text<'a>(home: &StashHome, name: &str, text: &'a str) -> Result<Cow<'a, str>> {
    if runtime::mount_point(home, name)?.is_some() {
        return runtime_template_text(text).map(Cow::Owned);
    }
    Ok(Cow::Borrowed(text))
}

fn check_mount_point(home: &StashHome, mount_point: &Path) -> Result<()> {
    let target = stash_core::paths::canonical(mount_point)?;
    let state = stash_core::paths::canonical(home.root())?;
    if target.starts_with(&state) || state.starts_with(&target) {
        return Err(DaemonError::Configuration(
            "mount_point must not overlap the reserved Stash state directory".into(),
        ));
    }
    if target.exists() && !target.is_dir() {
        return Err(DaemonError::Configuration(format!(
            "mount_point {} exists and is not a directory",
            mount_point.display()
        )));
    }
    Ok(())
}

/// Persist config text only after [`parse`] has accepted the same text.
pub(crate) fn save(home: &StashHome, name: &str, yaml: &str) -> Result<()> {
    validate_name(name)?;
    let directory = home.mount_dir(name);
    std::fs::create_dir_all(&directory)?;
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))?;
    write_atomic(&home.mount_config_file(name), yaml.as_bytes())?;
    Ok(())
}

/// What the projection of `cfg` holds: its byte budget, and the intervals of a
/// source that names none.
pub(crate) fn limits(cfg: &MountConfig) -> std::result::Result<Limits, String> {
    let max_bytes = usize::try_from(cfg.cache_max_bytes)
        .map_err(|_| "cache_max_bytes does not fit this platform".to_string())?;
    Ok(Limits {
        max_bytes,
        refresh_interval: Some(Duration::from_secs(cfg.refresh_interval_seconds)),
        expiry_interval: Some(Duration::from_secs(cfg.expiry_interval_seconds)),
    })
}

/// The writers of `cfg`: each source that writes back, by its name.
pub fn writer_names(cfg: &MountConfig) -> Vec<String> {
    cfg.writes_back()
        .map(|writer| writer.name.to_string())
        .collect()
}

/// The consumers of the queue of a mount with `cfg`: each writer, then the
/// read tracker. The trim of the queue actor and the engine of the mount both
/// take this list, so the trim waits for each consumer that the engine runs.
pub fn consumer_ids(cfg: &MountConfig) -> Vec<ConsumerId> {
    writer_names(cfg)
        .into_iter()
        .map(ConsumerId::Writer)
        .chain([ConsumerId::ReadSignals])
        .collect()
}

/// Validate a mount name.
///
/// Stricter than a general [`PathSegment`]: a mount name is not only a directory
/// component but a CLI argument and a token baked into a shell-executed harness
/// hook command. So it is confined to a
/// conservative identifier charset — ASCII letters, digits, `-`, `_`, `.` — which
/// rules out whitespace and shell metacharacters. (Record filenames and other
/// path segments stay permissive; only the mount *name* is constrained.)
pub fn validate_name(name: &str) -> Result<()> {
    PathSegment::new(name).map(|_| ()).map_err(|error| {
        DaemonError::Configuration(format!("invalid mount name {name:?}: {error}"))
    })?;
    if name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        Ok(())
    } else {
        Err(DaemonError::Configuration(format!(
            "invalid mount name {name:?}: use only letters, digits, '-', '_', '.' \
             (no spaces or shell metacharacters)"
        )))
    }
}

#[cfg(test)]
mod tests {
    use stash_sync::ConsumerId;

    use crate::test_config::{config, memory};

    #[test]
    fn the_queue_has_each_writer_then_the_read_tracker_as_its_consumers() {
        let written = config(
            "",
            &[
                memory("team", "write.trajectory.actor = \"actor-1\""),
                memory("shared", ""),
            ],
        );
        let read_only = config("", &[memory("shared", "")]);

        assert_eq!(
            super::consumer_ids(&written),
            [ConsumerId::Writer("team".into()), ConsumerId::ReadSignals],
            "a source that does not write back is not a consumer"
        );
        assert_eq!(super::consumer_ids(&read_only), [ConsumerId::ReadSignals]);
    }

    #[test]
    fn config_cache_policy_crosses_into_the_projection_limits() {
        let cfg = config(
            "cache_max_bytes = 10000001\nrefresh_interval_seconds = 17\n\
             expiry_interval_seconds = 19",
            &[memory("memory", "")],
        );

        let limits = limits(&cfg).expect("config values fit this platform");
        assert_eq!(limits.max_bytes, 10_000_001);
        assert_eq!(limits.refresh_interval, Some(Duration::from_secs(17)));
        assert_eq!(limits.expiry_interval, Some(Duration::from_secs(19)));
    }

    use super::*;

    #[test]
    fn a_mount_name_rejects_whitespace_and_shell_metacharacters() {
        // The mount name given to `create` is a directory, a CLI arg, and a token
        // in a shell-executed hook command.
        for bad in ["my mount", "a b", "a;rm -rf x", "a$(id)", "a`x`"] {
            assert!(
                validate_name(bad).is_err(),
                "{bad:?} should be an invalid mount name"
            );
        }
        for good in ["team", "team-1", "team_mem", "team.mem", "Mem123"] {
            assert!(validate_name(good).is_ok(), "{good:?} should be valid");
        }
    }

    /// A config with one memory source, at `mount_point`.
    fn config_text(mount_point: &std::path::Path) -> String {
        format!(
            r#"
version = 1
mount_point = "{}"
sources = {{ memory = {{ kind = "agentcore-memory", arn = "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/test-abcdefghij", auth = {{ sigv4 = {{}} }} }} }}
"#,
            mount_point.display()
        )
    }

    fn runtime_config_text() -> &'static str {
        r#"
version = 1
sources = { memory = { kind = "agentcore-memory", arn = "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/test-abcdefghij", auth = { sigv4 = {} } } }
"#
    }

    #[test]
    fn a_saved_config_loads_by_name_and_a_failed_parse_keeps_it() {
        let root = std::env::temp_dir().join(format!("stash-config-import-{}", std::process::id()));
        let home = StashHome::with_control_root(root.join("state"), root.join("control")).unwrap();
        let _guard = home.take_command_lock().unwrap();
        let source = root.join("input.toml");
        std::fs::write(&source, config_text(&root.join("mount"))).unwrap();
        let yaml = read_config(&source).unwrap();
        let config = parse(&home, &yaml).unwrap();
        save(&home, "team-memory", &yaml).unwrap();
        assert_eq!(load_named(&home, "team-memory").unwrap(), Some(config));
        let saved = std::fs::read(home.mount_config_file("team-memory")).unwrap();
        std::fs::write(&source, "broken = true\n").unwrap();
        assert!(parse(&home, &read_config(&source).unwrap()).is_err());
        assert_eq!(
            std::fs::read(home.mount_config_file("team-memory")).unwrap(),
            saved
        );
        assert_eq!(
            std::fs::metadata(home.mount_config_file("team-memory"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn saving_a_config_does_not_require_observability_folders() {
        // Keep the explicit control root short enough for macOS's Unix socket
        // path limit, matching the short `/tmp` root used in production.
        let root = Path::new("/tmp").join(format!("stash-config-output-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = StashHome::with_control_root(root.join("state"), root.join("control")).unwrap();
        let mount = home.mount_dir("team");
        std::fs::create_dir_all(&mount).unwrap();
        std::fs::write(mount.join("logs"), b"blocks the optional folder").unwrap();

        save(&home, "team", &config_text(&root.join("mount"))).unwrap();

        assert!(home.mount_config_file("team").is_file());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn create_checks_a_template_only_for_its_mount_point_and_a_complete_config_whole() {
        let root = std::env::temp_dir().join(format!("stash-config-check-{}", std::process::id()));
        let home = StashHome::with_control_root(root.join("state"), root.join("control")).unwrap();
        let complete = config_text(&root.join("mount"));
        let arn = "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/test-abcdefghij";
        let templated = complete.replace(arn, "${arn}");

        assert!(check_create(&home, &complete).unwrap().is_empty());
        assert_eq!(
            check_create(&home, &templated).unwrap(),
            BTreeSet::from(["arn".to_string()])
        );
        let in_state = config_text(home.root()).replace(arn, "${arn}");
        assert!(check_create(&home, &in_state).is_err());
        assert!(check_create(&home, &templated.replace("mount_point", "# mount_point")).is_err());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_runtime_session_supplies_the_mount_point_omitted_by_the_config() {
        // Keep the explicit Runtime locator short enough for macOS's Unix
        // socket limit, matching the short `/tmp` control root used in
        // production.
        let root = Path::new("/tmp").join(format!("stash-config-runtime-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("storage")).unwrap();
        let plan = crate::runtime::SessionPlan::from_parts(
            "session-123",
            &root.join("storage"),
            &root.join("local/active-home.json"),
        )
        .unwrap();
        plan.commit().unwrap();
        let text = runtime_config_text();

        let config = parse_named(plan.home(), "team", text).unwrap();

        assert_eq!(
            config.mount_point,
            std::fs::canonicalize(root.join("storage"))
                .unwrap()
                .join("sessions/session-123")
                .join("mounts/team")
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn runtime_uses_the_session_mount_when_the_config_authors_another_path() {
        // Keep the explicit Runtime locator short enough for macOS's Unix
        // socket limit, matching the short `/tmp` control root used in
        // production.
        let root = Path::new("/tmp").join(format!(
            "stash-config-runtime-template-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("storage")).unwrap();
        let plan = crate::runtime::SessionPlan::from_parts(
            "session-123",
            &root.join("storage"),
            &root.join("local/active-home.json"),
        )
        .unwrap();
        plan.commit().unwrap();
        let text = config_text(std::path::Path::new("/customer/mount"));

        let resolved_mount = plan.mount_point("team");
        let config = parse_named(plan.home(), "team", &text).unwrap();
        assert_eq!(config.mount_point, resolved_mount);

        let Resolution::Ready(resolved) =
            resolve(plan.home(), "team", &text, &Bindings::new()).unwrap()
        else {
            panic!("the config has no unresolved values");
        };
        assert_eq!(resolved.mount_point, plan.mount_point("team"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_folder_with_no_config_is_no_mount_and_state_cannot_be_projected() {
        let root =
            std::env::temp_dir().join(format!("stash-config-missing-{}", std::process::id()));
        let home = StashHome::new(&root).unwrap();
        std::fs::create_dir_all(home.mount_dir("interrupted")).unwrap();
        assert!(load_all(&home).unwrap().is_empty());
        assert!(load_named(&home, "interrupted").unwrap().is_none());
        assert!(
            parse(&home, &config_text(&root.join("mount")))
                .unwrap_err()
                .to_string()
                .contains("reserved")
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_stray_file_in_the_mounts_folder_is_no_mount_and_does_not_fail_the_catalog() {
        let root = std::env::temp_dir().join(format!("stash-config-stray-{}", std::process::id()));
        let home = StashHome::new(root.join("state")).unwrap();
        save(&home, "team", &config_text(&root.join("mount"))).unwrap();
        std::fs::write(home.mounts_dir().join(".DS_Store"), b"").unwrap();
        std::fs::create_dir_all(home.mounts_dir().join("not a name")).unwrap();

        assert_eq!(mount_names(&home).unwrap(), ["team"]);
        assert_eq!(load_all(&home).unwrap().len(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_catalog_loads_each_mount_in_name_order() {
        let root =
            std::env::temp_dir().join(format!("stash-config-catalog-{}", std::process::id()));
        let home = StashHome::new(root.join("state")).unwrap();
        let yaml = config_text(&root.join("mount"));
        save(&home, "team", &yaml).unwrap();
        save(&home, "other", &yaml).unwrap();
        assert_eq!(
            load_all(&home)
                .unwrap()
                .into_iter()
                .map(|(name, _)| name)
                .collect::<Vec<_>>(),
            ["other", "team"]
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
