use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::thread;

use super::*;

/// One request that the stub saw.
pub(crate) struct Seen {
    pub(crate) request_line: String,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
}

impl Seen {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

pub(crate) fn read_request(stream: &mut std::net::TcpStream) -> Seen {
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 1024];
    let head_end = loop {
        let n = stream.read(&mut chunk).unwrap();
        bytes.extend_from_slice(&chunk[..n]);
        if let Some(at) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            break at + 4;
        }
        assert!(n > 0, "the request ended inside its head");
    };
    let head = String::from_utf8_lossy(&bytes[..head_end]).into_owned();
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or_default().to_owned();
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(key, value)| (key.trim().to_owned(), value.trim().to_owned()))
        .collect();
    let length: usize = headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.parse().ok())
        .unwrap_or(0);
    let mut body = bytes[head_end..].to_vec();
    while body.len() < length {
        let n = stream.read(&mut chunk).unwrap();
        body.extend_from_slice(&chunk[..n]);
    }
    Seen {
        request_line,
        headers,
        body,
    }
}

/// A collector on a free local port. It answers every request with `status`
/// (for example `200 OK`) and the header lines in `extra`, each ended by CRLF.
pub(crate) fn serve(status: &str, extra: &str) -> (String, mpsc::Receiver<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    let response =
        format!("HTTP/1.1 {status}\r\n{extra}content-length: 0\r\nconnection: close\r\n\r\n");
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let seen = read_request(&mut stream);
            let _ = stream.write_all(response.as_bytes());
            if tx.send(seen).is_err() {
                return;
            }
        }
    });
    (base, rx)
}

fn export(endpoint: &str) -> Export {
    Export {
        endpoint: endpoint.to_owned(),
        header: None,
        timeout: Duration::from_secs(5),
    }
}

/// Bytes that are not UTF-8, so a body that went through text would change.
const MESSAGE: &[u8] = &[0x0a, 0x02, 0x0a, 0x00, 0xff, 0xfe, 0x80];

#[test]
fn a_message_is_posted_unchanged_to_the_metrics_path_as_protobuf() {
    let (base, seen) = serve("200 OK", "");

    Poster::new(&export(&base))
        .unwrap()
        .post(MESSAGE.to_vec())
        .unwrap();

    let request = seen.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(request.request_line, "POST /v1/metrics HTTP/1.1");
    assert_eq!(
        request.header("content-type"),
        Some("application/x-protobuf")
    );
    assert_eq!(request.body, MESSAGE, "every byte arrives as it was");
    assert_eq!(request.header("authorization"), None);
}

#[test]
fn a_path_in_the_endpoint_stays_a_prefix() {
    let (base, seen) = serve("200 OK", "");

    Poster::new(&export(&format!("{base}/otlp/")))
        .unwrap()
        .post(MESSAGE.to_vec())
        .unwrap();

    let request = seen.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(request.request_line, "POST /otlp/v1/metrics HTTP/1.1");
}

#[test]
fn the_header_goes_out_with_its_whole_value_and_never_shows_in_debug_output() {
    let (base, seen) = serve("202 Accepted", "");
    let mut settings = export(&base);
    settings.header = Some(("x-api-key".into(), "Bearer s3cret-value".into()));
    let poster = Poster::new(&settings).unwrap();

    poster.post(MESSAGE.to_vec()).unwrap();

    let request = seen.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(request.header("x-api-key"), Some("Bearer s3cret-value"));
    assert!(!format!("{:?}", poster.header).contains("s3cret-value"));
}

#[test]
fn the_credential_is_read_at_each_post_so_a_new_value_needs_no_restart() {
    let (base, seen) = serve("202 Accepted", "");
    let value = std::sync::Arc::new(std::sync::Mutex::new("first".to_owned()));
    let mut settings = export(&base);
    let read = std::sync::Arc::clone(&value);
    settings.header = Some((
        "x-api-key".into(),
        crate::Credential::new(move || Ok(read.lock().unwrap().clone())),
    ));
    let poster = Poster::new(&settings).unwrap();

    poster.post(MESSAGE.to_vec()).unwrap();
    *value.lock().unwrap() = "second".to_owned();
    poster.post(MESSAGE.to_vec()).unwrap();

    let first = seen.recv_timeout(Duration::from_secs(5)).unwrap();
    let second = seen.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(first.header("x-api-key"), Some("first"));
    assert_eq!(second.header("x-api-key"), Some("second"));
}

