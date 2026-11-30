use std::time::Duration;

use super::*;
use crate::post::tests::serve;
use crate::recorder::Recorder;
use crate::testing::{decode_protobuf, parse_line, read_lines, scratch, value};
use crate::{Operation, ResponseClass};

/// A file, and a collector when `export` is given.
fn destinations(file: PathBuf, export: Option<Export>) -> Vec<Destination> {
    std::iter::once(Destination::File(file))
        .chain(export.map(Destination::Otlp))
        .collect()
}

fn count_one_search(recorder: &Recorder) {
    recorder.operation(
        Operation::Search,
        ResponseClass::Success,
        Duration::from_millis(7),
    );
}

#[test]
fn the_file_line_and_the_collector_message_hold_the_same_snapshot() {
    let (base, seen) = serve("200 OK", "");
    let path = scratch("target-same").join("metrics.jsonl");
    let destinations = destinations(
        path.clone(),
        Some(Export {
            endpoint: base,
            header: None,
            timeout: Duration::from_secs(5),
        }),
    );
    let recorder = Recorder::start("test", "team", &destinations, None);
    count_one_search(&recorder);

    assert!(recorder.stop());

    let lines = read_lines(&path);
    let [line] = lines.as_slice() else {
        panic!("one line, got {}", lines.len());
    };
    let request = seen.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(request.request_line, "POST /v1/metrics HTTP/1.1");
    assert_eq!(
        decode_protobuf(&request.body).unwrap(),
        parse_line(line),
        "the same request, as protobuf and as JSON"
    );
}

#[test]
fn a_file_that_cannot_be_opened_does_not_keep_the_snapshot_from_the_collector() {
    let (base, seen) = serve("200 OK", "");
    let root = scratch("target-nofile");
    let directory = root.join("gone");
    let path = directory.join("metrics.jsonl");
    std::fs::write(&directory, "blocked").unwrap();
    let destinations = destinations(
        path.clone(),
        Some(Export {
            endpoint: base,
            header: None,
            timeout: Duration::from_secs(5),
        }),
    );
    let recorder = Recorder::start("test", "team", &destinations, None);
    count_one_search(&recorder);

    assert!(recorder.stop());

    seen.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(!path.exists());
}

#[test]
fn a_collector_that_fails_does_not_keep_the_snapshot_from_the_file() {
    let (base, seen) = serve("500 Internal Server Error", "");
    let path = scratch("target-nocollector").join("metrics.jsonl");
    let destinations = destinations(
        path.clone(),
        Some(Export {
            endpoint: base,
            header: None,
            timeout: Duration::from_secs(5),
        }),
    );
    let recorder = Recorder::start("test", "team", &destinations, None);
    count_one_search(&recorder);

    assert!(recorder.stop());

    seen.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(read_lines(&path).len(), 1);
}

#[test]
fn a_file_destination_prepares_its_directory_after_a_blocker_is_removed() {
    let root = scratch("target-recover");
    let directory = root.join("gone");
    let path = directory.join("metrics.jsonl");
    let destinations = destinations(path.clone(), None);
    std::fs::write(&directory, "blocked").unwrap();

    let recorder = Recorder::start("test", "team", &destinations, None);
    count_one_search(&recorder);
    recorder.flush();

    std::fs::remove_file(&directory).unwrap();
    count_one_search(&recorder);
    assert!(recorder.stop());
    assert_eq!(read_lines(&path).len(), 1);
}

#[test]
fn a_late_snapshot_does_not_reach_a_new_file_of_the_same_name() {
    let root = scratch("target-late");
    let mount = root.join("mount");
    std::fs::create_dir(&mount).unwrap();
    let path = mount.join("metrics.jsonl");
    let destinations = destinations(path.clone(), None);
    let recorder = Recorder::start("test", "old", &destinations, None);
    count_one_search(&recorder);
    // The mount is deleted and made again with the same name.
    std::fs::remove_dir_all(&mount).unwrap();
    std::fs::create_dir(&mount).unwrap();
    std::fs::write(&path, "").unwrap();

    assert!(recorder.stop());

    assert!(
        read_lines(&path).is_empty(),
        "the old mount wrote to its own file, which is gone"
    );
}

