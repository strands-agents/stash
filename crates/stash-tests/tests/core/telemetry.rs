//! `[telemetry.export]`: what a mount posts to an OTLP/HTTP collector, and with
//! which credential. The collector is a fake one on a loopback port, which
//! records each request, and the memory is a `MockGateway`.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use stash_tests::init_logging;
use stash_tests::mock_gateway::{MockGateway, TOKEN};
use stash_tests::mount::{Mount, SOURCE};
use stash_tests::search;

/// The variable that holds the token of the `MockGateway` in each daemon.
const TOKEN_VARIABLE: &str = "STASH_TEST_GATEWAY_TOKEN";

/// One request that the collector received.
#[derive(Clone, Debug)]
struct Post {
    path: String,
    /// Each header, with its name in lower case.
    headers: Vec<(String, String)>,
    body: usize,
}

impl Post {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

/// How the collector answers each post that it records.
#[derive(Clone, Copy)]
enum Answer {
    /// With this HTTP status.
    Status(u16),
    /// Never, so the post of the mount times out.
    Never,
}

/// A collector that answers each post as it is told, and records it.
struct Collector {
    url: String,
    posts: Arc<Mutex<Vec<Post>>>,
}

impl Collector {
    fn start() -> Collector {
        Collector::answering(Answer::Status(200))
    }

    fn answering(how: Answer) -> Collector {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the collector");
        let url = format!("http://{}", listener.local_addr().unwrap());
        let posts = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&posts);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let recorded = Arc::clone(&recorded);
                thread::spawn(move || answer(stream, &recorded, how));
            }
        });
        Collector { url, posts }
    }

    fn posts(&self) -> Vec<Post> {
        self.posts.lock().unwrap().clone()
    }

    fn paths(&self) -> Vec<String> {
        self.posts().into_iter().map(|post| post.path).collect()
    }
}

/// Answers each request of one connection, which a client can keep open.
fn answer(stream: TcpStream, recorded: &Mutex<Vec<Post>>, how: Answer) {
    let mut writer = stream.try_clone().expect("clone the connection");
    let mut reader = BufReader::new(stream);
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let path = line
            .split_whitespace()
            .nth(1)
            .unwrap_or_default()
            .to_string();
        let mut headers = Vec::new();
        let mut length = 0;
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).unwrap_or(0) == 0 || header.trim().is_empty() {
                break;
            }
            if let Some((name, value)) = header.split_once(':') {
                let (name, value) = (name.trim().to_lowercase(), value.trim().to_string());
                if name == "content-length" {
                    length = value.parse().unwrap_or(0);
                }
                headers.push((name, value));
            }
        }
        let mut body = vec![0; length];
        if reader.read_exact(&mut body).is_err() {
            return;
        }
        recorded.lock().unwrap().push(Post {
            path,
            headers,
            body: length,
        });
        match how {
            Answer::Status(status) => {
                let head = format!("HTTP/1.1 {status} Answer\r\ncontent-length: 0\r\n\r\n");
                let _ = writer.write_all(head.as_bytes());
            }
            Answer::Never => {
                thread::sleep(Duration::from_secs(60));
                return;
            }
        }
    }
}

/// A mount that sends its telemetry to `collector` with the keys `keys`,
/// after a search that makes its spans, and once its daemon stopped, which
/// sends what is left.
fn after_a_search_and_a_stop(collector: &Collector, keys: &str) -> Mount {
    after_a_search_and_a_stop_at(&collector.url, keys)
}

/// [`after_a_search_and_a_stop`], with a collector at `endpoint`.
fn after_a_search_and_a_stop_at(endpoint: &str, keys: &str) -> Mount {
    after_a_search_and_a_stop_with(endpoint, keys, |_| {})
}

/// [`after_a_search_and_a_stop_at`], which runs `before_stop` on the mount
/// after the search.
fn after_a_search_and_a_stop_with(
    endpoint: &str,
    keys: &str,
    before_stop: impl FnOnce(&Mount),
) -> Mount {
    let gateway = MockGateway::start();
    gateway.remember(Vec::new());
    let mut mount = Mount::builder()
        .source(gateway.memory_source(SOURCE).hydrating("/actor/e2e/"))
        .telemetry(&format!("endpoint = {endpoint:?}\n{keys}"))
        .start();
    mount.await_state("ready");
    search::json(&mount, &search::path("actor/e2e/*"), "deploy");
    before_stop(&mount);
    mount.stop_daemon();
    mount
}