#[test]
fn a_credential_that_cannot_be_read_fails_the_post_and_sends_nothing() {
    let (base, seen) = serve("202 Accepted", "");
    let mut settings = export(&base);
    settings.header = Some((
        "authorization".into(),
        crate::Credential::new(|| Err("TOKEN is not set".to_owned())),
    ));

    let error = Poster::new(&settings)
        .unwrap()
        .post(MESSAGE.to_vec())
        .unwrap_err();

    assert_eq!(error, "the credential of the export cannot be read");
    assert!(seen.recv_timeout(Duration::from_millis(300)).is_err());
}

#[test]
fn a_status_that_is_not_2xx_is_a_failure_that_names_its_code() {
    let (base, seen) = serve("503 Service Unavailable", "retry-after: 1\r\n");

    let error = Poster::new(&export(&base))
        .unwrap()
        .post(MESSAGE.to_vec())
        .unwrap_err();

    assert_eq!(error, "the collector answered HTTP 503");
    seen.recv_timeout(Duration::from_secs(5)).unwrap();
}

#[test]
fn a_redirect_is_an_answer_and_never_carries_the_credential_to_the_host_it_names() {
    let (elsewhere, elsewhere_seen) = serve("200 OK", "");
    let (base, seen) = serve(
        "307 Temporary Redirect",
        &format!("location: {elsewhere}/v1/metrics\r\n"),
    );
    let mut settings = export(&base);
    settings.header = Some(("x-api-key".into(), "key".into()));

    let error = Poster::new(&settings)
        .unwrap()
        .post(MESSAGE.to_vec())
        .unwrap_err();

    assert_eq!(error, "the collector answered HTTP 307");
    seen.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(
        elsewhere_seen
            .recv_timeout(Duration::from_millis(500))
            .is_err(),
        "the host named by the redirect was not reached"
    );
}

#[test]
fn a_collector_that_never_answers_ends_the_request_at_its_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    thread::spawn(move || {
        let _held = listener.accept();
        thread::sleep(Duration::from_secs(5));
    });
    let mut settings = export(&base);
    settings.timeout = Duration::from_millis(200);

    let error = Poster::new(&settings)
        .unwrap()
        .post(MESSAGE.to_vec())
        .unwrap_err();

    assert_eq!(error, "the request timed out");
}

#[test]
fn a_collector_that_is_down_is_not_reachable_and_the_reason_holds_no_url() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);

    let error = Poster::new(&export(&base))
        .unwrap()
        .post(MESSAGE.to_vec())
        .unwrap_err();

    assert_eq!(error, "the collector is not reachable");
    assert!(!error.contains("127.0.0.1"));
}

#[test]
fn a_bad_endpoint_or_header_name_is_refused_when_the_poster_is_made_and_a_bad_value_fails_the_post()
{
    assert!(Poster::new(&export("not a url")).is_err());
    let mut settings = export("http://127.0.0.1:1");
    settings.header = Some(("bad name".into(), "v".into()));
    assert!(Poster::new(&settings).unwrap_err().contains("bad name"));
    settings.header = Some(("x-key".into(), "line\nbreak".into()));
    let error = Poster::new(&settings)
        .unwrap()
        .post(MESSAGE.to_vec())
        .unwrap_err();
    assert!(
        !error.contains("line"),
        "the error never shows the value: {error}"
    );
}

#[test]
fn the_debug_form_of_an_export_names_its_header_and_never_shows_the_value() {
    let mut settings = export("https://collector.example");
    settings.header = Some(("x-api-key".into(), "s3cret-value".into()));

    let shown = format!("{settings:?}");

    assert!(shown.contains("x-api-key"));
    assert!(!shown.contains("s3cret-value"));
}

mod environment {
    use super::*;
    use crate::exporter::Destination;
    use crate::recorder::Recorder;
    use crate::testing::{decode_protobuf, value};
    use crate::{Operation, ResponseClass};

