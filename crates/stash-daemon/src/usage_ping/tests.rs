use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use stash_backend::stub::{StubEndpoint, StubResponse};

use super::*;
use crate::control::Integration;
use crate::home::StashHome;
use crate::registry::RegistryActor;
use crate::state::{DaemonState, Scope, WorkspaceRoute};
use crate::test_config::MEMORY_ARN;
use crate::usage_analytics::{Analytics, Environment};

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

const NOW: u64 = 1_800_000_000;
const HOUR: u64 = 60 * 60;

const ON: Environment = Environment {
    do_not_track: false,
    ci: false,
};

fn home() -> StashHome {
    let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
    let control = Path::new("/tmp").join(format!("stash-ping-{}-{id}", std::process::id()));
    let home = StashHome::with_control_root(control.with_extension("data"), control).unwrap();
    let _ = std::fs::remove_dir_all(home.root());
    home.prepare_data_root().unwrap();
    crate::home::prepare_private_directory(&home.usage_analytics_dir(), "test").unwrap();
    home
}

async fn stub() -> StubEndpoint {
    StubEndpoint::serving(vec![StubResponse::status(204, "")]).await
}

/// A daemon that started `FIRST_PING_DELAY` before `NOW`, so its quiet
/// period is over.
fn new_pinger(home: &StashHome, stub: &StubEndpoint, environment: Environment) -> Pinger {
    started_at(home, stub, environment, NOW - FIRST_PING_DELAY)
}

fn started_at(
    home: &StashHome,
    stub: &StubEndpoint,
    environment: Environment,
    started: u64,
) -> Pinger {
    let state = DaemonState::default();
    let (registry, _running) = registry_of(home, state, crate::mount::start_sources, environment);
    pinger_of(registry, stub, started)
}

/// A registry, and its actor, which runs until [`Running::clean_up`] or the
/// end of the test.
fn registry_of(
    home: &StashHome,
    state: DaemonState,
    sources: crate::mount::StartSources,
    environment: Environment,
) -> (crate::registry::Registry, Running) {
    let stop = CancellationToken::new();
    let (registry, actor) = RegistryActor::new(
        home.clone(),
        state,
        sources,
        stash_telemetry::Recorders::default(),
        environment,
        stop.clone(),
    );
    let task = tokio::spawn(actor.run());
    (registry, Running { stop, task })
}