#[test]
fn a_mount_posts_its_metrics_and_traces_with_its_bearer_token() {
    init_logging();
    let collector = Collector::start();
    let mount = after_a_search_and_a_stop(
        &collector,
        &format!("auth = {{ bearer = {{ env = {TOKEN_VARIABLE:?} }} }}"),
    );

    let posts = collector.posts();
    for path in ["/v1/metrics", "/v1/traces"] {
        let sent: Vec<&Post> = posts.iter().filter(|post| post.path == path).collect();
        assert!(
            !sent.is_empty(),
            "no post to {path}: {:?}\n{}",
            collector.paths(),
            mount.log()
        );
        for post in sent {
            assert_eq!(
                post.header("authorization"),
                Some(format!("Bearer {TOKEN}").as_str()),
                "{post:?}"
            );
            assert_eq!(
                post.header("content-type"),
                Some("application/x-protobuf"),
                "{post:?}"
            );
            assert!(post.body > 0, "an empty post: {post:?}");
        }
    }
    assert!(
        !mount.log().contains(TOKEN),
        "no log shows the token\n{}",
        mount.log()
    );
}

#[test]
fn a_mount_that_exports_only_metrics_posts_no_traces_and_sends_its_own_header() {
    init_logging();
    let collector = Collector::start();
    let mount = after_a_search_and_a_stop(
        &collector,
        &format!(
            "signals = [\"metrics\"]\n\
             auth = {{ header = {{ name = \"x-api-key\", env = {TOKEN_VARIABLE:?} }} }}"
        ),
    );

    let posts = collector.posts();
    assert!(
        posts.iter().any(|post| post.path == "/v1/metrics"),
        "no metrics: {:?}\n{}",
        collector.paths(),
        mount.log()
    );
    assert!(
        posts.iter().all(|post| post.path != "/v1/traces"),
        "traces went out: {:?}",
        collector.paths()
    );
    for post in &posts {
        assert_eq!(post.header("x-api-key"), Some(TOKEN), "{post:?}");
        assert_eq!(
            post.header("authorization"),
            None,
            "only the named header: {post:?}"
        );
    }
}

/// The mount wrote its last snapshot to its own metrics file, which does not
/// depend on the collector.
fn assert_metrics_file_written(mount: &Mount) {
    let file = mount.mount_dir().join("metrics/metrics.jsonl");
    let text = std::fs::read_to_string(&file).unwrap_or_default();
    assert!(
        text.lines()
            .any(|line| line.contains("stash.operation.requests")),
        "no snapshot in {}\n{}",
        file.display(),
        mount.log()
    );
}

/// The daemon logged that each export fails, with `reason`.
fn assert_each_export_fails(mount: &Mount, reason: &str) {
    let log = mount.log();
    for export in [
        "the metrics export to 127.0.0.1",
        "the trace export to 127.0.0.1",
    ] {
        assert!(
            log.contains(&format!("{export} fails: {reason}")),
            "no {export:?} that fails with {reason:?}\n{log}"
        );
    }
}

#[test]
fn a_collector_that_answers_an_error_is_logged_with_its_status_and_the_metrics_file_still_gets_the_snapshot()
 {
    init_logging();
    let collector = Collector::answering(Answer::Status(503));
    let mount = after_a_search_and_a_stop(&collector, "");

    assert!(
        !collector.posts().is_empty(),
        "the mount posted nothing\n{}",
        mount.log()
    );
    assert_each_export_fails(&mount, "the collector answered HTTP 503");
    assert_metrics_file_written(&mount);
}

#[test]
fn a_collector_that_is_not_reachable_is_logged_by_its_host_and_not_its_url() {
    init_logging();
    // A port that was free a moment ago, and that nothing listens on.
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mount = after_a_search_and_a_stop_at(&format!("http://127.0.0.1:{port}"), "");

    assert_each_export_fails(&mount, "the collector is not reachable");
    // Only the lines of Stash: in CI, `RUST_LOG` also turns on the connection
    // log of the HTTP client, which names the address that it connects to.
    let log = mount.log();
    let failures: Vec<&str> = log
        .lines()
        .filter(|line| line.contains(" fails: "))
        .collect();
    assert!(
        failures
            .iter()
            .all(|line| !line.contains(&format!(":{port}"))),
        "a failure names the URL of the collector: {failures:#?}"
    );
    assert_metrics_file_written(&mount);
}

