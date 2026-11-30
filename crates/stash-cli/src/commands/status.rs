use anstyle::Style;
use stash_backend::shown::size;
use stash_config::LOCAL;
use stash_daemon::control::{MountState, MountStatus, SourceState, SourceStatus};
use stash_daemon::{ControlClient, ControlError, home::StashHome};

use super::list::format_uptime;
use crate::StatusArgs;
use crate::output::{DIM, ERROR, GOOD, WARN, outln, state_style};

pub fn run(args: StatusArgs, home: &StashHome) -> i32 {
    let name = args.name.clone();
    match ControlClient::new(home.control_socket()).status(args.name) {
        Ok(status) => match snapshot_lines(&name, &status) {
            Some(lines) => lines.iter().for_each(|line| outln!("{line}")),
            None => {
                tracing::error!("mount {name:?} does not exist");
                return 1;
            }
        },
        Err(ControlError::NoDaemon(_)) => {
            outln!("Mount");
            outln!("{}", field("name", &name));
            outln!("{}", field("state", "daemon not running"));
        }
        Err(error) => {
            tracing::error!("{error}");
            return 1;
        }
    }
    0
}

pub(crate) fn field(key: &str, value: impl std::fmt::Display) -> String {
    format!("  {DIM}{key}:{DIM:#} {value}")
}

/// The lines of mount `name`, or `None` when the daemon has no mount of that
/// name. The daemon sends the directory consumption and the sources only for a
/// serving mount. It shows no write-back queue, source usage, or hydration
/// time, because none is part of the life of a mount.
pub(crate) fn snapshot_lines(name: &str, status: &MountStatus) -> Option<Vec<String>> {
    let mount = status.mount.as_ref()?;
    let style = state_style(mount.state);
    let mut lines = vec![
        "Mount".to_string(),
        field("name", name),
        field("state", format!("{style}{}{style:#}", mount.state)),
    ];
    lines.extend(health_line(mount.state, &status.sources));
    lines.push(field("uptime", format_uptime(mount.uptime_seconds)));
    lines.extend(status.daemon_version.as_ref().map(|v| field("version", v)));
    lines.push(field("mount_point", &mount.mount_point));
    if !mount.unbound.is_empty() {
        let unbound = mount.unbound.join(", ");
        lines.push(field("unbound", format!("{WARN}{unbound}{WARN:#}")));
    }
    if let Some(error) = &mount.error {
        lines.push(field("error", format!("{ERROR}{error}{ERROR:#}")));
    }
    if let Some(usage) = &status.usage {
        let consumption = directory_consumption(usage.cache_bytes, usage.cache_max_bytes);
        lines.push(field("directory consumption", consumption));
    }
    lines.extend(source_lines(&status.sources));
    if !status.attached.is_empty() {
        lines.push("Workspaces".to_string());
        for ws in &status.attached {
            let path = &ws.scope;
            let harnesses = ws.harnesses.iter().map(|harness| harness.as_str());
            lines.push(format!(
                "  {path} [{}]",
                harnesses.collect::<Vec<_>>().join(", ")
            ));
        }
    }
    Some(lines)
}

/// `30.2% (30.2 MiB of 100 MiB)`. The decimal keeps a small cache in a large
/// limit from reading `0%`. A cache over its limit reads 100%, and the bytes
/// beside it still tell the truth.
pub(crate) fn directory_consumption(used: usize, limit: usize) -> String {
    if limit == 0 {
        return "n/a (no limit set)".to_string();
    }
    let (used_wide, limit_wide) = (used as u128, limit as u128);
    let tenths = ((used_wide * 1000 + limit_wide / 2) / limit_wide).min(1000);
    let percent = match tenths % 10 {
        0 => format!("{}%", tenths / 10),
        fraction => format!("{}.{fraction}%", tenths / 10),
    };
    format!("{percent} ({} of {})", size(used), size(limit))
}

/// Whether `source` has a line. Each mount has the local store, so it shows
/// only when it did not start.
fn listed(source: &SourceStatus) -> bool {
    source.kind != LOCAL || source.state != SourceState::Ok
}

fn source_lines(sources: &[SourceStatus]) -> Vec<String> {
    let sources: Vec<&SourceStatus> = sources.iter().filter(|source| listed(source)).collect();
    if sources.is_empty() {
        return Vec::new();
    }
    let mut lines = vec!["Sources".to_string()];
    for source in sources {
        let style = match source.state {
            SourceState::Ok => GOOD,
            SourceState::Failed { .. } => WARN,
        };
        lines.push(format!("  {}", source_line(source, style)));
    }
    lines
}

/// `name (kind): started`, or `name (kind): not started (reason)` with the
/// reason on one line, and the state in `style`.
pub(crate) fn source_line(source: &SourceStatus, style: Style) -> String {
    let SourceStatus { name, kind, state } = source;
    match state {
        SourceState::Ok => format!("{name} ({kind}): {style}started{style:#}"),
        SourceState::Failed { reason } => {
            let reason = reason.split_whitespace().collect::<Vec<_>>().join(" ");
            format!("{name} ({kind}): {style}not started{style:#} ({reason})")
        }
    }
}