struct Running {
    stop: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl Running {
    /// Stop the registry and its mounts, then remove the data root and the
    /// mount point of each mount in `names`.
    async fn clean_up(self, home: &StashHome, names: &[&str]) {
        self.stop.cancel();
        self.task.await.unwrap();
        for name in names {
            let _ = std::fs::remove_dir_all(home.root().with_extension(name));
        }
        std::fs::remove_dir_all(home.root()).unwrap();
    }
}

fn pinger_of(registry: crate::registry::Registry, stub: &StubEndpoint, started: u64) -> Pinger {
    let endpoint = format!("{}/stash/ping", stub.base_url());
    Pinger::new(registry, &endpoint, Runtime::Other, started).unwrap()
}

/// A start that reaches no backend: each mount serves with no source.
fn no_sources(_: stash_config::MountConfig) -> crate::mount::SourcesFuture {
    Box::pin(async { Ok(crate::sources::Sources::default()) })
}

async fn turn(pinger: &Pinger, set: Analytics) {
    pinger
        .registry
        .usage_analytics(ON, Some(set))
        .await
        .unwrap();
}

fn write_schedule(home: &StashHome, next_send_at: u64) {
    let body = serde_json::json!({ "v": 1, "analytics": "on", "next_send_at": next_send_at });
    std::fs::write(home.usage_analytics_state(), body.to_string()).unwrap();
}

/// A daemon that wrote a `start_at` of `NOW`, so `start/1` is due.
fn start_due(home: &StashHome, stub: &StubEndpoint) -> Pinger {
    let body = serde_json::json!({ "v": 1, "analytics": "on", "start_at": NOW });
    std::fs::write(home.usage_analytics_state(), body.to_string()).unwrap();
    let mut pinger = new_pinger(home, stub, ON);
    pinger.start_at = Some(NOW);
    pinger
}

fn file_bytes(home: &StashHome) -> Option<Vec<u8>> {
    std::fs::read(home.usage_analytics_state()).ok()
}

fn schedule(home: &StashHome) -> Option<serde_json::Value> {
    let value: serde_json::Value = serde_json::from_slice(&file_bytes(home)?).unwrap();
    assert_eq!(value["v"], 1);
    Some(value)
}

fn next_send_at(home: &StashHome) -> Option<u64> {
    schedule(home)?["next_send_at"].as_u64()
}

fn about_a_day_after(now: u64) -> std::ops::RangeInclusive<u64> {
    now + 23 * HOUR..=now + 25 * HOUR
}

fn facts_of(kinds: Vec<&'static str>, harnesses: Vec<Harness>) -> Facts {
    Facts {
        harnesses,
        kinds,
        ..Facts::default()
    }
}

fn release() -> Release {
    Release::of("1.2.3").unwrap()
}

fn context(facts: Facts) -> serde_json::Value {
    serde_json::to_value(Context::new(release(), Runtime::Other, facts)).unwrap()
}

#[test]
fn a_ping_is_the_envelope_with_only_the_listed_fields_in_compact_json() {
    let ping = |event| Ping {
        v: VERSION,
        event,
        context: Context::new(
            release(),
            Runtime::AgentcoreRuntime,
            facts_of(vec!["mcp"], vec![Harness::Codex]),
        ),
    };
    let keys = |value: &serde_json::Value| {
        value
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>()
    };
    let heartbeat = Event::Heartbeat {
        data: Heartbeat::default(),
    };

    let text = serde_json::to_string(&ping(heartbeat)).unwrap();
    assert!(!text.contains('\n') && !text.contains(": "), "{text}");
    let body: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(keys(&body), ["context", "data", "event", "v"]);
    assert_eq!(body["v"], 1);
    assert_eq!(body["event"], "heartbeat/1");
    assert_eq!(body["data"], serde_json::json!({ "operations": [] }));
    assert_eq!(
        body["context"],
        serde_json::json!({
            "version": "1.2.3",
            "os": body["context"]["os"],
            "runtime": "agentcore-runtime",
            "harnesses_attached": ["codex"],
            "sources": [{ "kind": "mcp", "count": 1 }],
        })
    );

    let start = serde_json::to_value(ping(Event::Start)).unwrap();
    assert_eq!(keys(&start), ["context", "event", "v"]);
    assert_eq!(start["event"], "start/1");
}

#[test]
fn the_os_the_runtime_and_the_version_serialize_only_their_allowed_values() {
    for (name, os) in [("linux", "linux"), ("macos", "macos"), ("freebsd", "other")] {
        assert_eq!(serde_json::to_value(Os::of(name)).unwrap(), os, "{name}");
    }
    assert_eq!(serde_json::to_value(Runtime::Other).unwrap(), "other");
    for (text, version) in [
        ("0.2.0-rc.1", Some("0.2.0")),
        ("0.2.0+build.7", Some("0.2.0")),
        ("10.20.30", Some("10.20.30")),
        ("1.2", None),
        ("1.2.3.4", None),
        ("1.x.3", None),
    ] {
        let serialized = Release::of(text).map(|release| serde_json::to_value(release).unwrap());
        assert_eq!(serialized, version.map(Into::into), "{text}");
    }
}

#[test]
fn sources_are_one_row_for_each_kind_up_to_1000_and_each_unnamed_kind_is_other() {
    let mut kinds = vec!["mcp"; 1005];
    kinds.extend([
        "gateway.aws-context",
        "agentcore-memory",
        "gateway.web-search",
        "gateway.bedrock-knowledge-bases",
        "plugin",
        "a-future-kind",
        "another-future-kind",
    ]);

    assert_eq!(
        context(facts_of(kinds, vec![]))["sources"],
        serde_json::json!([
            { "kind": "agentcore-memory", "count": 1 },
            { "kind": "mcp", "count": 1000 },
            { "kind": "plugin", "count": 1 },
            { "kind": "gateway.web-search", "count": 1 },
            { "kind": "gateway.bedrock-knowledge-bases", "count": 1 },
            { "kind": "gateway.aws-context", "count": 1 },
            { "kind": "other", "count": 2 },
        ])
    );
}

#[test]
fn each_harness_shows_once() {
    for (harnesses, expected) in [
        (vec![], serde_json::json!([])),
        (
            vec![Harness::Kiro, Harness::Claude, Harness::Kiro],
            serde_json::json!(["claude", "kiro"]),
        ),
    ] {
        assert_eq!(
            context(facts_of(vec![], harnesses))["harnesses_attached"],
            expected
        );
    }
}

fn memory_config(mount_point: &Path, keys: &str) -> String {
    format!(
        "version = 1\nmount_point = {:?}\n\n[sources.secret-source]\nkind = \"agentcore-memory\"\narn = {MEMORY_ARN:?}\nauth = {{ sigv4 = {{}} }}\n{keys}",
        mount_point.display().to_string()
    )
}

#[tokio::test]
async fn a_ping_counts_the_sources_and_harnesses_of_the_registry_and_names_none_of_them() {
    let home = home();
    let stub = stub().await;
    write_schedule(&home, NOW - 10);
    let mount_point = |name: &str| home.root().with_extension(name);
    // A mount whose config does not parse fails its restore, and holds no config.
    std::fs::create_dir_all(home.mount_dir("broken")).unwrap();
    std::fs::write(
        home.mount_config_file("broken"),
        "version = 1\nmount_point = [\n",
    )
    .unwrap();
    let mut state = DaemonState::default();
    let broken = crate::state::MountRecord {
        mount_point: mount_point("broken"),
        removing: false,
    };
    state.mounts.insert("broken".into(), broken);
    let (registry, running) = registry_of(&home, state, no_sources, ON);
    let ready = memory_config(&mount_point("secret-folder"), "");
    registry.create("secret-team".into(), ready).await.unwrap();
    // A mount that waits for `bind` has no config yet, and counts no source.
    let waiting = memory_config(
        &mount_point("waiting"),
        "write = { actor = \"${actorId}\" }\n",
    );
    registry.create("waiting".into(), waiting).await.unwrap();
    assert_eq!(registry.mounts().len(), 3);
    let route = WorkspaceRoute {
        mount: "secret-team".into(),
        harnesses: vec![Harness::Claude],
        attached_at: 7,
    };
    registry
        .set_workspace(
            Scope::Workspace(mount_point("secret-workspace")),
            Some(route),
        )
        .await
        .unwrap();

    pinger_of(registry, &stub, NOW - FIRST_PING_DELAY)
        .tick(NOW, true)
        .await;

    let requests = stub.requests();
    assert_eq!(requests.len(), 1, "{requests:?}");
    let text = requests[0].json().to_string();
    for forbidden in [
        "secret",
        "arn:",
        "123456789012",
        "us-east-1",
        "/tmp",
        "mymem",
    ] {
        assert!(
            !text.contains(forbidden),
            "the ping holds {forbidden:?}: {text}"
        );
    }
    let context = &requests[0].json()["context"];
    assert_eq!(
        context["sources"],
        serde_json::json!([{ "kind": "agentcore-memory", "count": 1 }])
    );
    assert_eq!(context["harnesses_attached"], serde_json::json!(["claude"]));
    running
        .clean_up(&home, &["secret-folder", "waiting", "broken"])
        .await;
}

#[tokio::test]
async fn start_goes_once_after_a_mount_is_ready_for_five_minutes_and_a_restart_does_not_shorten_it()
{
    let home = home();
    let stub = stub().await;
    let mut pinger = new_pinger(&home, &stub, ON);

    let wait = pinger.tick(NOW, false).await;
    assert_eq!(wait, MAX_SLEEP);
    let wait = pinger.tick(NOW, true).await;
    assert_eq!(wait, Duration::from_secs(5 * 60));
    let restart = NOW + 5 * 60 - 1;
    let due = restart + 5 * 60;
    let mut next_daemon = new_pinger(&home, &stub, ON);
    next_daemon.tick(restart, true).await;
    next_daemon.tick(due - 1, true).await;
    assert!(stub.requests().is_empty());
    assert_eq!(next_send_at(&home), None);

    let wait = next_daemon.tick(due, true).await;

    let requests = stub.requests();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path, "/stash/ping");
    assert_eq!(requests[0].json()["event"], "start/1");
    assert_eq!(requests[0].json().get("data"), None);
    let next = next_send_at(&home).unwrap();
    assert!(about_a_day_after(due).contains(&next), "{next}");
    assert_eq!(schedule(&home).unwrap()["analytics"], "on");
    assert_eq!(wait, MAX_SLEEP);