    /// A recorder that posts to `export` only, with one search counted.
    fn recorder_to(export: Export) -> Recorder {
        let recorder = Recorder::start("test", "team", &[Destination::Otlp(export)], None);
        count_one_search(&recorder);
        recorder
    }

    fn count_one_search(recorder: &Recorder) {
        recorder.operation(
            Operation::Search,
            ResponseClass::Success,
            Duration::from_millis(7),
        );
    }

    fn first(seen: &mpsc::Receiver<Seen>) -> Seen {
        seen.recv_timeout(Duration::from_secs(5)).unwrap()
    }

    /// The variables of OpenTelemetry that an exporter could read, set to values
    /// that would change the request.
    const HOSTILE: [(&str, &str); 15] = [
        (
            "OTEL_EXPORTER_OTLP_HEADERS",
            "authorization=Bearer env,x-evil=1",
        ),
        ("OTEL_EXPORTER_OTLP_METRICS_HEADERS", "x-evil2=1"),
        ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:1"),
        ("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT", "http://127.0.0.1:1"),
        ("OTEL_EXPORTER_OTLP_TIMEOUT", "1"),
        ("OTEL_EXPORTER_OTLP_PROTOCOL", "grpc"),
        ("OTEL_EXPORTER_OTLP_COMPRESSION", "gzip"),
        (
            "OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE",
            "cumulative",
        ),
        ("OTEL_EXPORTER_OTLP_TRACES_HEADERS", "x-evil3=1"),
        ("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", "http://127.0.0.1:1"),
        ("OTEL_EXPORTER_OTLP_TRACES_COMPRESSION", "none"),
        ("OTEL_TRACES_SAMPLER", "always_off"),
        ("OTEL_SPAN_ATTRIBUTE_COUNT_LIMIT", "0"),
        ("OTEL_BSP_MAX_QUEUE_SIZE", "1"),
        ("OTEL_SERVICE_NAME", "evil"),
    ];