#[test]
fn a_write_to_the_file_that_fails_does_not_keep_the_snapshot_from_the_collector() {
    let (base, seen) = serve("200 OK", "");
    let dir = scratch("target-writefail");
    let path = dir.join("metrics.jsonl");
    std::fs::write(&path, "x\n").unwrap();
    let retired = file::open(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    std::fs::remove_dir(&dir).unwrap();
    let exporter = Exporter {
        outputs: vec![
            Output::new(Open::File(
                path.clone(),
                Mutex::new({
                    let mut output = FileOutput::new(&path);
                    output.handle = Some(retired);
                    output.opened_once = true;
                    output
                }),
            )),
            Output::new(Open::Otlp(
                Poster::new(&Export {
                    endpoint: base,
                    header: None,
                    timeout: Duration::from_secs(5),
                })
                .unwrap(),
            )),
        ],
    };
    let recorder = Recorder::with_exporter("test", "team", exporter);
    count_one_search(&recorder);

    assert!(recorder.stop());

    seen.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(read_lines(&path).is_empty());
}

#[test]
fn a_second_line_of_the_file_holds_only_what_changed_since_the_first() {
    let path = scratch("target-delta").join("metrics.jsonl");
    let destinations = destinations(path.clone(), None);
    let recorder = Recorder::start("test", "team", &destinations, None);
    count_one_search(&recorder);
    recorder.flush();
    count_one_search(&recorder);
    recorder.flush();

    let lines = read_lines(&path);

    let [_, second] = lines.as_slice() else {
        panic!("two lines, got {}", lines.len());
    };
    assert_eq!(
        value(
            &parse_line(second),
            "stash.operation.requests",
            &[("stash.operation", "search")]
        ),
        Some(1),
        "a delta line, not a running total"
    );
}

/// A collector on the loopback that answers each post with the next status of
/// `statuses`.
fn collector_answering(statuses: &'static [&'static str]) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for status in statuses {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            crate::post::tests::read_request(&mut stream);
            let reply =
                format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
            let _ = std::io::Write::write_all(&mut stream, reply.as_bytes());
        }
    });
    format!("http://localhost:{port}")
}

#[test]
fn a_collector_warns_again_after_it_recovers_and_fails_again() {
    crate::testing::keep_lines();
    let base = collector_answering(&[
        "503 Service Unavailable",
        "503 Service Unavailable",
        "200 OK",
        "503 Service Unavailable",
    ]);
    let export = Export {
        endpoint: base,
        header: None,
        timeout: Duration::from_secs(5),
    };
    let recorder = Recorder::start("test", "team", &[Destination::Otlp(export)], None);

    for _ in 0..4 {
        count_one_search(&recorder);
        recorder.flush();
    }

    // Other tests post to 127.0.0.1 and log under that name; this one is the only
    // collector on `localhost`.
    let lines = crate::testing::lines_with("localhost");
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert!(lines[0].contains("fails"), "{lines:?}");
    assert!(lines[1].contains("works again"), "{lines:?}");
    assert!(lines[2].contains("fails"), "{lines:?}");
}

#[test]
fn an_idle_recorder_writes_no_line_at_a_flush_or_at_the_stop() {
    let dir = scratch("idle");
    let file = dir.join("metrics.jsonl");
    let recorder = Recorder::start("test", "team", &destinations(file.clone(), None), None);

    // A flush takes the snapshot of an interval, as the reader does every 60 s.
    recorder.flush();
    let after_a_flush = read_lines(&file);
    assert!(recorder.stop());

    assert!(after_a_flush.is_empty(), "{after_a_flush:?}");
    assert!(
        read_lines(&file).is_empty(),
        "nothing is written at the stop"
    );
}