    next_daemon.tick(due + HOUR, true).await;
    assert_eq!(stub.requests().len(), 1);
    std::fs::remove_dir_all(home.root()).unwrap();
}

#[tokio::test]
async fn a_start_at_in_the_past_from_an_earlier_daemon_waits_five_minutes_again() {
    let home = home();
    let stub = stub().await;
    let body = serde_json::json!({ "v": 1, "analytics": "on", "start_at": NOW - 3 * HOUR });
    std::fs::write(home.usage_analytics_state(), body.to_string()).unwrap();
    let mut pinger = new_pinger(&home, &stub, ON);

    pinger.tick(NOW, true).await;
    pinger.tick(NOW + 5 * 60 - 1, true).await;
    assert!(stub.requests().is_empty());
    pinger.tick(NOW + 5 * 60, true).await;

    assert_eq!(stub.requests().len(), 1);
    assert_eq!(stub.requests()[0].json()["event"], "start/1");
    std::fs::remove_dir_all(home.root()).unwrap();
}

#[tokio::test]
async fn a_disable_during_the_first_ping_delay_sends_no_start() {
    let home = home();
    let stub = stub().await;
    let mut pinger = new_pinger(&home, &stub, ON);

    pinger.tick(NOW, true).await;
    turn(&pinger, Analytics::Off).await;
    pinger.tick(NOW + FIRST_PING_DELAY, true).await;

    assert!(stub.requests().is_empty());
    std::fs::remove_dir_all(home.root()).unwrap();
}