    #[test]
    fn the_environment_has_no_effect_on_the_post() {
        // A proxy of the environment would see the post, and the credential in it.
        let (proxy, proxied) = serve("200 OK", "");
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--ignored",
                "--exact",
                "post::tests::environment::the_post_with_hostile_variables",
                "--nocapture",
            ])
            .envs(HOSTILE);
        for name in [
            "HTTP_PROXY",
            "http_proxy",
            "HTTPS_PROXY",
            "https_proxy",
            "ALL_PROXY",
            "all_proxy",
        ] {
            child.env(name, &proxy);
        }
        let output = child.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{stdout}");
        assert!(
            stdout.contains("1 passed"),
            "the child did not run: {stdout}"
        );
        assert!(
            proxied.recv_timeout(Duration::from_millis(300)).is_err(),
            "the proxy got a request"
        );
    }

    /// The body of the test above. It runs in a child process, because the
    /// environment of a test process is not ours to change.
    #[test]
    #[ignore = "runs only as the child of the environment test"]
    fn the_post_with_hostile_variables() {
        let (base, seen) = serve("200 OK", "");
        let mut settings = export(&base);
        settings.header = Some(("authorization".into(), "Bearer ours".into()));
        let recorder = recorder_to(settings);
        recorder.flush();
        count_one_search(&recorder);
        recorder.flush();

        let request = first(&seen);
        assert_eq!(request.request_line, "POST /v1/metrics HTTP/1.1");
        assert_eq!(request.header("authorization"), Some("Bearer ours"));
        assert_eq!(request.header("x-evil"), None);
        assert_eq!(request.header("x-evil2"), None);
        assert_eq!(request.header("content-encoding"), None);
        decode_protobuf(&request.body).unwrap();
        let second = decode_protobuf(&first(&seen).body).unwrap();
        assert_eq!(
            value(
                &second,
                "stash.operation.requests",
                &[("stash.operation", "search")]
            ),
            Some(1),
            "a delta, whatever the variable says"
        );
        // An https endpoint reaches for its own host, never for the proxy.
        let poster = Poster::new(&export("https://127.0.0.1:1")).unwrap();
        poster.post(MESSAGE.to_vec()).unwrap_err();

        the_traces_with_hostile_variables();
    }

    /// The span post, with the variables of the test above.
    fn the_traces_with_hostile_variables() {
        use crate::traces::tests::{decoded, one_search, subscribe};
        let (base, seen) = serve("200 OK", "");
        let mut settings = export(&base);
        settings.header = Some(("authorization".into(), "Bearer ours".into()));
        let file = crate::testing::scratch("hostile-traces").join("metrics.jsonl");
        let recorders = crate::Recorders::default();
        let recorder = Recorder::start("test", "team", &[Destination::File(file)], Some(&settings));
        recorders.insert("team", recorder.clone());
        let _guard = subscribe(&recorders);
        one_search("team", "ok");
        one_search("team", "ok");
        recorder.flush();

        let request = first(&seen);
        assert_eq!(request.request_line, "POST /v1/traces HTTP/1.1");
        assert_eq!(request.header("authorization"), Some("Bearer ours"));
        assert_eq!(request.header("x-evil"), None);
        assert_eq!(request.header("x-evil3"), None);
        assert_eq!(request.header("content-encoding"), Some("gzip"));
        let message = decoded(&request.body);
        let spans: Vec<_> = message
            .resource_spans
            .iter()
            .flat_map(|resource| &resource.scope_spans)
            .flat_map(|scope| &scope.spans)
            .collect();
        assert_eq!(
            spans.len(),
            6,
            "every span, whatever the sampler and the queue say"
        );
        assert!(spans.iter().all(|span| !span.attributes.is_empty()));
        let service = message.resource_spans[0]
            .resource
            .as_ref()
            .unwrap()
            .attributes
            .iter()
            .find(|kv| kv.key == "service.name")
            .map(|kv| format!("{:?}", kv.value));
        assert!(service.unwrap().contains("strands-stash"));
    }

    #[test]
    fn a_recorder_whose_metrics_cannot_start_still_posts_its_spans() {
        use crate::traces::tests::{decoded, one_search, subscribe};
        let (base, seen) = serve("200 OK", "");
        let file = crate::testing::scratch("no-metrics").join("gone/metrics.jsonl");
        let recorders = crate::Recorders::default();
        let recorder = Recorder::start(
            "test",
            "team",
            &[Destination::File(file)],
            Some(&export(&base)),
        );
        recorders.insert("team", recorder.clone());
        let _guard = subscribe(&recorders);

        one_search("team", "ok");
        recorder.flush();

        let request = first(&seen);
        assert_eq!(request.request_line, "POST /v1/traces HTTP/1.1");
        assert!(!decoded(&request.body).resource_spans.is_empty());

        // A file destination that is temporarily unavailable stays live so it
        // can recover on a later snapshot, even when the span exporter is bad.
        let file = crate::testing::scratch("no-metrics-no-spans").join("gone/metrics.jsonl");
        let retrying = Recorder::start(
            "test",
            "team",
            &[Destination::File(file)],
            Some(&export("not a url")),
        );
        assert!(!retrying.same_as(&Recorder::default()));
        assert!(retrying.stop());
    }

    #[test]
    fn a_stop_waits_for_the_spans_that_wait_to_be_posted() {
        use crate::traces::tests::{one_search, subscribe};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let _ = read_request(&mut stream);
                thread::sleep(Duration::from_millis(500));
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                );
            }
        });
        let file = crate::testing::scratch("stop-spans").join("metrics.jsonl");
        let recorders = crate::Recorders::default();
        let recorder = Recorder::start(
            "test",
            "team",
            &[Destination::File(file)],
            Some(&export(&base)),
        );
        recorders.insert("team", recorder.clone());
        let _guard = subscribe(&recorders);
        one_search("team", "ok");

        let began = std::time::Instant::now();
        recorder.stop();

        assert!(
            began.elapsed() >= Duration::from_millis(500),
            "the stop returned before the spans were posted: {:?}",
            began.elapsed()
        );
    }

    #[tokio::test]
    async fn a_recorder_started_and_stopped_inside_a_runtime_posts_its_last_snapshot() {
        let (base, seen) = serve("200 OK", "");
        let recorder = tokio::task::spawn_blocking(move || recorder_to(export(&base)))
            .await
            .unwrap();

        let stopped = tokio::task::spawn_blocking(move || recorder.stop())
            .await
            .unwrap();

        assert!(stopped);
        decode_protobuf(&first(&seen).body).unwrap();
    }
}
