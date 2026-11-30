//! The files of the mount that each turn of the agent read. Each read makes
//! its record the most recently used, adds to `stash.content.agent_read`, and is
//! logged at `debug`.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use stash_core::{FileRead, Index, ReadDetector};
use stash_sync::tool_uses::ToolUseHandler;
use stash_telemetry::{Recorder, Source};
use tokio::sync::Mutex;

/// `labels` names each source of the index, by its index.
pub(crate) fn handler(
    mount_point: &Path,
    files: Arc<Mutex<Option<Index>>>,
    recorder: Recorder,
    labels: Vec<Source>,
) -> ToolUseHandler {
    let labels = Arc::new(labels);
    let detector = Arc::new(ReadDetector::with_every_strategy(mount_point));
    Arc::new(move |session, uses| {
        let (files, detector) = (Arc::clone(&files), Arc::clone(&detector));
        let (recorder, labels) = (recorder.clone(), Arc::clone(&labels));
        Box::pin(async move {
            // The targets read the disk, so they come before the index lock,
            // which `stash search` also waits on.
            let count = uses.len();
            let Ok(calls) = tokio::task::spawn_blocking(move || {
                uses.into_iter()
                    .map(|used| {
                        let targets = detector.targets(&used);
                        (used.name, targets)
                    })
                    .collect::<Vec<_>>()
            })
            .await
            else {
                return;
            };
            let mut files = files.lock().await;
            let Some(index) = files.as_mut() else {
                return;
            };
            let mut read = BTreeSet::new();
            for (tool, targets) in calls {
                let found = targets.files(index);
                for FileRead { file, strategy } in count_reads(index, &recorder, &labels, found) {
                    tracing::debug!("session {session}: {tool} read {file} ({strategy})");
                    read.insert(file.to_string());
                }
            }
            tracing::debug!("session {session}: {count} tool calls; {}", summary(&read));
        })
    })
}

/// A file of a source counts as a read.
fn count_reads(
    index: &mut Index,
    recorder: &Recorder,
    labels: &[Source],
    files: Vec<FileRead>,
) -> Vec<FileRead> {
    let now = stash_core::now();
    for FileRead { file, .. } in &files {
        if let Some(read) = index.read(file, now)
            && let Some(source) = labels.get(read.source)
        {
            recorder.agent_read_bytes(source, read.bytes as u64);
        }
    }
    files
}

/// For example `read a.md, sub/b.md`.
fn summary(read: &BTreeSet<String>) -> String {
    if read.is_empty() {
        return "no file of the mount".to_owned();
    }
    let names: Vec<&str> = read.iter().map(String::as_str).collect();
    format!("read {}", names.join(", "))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use stash_path::StashFilePath;

    use super::*;

    #[tokio::test]
    async fn a_read_of_a_source_file_adds_its_bytes_to_the_read_counter() {
        let fake = Arc::new(
            stash_backend::testing::FakeSource::under(
                stash_path::StashDirPath::parse("agentcore-memory").unwrap(),
                "team",
            )
            .with_file("notes.md", "mem-1", b"hello world"),
        );
        let spec = stash_core::SourceSpec::new(
            fake.root(),
            Arc::clone(&fake) as _,
            stash_backend::HydrationPlan::list_all(),
        );
        let page = StashFilePath::parse("_sources/agentcore-memory/team.md").unwrap();
        let served = stash_core::testing::Served::with(
            vec![spec],
            vec![(page, b"a page".to_vec())],
            stash_core::testing::LIMITS,
        )
        .await;
        let files = Arc::new(Mutex::new(served.files.lock().await.take()));
        let (recorder, sink) = Recorder::in_memory();
        let labels = vec![Source::new("agentcore-memory", "team")];
        let handler = handler(&served.dir.root, files, recorder.clone(), labels);
        let read = |path: PathBuf| stash_backend::ToolUse {
            name: "Read".into(),
            input: serde_json::json!({ "file_path": path }),
            output: None,
            cwd: None,
        };
        let file = served.path("agentcore-memory/team/notes.md");
        let page = served.path("_sources/agentcore-memory/team.md");
        assert!(file.exists() && page.exists(), "{file:?} {page:?}");

        let session = stash_backend::SessionId::try_from("s-1").unwrap();
        handler(session, vec![read(file.clone()), read(file), read(page)]).await;

        let snapshot = recorder.snapshot(&sink).unwrap();
        assert_eq!(
            stash_telemetry::testing::value(
                &snapshot,
                "stash.content.agent_read",
                &[("stash.source.name", "team")]
            ),
            Some(22),
            "each read of the 11 bytes counts, and a _sources page is no source"
        );
    }

    #[test]
    fn a_turn_names_each_file_that_it_read_once() {
        let read: BTreeSet<String> = ["b.md", "a.md", "b.md"].map(String::from).into();

        assert_eq!(summary(&read), "read a.md, b.md");
        assert_eq!(summary(&BTreeSet::new()), "no file of the mount");
    }
}