#[tokio::test]
async fn a_stop_during_the_start_send_sends_no_second_start() {
    let home = home();
    let slow = StubEndpoint::serving(vec![
        StubResponse::status(204, "").with_delay(Duration::from_secs(2)),
    ])
    .await;
    let mut pinger = start_due(&home, &slow);

    let stopped = tokio::time::timeout(Duration::from_millis(500), pinger.tick(NOW, true)).await;
    assert!(stopped.is_err(), "the send ended before the stop");
    wait_for_requests(&slow, 1).await;

    let mut next_daemon = new_pinger(&home, &slow, ON);
    next_daemon.tick(NOW + 60, true).await;

    assert_eq!(slow.requests().len(), 1);
    std::fs::remove_dir_all(home.root()).unwrap();
}

#[tokio::test]
async fn enable_after_disable_before_any_ping_still_sends_start() {
    let home = home();
    let stub = stub().await;
    let mut pinger = start_due(&home, &stub);
    turn(&pinger, Analytics::Off).await;
    pinger.tick(NOW, true).await;
    assert!(stub.requests().is_empty());

    turn(&pinger, Analytics::On).await;
    pinger.tick(NOW, true).await;

    assert_eq!(stub.requests().len(), 1);
    assert_eq!(stub.requests()[0].json()["event"], "start/1");
    std::fs::remove_dir_all(home.root()).unwrap();
}