/// From the state and from whether each source started. It checks nothing
/// else: credentials can expire and writes can fail on a mount that reads `ok`.
fn health_line(state: MountState, sources: &[SourceStatus]) -> Option<String> {
    let (style, value) = match state {
        MountState::Failed => (ERROR, "failed".to_string()),
        MountState::PendingConfigResolution | MountState::Starting => (WARN, "waiting".to_string()),
        // A serving mount always has a source, so an empty list means that the
        // daemon sent no start results, and `ok` would claim what nobody checked.
        MountState::Ready if sources.is_empty() => return None,
        MountState::Ready => {
            let down: Vec<&str> = sources
                .iter()
                .filter(|source| matches!(source.state, SourceState::Failed { .. }))
                .map(|source| source.name.as_str())
                .collect();
            if down.is_empty() {
                (GOOD, "ok".to_string())
            } else {
                let total = sources.iter().filter(|source| listed(source)).count();
                let down_count = down.len();
                let names = down.join(", ");
                (
                    WARN,
                    format!("degraded ({down_count} of {total} sources not started: {names})"),
                )
            }
        }
    };
    Some(field("health", format!("{style}{value}{style:#}")))
}

#[cfg(test)]
mod tests {
    use stash_sync::Harness;

    use super::{MountState, directory_consumption, health_line, snapshot_lines};
    use stash_daemon::control::{
        AttachedWorkspace, FileCount, MountResponse, MountStatus, MountUsage, Scope, SourceState,
        SourceStatus,
    };

    const MIB: usize = 1024 * 1024;

    fn plain(line: &str) -> String {
        anstream::adapter::strip_str(line).to_string()
    }

    fn snapshot(name: &str, status: &MountStatus) -> Vec<String> {
        snapshot_lines(name, status)
            .unwrap()
            .iter()
            .map(|line| plain(line))
            .collect()
    }

    fn health(state: MountState, sources: &[SourceStatus]) -> Option<String> {
        health_line(state, sources).map(|line| plain(&line))
    }

    fn ready_mount() -> MountResponse {
        MountResponse {
            name: "team-memory".into(),
            mount_point: "/tmp/stash".into(),
            running: true,
            uptime_seconds: 11_520.0,
            state: MountState::Ready,
            unbound: Vec::new(),
            error: None,
        }
    }

    fn empty_status(mount: Option<MountResponse>) -> MountStatus {
        MountStatus {
            mount,
            ..MountStatus::default()
        }
    }

    fn full_status() -> MountStatus {
        MountStatus {
            usage: Some(MountUsage {
                sources: Vec::new(),
                stash: FileCount::default(),
                cache_bytes: 31_654_092,
                cache_max_bytes: 104_857_600,
            }),
            daemon_version: Some("0.1.0".into()),
            sources: vec![
                SourceStatus {
                    name: "team-memory".into(),
                    kind: "agentcore-memory".into(),
                    state: SourceState::Ok,
                },
                SourceStatus {
                    name: "org-memory".into(),
                    kind: "agentcore-memory".into(),
                    state: SourceState::Failed {
                        reason: "no credentials\nfound".into(),
                    },
                },
                SourceStatus {
                    name: "local".into(),
                    kind: "local".into(),
                    state: SourceState::Ok,
                },
            ],
            attached: vec![
                AttachedWorkspace {
                    scope: Scope::Global,
                    harnesses: vec![Harness::Claude],
                },
                AttachedWorkspace {
                    scope: Scope::Workspace("/home/me/proj".into()),
                    harnesses: vec![Harness::Claude, Harness::Codex],
                },
            ],
            ..empty_status(Some(ready_mount()))
        }
    }

    #[test]
    fn a_full_snapshot_prints_headed_sections_in_order_without_the_local_store_that_started() {
        let lines = snapshot("team-memory", &full_status());

        assert_eq!(
            lines,
            [
                "Mount",
                "  name: team-memory",
                "  state: ready",
                "  health: degraded (1 of 2 sources not started: org-memory)",
                "  uptime: 3h12m",
                "  version: 0.1.0",
                "  mount_point: /tmp/stash",
                "  directory consumption: 30.2% (30.2 MiB of 100 MiB)",
                "Sources",
                "  team-memory (agentcore-memory): started",
                "  org-memory (agentcore-memory): not started (no credentials found)",
                "Workspaces",
                "  global [claude]",
                "  /home/me/proj [claude, codex]",
            ]
        );
    }

    #[test]
    fn a_snapshot_without_a_live_handle_prints_only_the_mount_section() {
        let lines = snapshot(
            "team-memory",
            &empty_status(Some(MountResponse {
                state: MountState::Starting,
                uptime_seconds: 0.0,
                ..ready_mount()
            })),
        );

        assert_eq!(
            lines,
            [
                "Mount",
                "  name: team-memory",
                "  state: starting",
                "  health: waiting",
                "  uptime: 0s",
                "  mount_point: /tmp/stash",
            ]
        );
    }