#[test]
fn a_collector_that_does_not_answer_in_time_is_logged_as_a_timeout_and_the_daemon_still_stops() {
    init_logging();
    let collector = Collector::answering(Answer::Never);
    // `after_a_search_and_a_stop` fails if the daemon does not stop.
    let mount = after_a_search_and_a_stop(&collector, "timeout_seconds = 1");

    assert_each_export_fails(&mount, "the request timed out");
    assert_metrics_file_written(&mount);
}

#[test]
fn a_credential_file_that_cannot_be_read_sends_no_post_and_its_path_is_not_logged() {
    init_logging();
    let collector = Collector::start();
    let missing = stash_tests::mount::scratch_dir().join("no-token");
    let mount = after_a_search_and_a_stop(
        &collector,
        &format!(
            "auth = {{ bearer = {{ file = {:?} }} }}",
            missing.display().to_string()
        ),
    );

    assert!(
        collector.posts().is_empty(),
        "a post went out with no credential: {:?}",
        collector.paths()
    );
    assert_each_export_fails(&mount, "the credential of the export cannot be read");
    assert!(
        !mount.log().contains(&missing.display().to_string()),
        "the log shows where the credential is kept\n{}",
        mount.log()
    );
    assert_metrics_file_written(&mount);
}

#[test]
fn a_post_that_outlasts_the_stop_loses_the_last_snapshot_and_the_daemon_still_stops() {
    init_logging();
    let collector = Collector::answering(Answer::Never);
    // The post may take 5 s, and a stop waits 3 s for the last snapshot.
    let mount = after_a_search_and_a_stop(&collector, "timeout_seconds = 5");

    assert!(
        mount
            .log()
            .contains("the last metrics snapshot is lost: the stop passed 3s"),
        "{}",
        mount.log()
    );
    assert_metrics_file_written(&mount);
}

#[test]
fn a_credential_that_is_not_a_header_value_sends_no_post() {
    init_logging();
    let collector = Collector::start();
    let file = stash_tests::mount::scratch_dir().join("token");
    std::fs::write(&file, "one\ntwo").unwrap();
    let mount = after_a_search_and_a_stop(
        &collector,
        &format!(
            "auth = {{ header = {{ name = \"x-api-key\", file = {:?} }} }}",
            file.display().to_string()
        ),
    );

    assert!(
        collector.posts().is_empty(),
        "a post went out with a broken header: {:?}",
        collector.paths()
    );
    assert_each_export_fails(&mount, "the credential of the export cannot be read");
}

#[test]
fn a_bearer_token_from_a_file_is_sent_without_its_line_end() {
    init_logging();
    let collector = Collector::start();
    let file = stash_tests::mount::scratch_dir().join("token");
    std::fs::write(&file, "tok-from-file\n").unwrap();
    let mount = after_a_search_and_a_stop(
        &collector,
        &format!(
            "auth = {{ bearer = {{ file = {:?} }} }}",
            file.display().to_string()
        ),
    );

    let posts = collector.posts();
    assert!(
        !posts.is_empty(),
        "the mount posted nothing\n{}",
        mount.log()
    );
    for post in &posts {
        assert_eq!(
            post.header("authorization"),
            Some("Bearer tok-from-file"),
            "{post:?}"
        );
    }
}

#[test]
fn a_metrics_file_that_cannot_be_written_is_logged_and_the_collector_still_gets_the_snapshot() {
    init_logging();
    let collector = Collector::start();
    let mount =
        after_a_search_and_a_stop_with(&collector.url, "signals = [\"metrics\"]", |mount| {
            // The file opens at the first snapshot, which is the one of the stop,
            // so a file in the place of its folder makes the open fail.
            let folder = mount.mount_dir().join("metrics");
            let _ = std::fs::remove_dir_all(&folder);
            std::fs::write(&folder, "").unwrap();
        });

    assert!(
        mount.log().contains("the metrics file ") && mount.log().contains(" fails: "),
        "no failure of the metrics file\n{}",
        mount.log()
    );
    assert!(
        collector.paths().iter().any(|path| path == "/v1/metrics"),
        "no metrics went to the collector: {:?}\n{}",
        collector.paths(),
        mount.log()
    );
}