#[tokio::test]
async fn a_schedule_more_than_25_hours_ahead_is_reset() {
    let home = home();
    let stub = stub().await;
    write_schedule(&home, NOW + 30 * HOUR);
    let mut pinger = new_pinger(&home, &stub, ON);

    pinger.tick(NOW, true).await;

    let next = next_send_at(&home).unwrap();
    assert!(about_a_day_after(NOW).contains(&next), "{next}");
    assert!(stub.requests().is_empty());
    std::fs::remove_dir_all(home.root()).unwrap();
}

#[tokio::test]
async fn a_schedule_within_25_hours_is_kept() {
    let home = home();
    let stub = stub().await;
    write_schedule(&home, NOW + 25 * HOUR);
    let mut pinger = new_pinger(&home, &stub, ON);

    pinger.tick(NOW, true).await;

    assert_eq!(next_send_at(&home), Some(NOW + 25 * HOUR));
    std::fs::remove_dir_all(home.root()).unwrap();
}

#[tokio::test]
async fn an_unreadable_file_sends_nothing_and_writes_nothing() {
    let home = home();
    let stub = stub().await;
    for bad in [
        "{".to_owned(),
        serde_json::json!({ "v": 2, "analytics": "on", "next_send_at": 1 }).to_string(),
    ] {
        std::fs::write(home.usage_analytics_state(), &bad).unwrap();
        let mut pinger = new_pinger(&home, &stub, ON);

        let wait = pinger.tick(NOW, true).await;

        assert_eq!(wait, MAX_SLEEP);
        assert_eq!(file_bytes(&home), Some(bad.clone().into_bytes()));
    }
    assert!(stub.requests().is_empty());
    std::fs::remove_dir_all(home.root()).unwrap();
}

#[tokio::test]
async fn a_due_heartbeat_sends_an_empty_list_of_operations_and_moves_a_day() {
    let home = home();
    let stub = stub().await;
    write_schedule(&home, NOW - 10);
    let mut pinger = new_pinger(&home, &stub, ON);

    let wait = pinger.tick(NOW, false).await;

    let requests = stub.requests();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(requests[0].json()["event"], "heartbeat/1");
    assert_eq!(
        requests[0].json()["data"],
        serde_json::json!({ "operations": [] })
    );
    assert_eq!(requests[0].header("content-type"), Some("application/json"));
    let next = next_send_at(&home).unwrap();
    assert!(about_a_day_after(NOW).contains(&next), "{next}");
    assert_eq!(wait, MAX_SLEEP);
    std::fs::remove_dir_all(home.root()).unwrap();
}

#[tokio::test]
async fn a_check_before_the_heartbeat_sends_nothing_and_waits_at_most_one_hour() {
    let home = home();
    let stub = stub().await;
    write_schedule(&home, NOW + 100);
    let mut pinger = new_pinger(&home, &stub, ON);

    assert_eq!(pinger.tick(NOW, true).await, Duration::from_secs(100));
    assert_eq!(
        pinger.tick(NOW - 5 * HOUR, true).await,
        Duration::from_secs(3600)
    );

    assert!(stub.requests().is_empty());
    assert_eq!(next_send_at(&home), Some(NOW + 100));
    std::fs::remove_dir_all(home.root()).unwrap();
}

#[tokio::test]
async fn the_daemon_keeps_analytics_off_on_disk_and_sends_nothing() {
    let home = home();
    let stub = stub().await;
    write_schedule(&home, NOW - 10);
    let mut pinger = new_pinger(&home, &stub, ON);
    turn(&pinger, Analytics::Off).await;
    let disabled = file_bytes(&home);

    let wait = pinger.tick(NOW, true).await;
    pinger.tick(NOW + 31 * HOUR, true).await;

    assert_eq!(wait, MAX_SLEEP);
    assert_eq!(file_bytes(&home), disabled);
    assert_eq!(schedule(&home).unwrap()["analytics"], "off");
    assert!(stub.requests().is_empty());
    std::fs::remove_dir_all(home.root()).unwrap();
}