    #[test]
    fn a_pending_mount_names_its_unbound_variables_and_a_failed_one_its_error() {
        let pending = snapshot(
            "m",
            &empty_status(Some(MountResponse {
                state: MountState::PendingConfigResolution,
                unbound: vec!["actorId".into(), "region".into()],
                ..ready_mount()
            })),
        );
        let failed = snapshot(
            "m",
            &empty_status(Some(MountResponse {
                state: MountState::Failed,
                error: Some("no source started".into()),
                ..ready_mount()
            })),
        );

        assert!(pending.contains(&"  health: waiting".to_string()));
        assert_eq!(
            pending.last().map(String::as_str),
            Some("  unbound: actorId, region")
        );
        assert!(failed.contains(&"  health: failed".to_string()));
        assert_eq!(
            failed.last().map(String::as_str),
            Some("  error: no source started")
        );
    }

    #[test]
    fn a_mount_that_does_not_exist_has_no_mount_section_also_when_the_daemon_answered() {
        let lines = snapshot_lines(
            "ghost",
            &MountStatus {
                daemon_version: Some("0.1.0".into()),
                ..empty_status(None)
            },
        );

        assert_eq!(lines, None);
    }

    fn source(name: &str, state: SourceState) -> SourceStatus {
        SourceStatus {
            name: name.into(),
            kind: "agentcore-memory".into(),
            state,
        }
    }

    #[test]
    fn health_follows_the_state_and_whether_each_source_started() {
        let up = source("a", SourceState::Ok);
        let down = |name: &str| {
            source(
                name,
                SourceState::Failed {
                    reason: "no credentials".into(),
                },
            )
        };

        assert_eq!(health(MountState::Failed, &[]).unwrap(), "  health: failed");
        for waiting in [MountState::PendingConfigResolution, MountState::Starting] {
            assert_eq!(health(waiting, &[]).unwrap(), "  health: waiting");
        }
        assert_eq!(
            health(MountState::Ready, std::slice::from_ref(&up)).unwrap(),
            "  health: ok"
        );
        assert_eq!(
            health(MountState::Ready, &[up, down("b"), down("c")]).unwrap(),
            "  health: degraded (2 of 3 sources not started: b, c)"
        );
    }

    #[test]
    fn the_health_value_and_the_key_carry_their_styles() {
        use crate::output::{DIM, GOOD, WARN};
        let up = source("a", SourceState::Ok);
        let down = source(
            "b",
            SourceState::Failed {
                reason: "no credentials".into(),
            },
        );

        let ok = health_line(MountState::Ready, std::slice::from_ref(&up)).unwrap();
        let degraded = health_line(MountState::Ready, &[up, down]).unwrap();

        assert!(ok.contains(&format!("{DIM}health:{DIM:#}")), "{ok:?}");
        assert!(ok.contains(&format!("{GOOD}ok{GOOD:#}")), "{ok:?}");
        assert!(
            degraded.contains(&format!("{WARN}degraded")),
            "{degraded:?}"
        );
    }

    #[test]
    fn a_ready_mount_with_no_start_results_has_no_health_line() {
        assert_eq!(health(MountState::Ready, &[]), None);
    }

    #[test]
    fn a_cache_with_no_limit_reads_as_not_applicable_and_not_a_division() {
        assert_eq!(directory_consumption(10, 0), "n/a (no limit set)");
        assert_eq!(directory_consumption(0, 0), "n/a (no limit set)");
    }

    #[test]
    fn directory_consumption_rounds_the_percent_and_labels_binary_units() {
        assert_eq!(directory_consumption(0, 100 * MIB), "0% (0 B of 100 MiB)");
        assert_eq!(
            directory_consumption(100 * MIB, 100 * MIB),
            "100% (100 MiB of 100 MiB)"
        );
        assert_eq!(
            directory_consumption(MIB * 4 / 10, 100 * MIB),
            "0.4% (409.6 KiB of 100 MiB)"
        );
        assert_eq!(
            directory_consumption(MIB / 2, 100 * MIB),
            "0.5% (512 KiB of 100 MiB)"
        );
        assert_eq!(
            directory_consumption(133_000, 100 * MIB),
            "0.1% (129.9 KiB of 100 MiB)"
        );
        assert_eq!(
            directory_consumption(2 * 1024 * MIB, 4 * 1024 * MIB),
            "50% (2 GiB of 4 GiB)"
        );
    }

    #[test]
    fn a_cache_over_its_limit_shows_a_percent_of_100_and_the_real_bytes() {
        assert_eq!(
            directory_consumption(150 * MIB, 100 * MIB),
            "100% (150 MiB of 100 MiB)"
        );
    }
}