#[tokio::test]
async fn a_daemon_started_with_do_not_track_records_off_and_sends_nothing() {
    let home = home();
    let stub = stub().await;
    write_schedule(&home, NOW - 10);
    let environment = Environment {
        do_not_track: true,
        ci: false,
    };
    let mut pinger = new_pinger(&home, &stub, environment);

    pinger.tick(NOW, true).await;

    assert!(stub.requests().is_empty());
    assert_eq!(schedule(&home).unwrap()["reason"], "do_not_track");
    std::fs::remove_dir_all(home.root()).unwrap();
}

#[tokio::test]
async fn a_send_that_fails_still_moves_the_schedule_and_is_not_tried_again() {
    let home = home();
    let stub = StubEndpoint::serving(vec![StubResponse::status(500, "{}")]).await;
    write_schedule(&home, NOW - 10);
    let mut pinger = new_pinger(&home, &stub, ON);

    pinger.tick(NOW, true).await;
    pinger.tick(NOW + HOUR, true).await;

    assert_eq!(stub.requests().len(), 1);
    let next = next_send_at(&home).unwrap();
    assert!(about_a_day_after(NOW).contains(&next), "{next}");
    std::fs::remove_dir_all(home.root()).unwrap();
}

async fn wait_for_requests(stub: &StubEndpoint, count: usize) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while stub.requests().len() < count {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

/// `serve` of `pinger` at `NOW`, and its `stop`.
fn serve_in_background(pinger: Pinger) -> (tokio::task::JoinHandle<()>, CancellationToken) {
    let stop = CancellationToken::new();
    let registry = pinger.registry.clone();
    let task = {
        let stop = stop.clone();
        tokio::spawn(async move {
            serve(pinger, &registry, &stop, || NOW).await;
        })
    };
    (task, stop)
}

async fn ended(task: tokio::task::JoinHandle<()>) {
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
}

/// Holds the start of each mount of [`gated_sources`] until it gets a permit.
static GATE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(0);

fn gated_sources(config: stash_config::MountConfig) -> crate::mount::SourcesFuture {
    Box::pin(async move {
        let _open = GATE.acquire().await;
        crate::mount::start_sources(config).await
    })
}

#[tokio::test]
async fn the_task_sends_a_due_start_when_a_mount_becomes_ready_with_no_poll() {
    let home = home();
    let stub = stub().await;
    let body = serde_json::json!({ "v": 1, "analytics": "on", "start_at": NOW });
    std::fs::write(home.usage_analytics_state(), body.to_string()).unwrap();
    let (registry, running) = registry_of(&home, DaemonState::default(), gated_sources, ON);
    let mut pinger = pinger_of(registry.clone(), &stub, NOW - FIRST_PING_DELAY);
    pinger.start_at = Some(NOW);
    let (task, stop) = serve_in_background(pinger);
    let mount_point = home.root().with_extension("team");
    let config = format!(
        "version = 1\nmount_point = {:?}\n",
        mount_point.display().to_string()
    );
    registry.create("team".into(), config).await.unwrap();
    // The task checks the starting mount, and waits for its next deadline.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(stub.requests().is_empty());

    GATE.add_permits(1);

    wait_for_requests(&stub, 1).await;
    stop.cancel();
    ended(task).await;
    assert_eq!(stub.requests()[0].json()["event"], "start/1");
    running.clean_up(&home, &["team"]).await;
}

#[tokio::test]
async fn the_task_checks_at_once_and_ends_at_the_stop() {
    let home = home();
    let stub = stub().await;
    write_schedule(&home, NOW - 10);
    let (task, stop) = serve_in_background(new_pinger(&home, &stub, ON));

    wait_for_requests(&stub, 1).await;
    assert_eq!(stub.requests()[0].json()["event"], "heartbeat/1");
    stop.cancel();
    ended(task).await;

    assert_eq!(stub.requests().len(), 1);
    std::fs::remove_dir_all(home.root()).unwrap();
}

#[tokio::test]
async fn a_stop_while_a_ping_is_due_waits_for_its_answer() {
    let home = home();
    let slow = StubEndpoint::serving(vec![
        StubResponse::status(204, "").with_delay(Duration::from_millis(400)),
    ])
    .await;
    write_schedule(&home, NOW - 10);
    let (task, stop) = serve_in_background(new_pinger(&home, &slow, ON));

    wait_for_requests(&slow, 1).await;
    let stopped = std::time::Instant::now();
    stop.cancel();
    ended(task).await;

    assert!(
        stopped.elapsed() >= Duration::from_millis(200),
        "the send was dropped"
    );
    assert_eq!(slow.requests().len(), 1);
    std::fs::remove_dir_all(home.root()).unwrap();
}

#[tokio::test]
async fn a_ping_carries_no_user_agent() {
    let home = home();
    let stub = stub().await;
    write_schedule(&home, NOW - 10);
    let mut pinger = new_pinger(&home, &stub, ON);

    pinger.tick(NOW, true).await;

    let requests = stub.requests();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(requests[0].header("user-agent"), None, "{requests:?}");
    std::fs::remove_dir_all(home.root()).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_proxy_variables_have_no_effect_on_the_ping() {
    let proxy = stub().await;
    let mut child = std::process::Command::new(std::env::current_exe().unwrap());
    child
        .args([
            "--ignored",
            "--exact",
            "usage_ping::tests::the_ping_with_proxy_variables",
            "--nocapture",
        ])
        .env_remove("NO_PROXY")
        .env_remove("no_proxy");
    for name in [
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        child.env(name, proxy.base_url());
    }

    let output = child.output().unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}");
    assert!(
        stdout.contains("1 passed"),
        "the child did not run: {stdout}"
    );
    assert!(proxy.requests().is_empty(), "the proxy got a request");
}

/// Runs only as the child of the test above: a test may not change its own
/// environment.
#[tokio::test]
#[ignore = "runs only as the child of the proxy test"]
async fn the_ping_with_proxy_variables() {
    let home = home();
    let stub = stub().await;
    write_schedule(&home, NOW - 10);
    let mut pinger = new_pinger(&home, &stub, ON);

    pinger.tick(NOW, true).await;

    assert_eq!(stub.requests().len(), 1);
    std::fs::remove_dir_all(home.root()).unwrap();
}

#[test]
fn each_kind_of_the_config_has_its_own_source_kind() {
    for kind in stash_config::AnySourceConfig::KINDS {
        assert_ne!(SourceKind::of(kind), SourceKind::Other, "{kind}");
    }
}

/// The `disable` is in the inbox of the registry right after the check, so the
/// registry records it before the pinger reads the answer of the check.
#[tokio::test]
async fn a_disable_after_the_check_writes_the_schedule_stops_its_ping() {
    let home = home();
    let stub = stub().await;
    write_schedule(&home, NOW - 10);
    let mut pinger = new_pinger(&home, &stub, ON);
    let registry = pinger.registry.clone();

    let (_, disabled) = tokio::join!(
        pinger.tick(NOW, true),
        registry.usage_analytics(ON, Some(Analytics::Off))
    );

    assert_eq!(disabled.unwrap().analytics, Analytics::Off);
    assert_ne!(next_send_at(&home), Some(NOW - 10), "the check ran first");
    assert!(stub.requests().is_empty());
    std::fs::remove_dir_all(home.root()).unwrap();
}

#[tokio::test]
async fn a_check_with_no_ready_mount_and_no_schedule_leaves_the_files_alone() {
    let home = home();
    let stub = stub().await;
    let mut pinger = new_pinger(&home, &stub, ON);

    for at in [NOW, NOW + 10, NOW + HOUR] {
        assert_eq!(pinger.tick(at, false).await, MAX_SLEEP);
    }

    assert!(!home.usage_analytics_state().exists());
    std::fs::remove_dir_all(home.root()).unwrap();
}

#[tokio::test]
async fn a_daemon_sends_no_ping_in_its_first_five_minutes_also_when_one_is_overdue() {
    let home = home();
    let stub = stub().await;
    write_schedule(&home, NOW - 3 * HOUR);
    let mut pinger = started_at(&home, &stub, ON, NOW);

    let wait = pinger.tick(NOW, true).await;
    assert_eq!(wait, Duration::from_secs(5 * 60));
    pinger.tick(NOW + 5 * 60 - 1, true).await;
    assert!(stub.requests().is_empty());
    pinger.tick(NOW + 5 * 60, true).await;

    assert_eq!(stub.requests().len(), 1);
    assert_eq!(stub.requests()[0].json()["event"], "heartbeat/1");
    std::fs::remove_dir_all(home.root()).unwrap();
}

#[tokio::test]
async fn a_ping_does_not_follow_a_redirect() {
    let home = home();
    let second = stub().await;
    let first = StubEndpoint::serving(vec![
        StubResponse::status(302, "").with_header("location", &format!("{}/x", second.base_url())),
    ])
    .await;
    write_schedule(&home, NOW - 10);
    let mut pinger = new_pinger(&home, &first, ON);

    pinger.tick(NOW, true).await;

    assert_eq!(first.requests().len(), 1);
    assert!(second.requests().is_empty(), "{:?}", second.requests());
    std::fs::remove_dir_all(home.root()).unwrap();
}

#[test]
fn integrations_show_once_after_the_attached_harnesses() {
    let with_integrations = |harnesses| Facts {
        integrations: [Integration::Langgraph, Integration::Strands].into(),
        ..facts_of(vec![], harnesses)
    };

    assert_eq!(
        context(with_integrations(vec![]))["harnesses_attached"],
        serde_json::json!(["langgraph", "strands"])
    );
    assert_eq!(
        context(with_integrations(vec![Harness::Kiro, Harness::Claude]))["harnesses_attached"],
        serde_json::json!(["claude", "kiro", "langgraph", "strands"])
    );
}

fn record_with_strands(extra: &str) -> Record {
    serde_json::from_str(&format!(
        r#"{{"v":1,"analytics":"on","integrations_since_ping":["strands"]{extra}}}"#
    ))
    .unwrap()
}

#[test]
fn a_due_ping_takes_the_integrations_and_a_check_that_is_not_due_keeps_them() {
    let now = 1_000_000;

    let (next, check) = decide(&record_with_strands(""), now, true, None, 0);
    assert!(check.event.is_none(), "the first check only sets start_at");
    assert!(
        !next
            .expect("start_at is written")
            .integrations_since_ping
            .is_empty()
    );

    let start_at = now + 300;
    let start = record_with_strands(&format!(r#","start_at":{start_at}"#));
    let (next, check) = decide(&start, start_at, true, Some(start_at), 0);
    assert_eq!(
        check.facts.integrations,
        [Integration::Strands].into(),
        "start/1 names strands"
    );
    assert!(
        next.unwrap().integrations_since_ping.is_empty(),
        "and clears them"
    );

    let heartbeat = record_with_strands(&format!(r#","next_send_at":{now}"#));
    let (next, check) = decide(&heartbeat, now, true, None, 0);
    assert_eq!(
        check.facts.integrations,
        [Integration::Strands].into(),
        "a heartbeat names strands"
    );
    assert!(
        next.unwrap().integrations_since_ping.is_empty(),
        "and clears them"
    );

    let early = record_with_strands(&format!(r#","next_send_at":{}"#, now + 60));
    let (next, check) = decide(&early, now, true, None, 0);
    assert!(
        check.facts.integrations.is_empty() && next.is_none(),
        "no ping, so the record keeps them"
    );
}
