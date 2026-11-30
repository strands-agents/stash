//! `NoteSave`: one note into the local store of a serving mount.

use std::sync::Arc;
use std::time::SystemTime;

use stash_backend::{BackendFilePath, NoteCopy, SessionId, StashFilePath, note_key};
use stash_backend_local::note::{self, Note};

use crate::mount::Mount;
use crate::sources::local_root;

/// Check the note `topic` with `body`, and write its file in the local store
/// of `mount` for `session`, which is the note in the mount point. A mount
/// without extraction takes no notes. The save
/// holds the `files` lock, so of two saves with one slug and one
/// session the second replaces the first, and no save reaches a mount that
/// stopped. Returns the absolute path of the note, whether the save replaced a
/// file, and the copy of the note for the sources that take notes, or `None`
/// when the local store did not start.
pub(crate) async fn save(
    mount: &Mount,
    topic: &str,
    body: &str,
    session: Option<SessionId>,
) -> Result<(String, bool, Option<NoteCopy>), String> {
    if !mount.config.extracts() {
        return Err("the mount takes no notes: its config does not turn on `[extraction]`".into());
    }
    let note = Note {
        session,
        ..note::entry(topic, body).map_err(|refused| refused.to_string())?
    };
    let dir =
        (mount.config.local.dir.clone()).ok_or("the local store of the mount has no folder")?;
    let shown = BackendFilePath::parse(&note.path())
        .map(|path| local_root().join_file(&path))
        .map_err(|error| error.to_string())?;
    let mut files = mount.files.lock().await;
    let Some(index) = files.as_mut() else {
        return Err("the mount has stopped".to_string());
    };
    let (note, (path, replaced)) =
        tokio::task::spawn_blocking(move || note::save(&dir, &note).map(|saved| (note, saved)))
            .await
            .map_err(|error| format!("the save of the note failed: {error}"))??;
    let copy = (mount.store.as_deref()).map(|store| note.copy(store, SystemTime::now()));
    if let Some(copy) = &copy {
        index.add_note(copy.key().into(), shown);
    }
    Ok((path.display().to_string(), replaced, copy))
}

/// The file of each note `names` of the local store `store` in the mount, by
/// the key of its copy, so that the mount places no copy of its own notes.
pub(crate) fn by_key(store: &str, names: &[String]) -> Vec<(Arc<str>, StashFilePath)> {
    names
        .iter()
        .filter_map(|name| {
            let path = BackendFilePath::parse(&note::path_of(name)).ok()?;
            Some((note_key(store, name).into(), local_root().join_file(&path)))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use stash_sync::Queue;
    use tokio::sync::watch;
    use tokio::task::JoinHandle;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::mount::{self, MountCmd, MountHandle, Phase, Writes};
    use crate::telemetry::MountTelemetry;
    use crate::test_config::config;

    /// A body of one `## Key facts` section that holds `text`.
    fn facts(text: &str) -> String {
        format!("## Key facts\n{text}")
    }

    /// A serving mount with extraction and no source, so it has only its
    /// local store, and with a byte budget of 0. Its manifest and its queue
    /// are in `root`, and its mount point is `root/mnt`.
    struct Served {
        root: PathBuf,
        mount: MountHandle,
        actor: JoinHandle<()>,
    }

    impl Served {
        async fn start(label: &str) -> Served {
            let root =
                std::env::temp_dir().join(format!("stash-notes-{label}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).unwrap();
            Served::on(root).await
        }

        async fn on(root: PathBuf) -> Served {
            let mut cfg = config("extraction = { enabled = true }", &[]);
            // A config cannot give a budget of 0, so the test sets it. Then
            // no file of a source fits, and only a file outside the budget
            // stays.
            cfg.cache_max_bytes = 0;
            cfg.mount_point = root.join("mnt");
            let cfg = crate::sources::with_local_dir(
                cfg,
                &root.join("mnt/local"),
                &root.join("store-id"),
            );
            let (_appended, appends) = watch::channel(0);
            let (mount, actor) = mount::spawn_actor(
                "team".into(),
                cfg,
                root.join("projection.json"),
                Writes {
                    queue: Queue::new(root.join("queue")),
                    appends,
                },
                mount::start_sources,
                CancellationToken::new(),
                MountTelemetry::default(),
            );
            tokio::time::timeout(Duration::from_secs(10), async {
                while !matches!(mount.phase(), Phase::Ready { .. }) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the mount serves");
            Served { root, mount, actor }
        }

        async fn save(&self, topic: &str, body: &str) -> Result<String, String> {
            let saved = self.save_in(None, topic, body).await;
            saved.map(|(path, _, _)| path)
        }

        async fn save_in(
            &self,
            session: Option<&str>,
            topic: &str,
            body: &str,
        ) -> Result<(String, bool, Option<NoteCopy>), String> {
            let (topic, body) = (topic.to_string(), body.to_string());
            let session = session.map(|id| SessionId::try_from(id).unwrap());
            self.mount
                .ask(move |mount| async move { save(&mount, &topic, &body, session).await })
                .await
        }

        /// The file of the note `name` in the mount point, below `memories/`.
        fn note(&self, name: &str) -> PathBuf {
            self.root.join(format!("mnt/local/memories/{name}.md"))
        }

        fn shown(&self, name: &str) -> Option<String> {
            std::fs::read_to_string(self.note(name)).ok()
        }

        /// Each note file, below `memories/` and in the folder of each session.
        fn saved(&self) -> Vec<PathBuf> {
            let folder = self.root.join("mnt/local/memories");
            let Ok(entries) = std::fs::read_dir(folder) else {
                return Vec::new();
            };
            let mut files = Vec::new();
            for entry in entries.map(|entry| entry.unwrap().path()) {
                match entry.is_dir() {
                    true => {
                        files.extend(std::fs::read_dir(entry).unwrap().map(|e| e.unwrap().path()))
                    }
                    false => files.push(entry),
                }
            }
            files
        }

        /// Stop the mount, and keep its files for the next start.
        async fn end(self) -> PathBuf {
            self.mount.mailbox.send(MountCmd::Stop).await.unwrap();
            tokio::time::timeout(Duration::from_secs(10), self.actor)
                .await
                .expect("the actor ends after the stop")
                .unwrap();
            self.root
        }

        async fn stop(self) {
            std::fs::remove_dir_all(self.end().await).unwrap();
        }
    }

    #[tokio::test]
    async fn a_mount_with_extraction_makes_its_notes_folder_before_the_first_save() {
        let served = Served::start("folder").await;

        let made = served.root.join("mnt/local/memories").is_dir();
        served.stop().await;
        assert!(made, "with extraction, the start makes local/memories/");
    }

    #[tokio::test]
    async fn note_save_writes_the_note_file_and_its_topic_replaces_it() {
        let served = Served::start("saves").await;

        let first = (served.save_in(None, "Build steps", &facts("- Run `make lint`."))).await;
        let again = (served.save_in(None, "BUILD-steps", &facts("- Run `make ci`."))).await;

        let shown = served.shown("build-steps");
        let saved = served.saved();
        let expected = served.note("build-steps").display().to_string();
        served.stop().await;
        let answer =
            |saved: Result<(String, bool, _), _>| saved.map(|(path, replaced, _)| (path, replaced));
        assert_eq!(answer(first), Ok((expected.clone(), false)));
        assert_eq!(
            answer(again),
            Ok((expected, true)),
            "the second note of the topic replaces the first, and says so"
        );
        assert_eq!(shown.as_deref(), Some("## Key facts\n- Run `make ci`.\n"));
        assert_eq!(saved.len(), 1, "{saved:?}");
    }

    #[tokio::test]
    async fn a_note_saved_after_the_mount_started_has_the_time_of_its_save() {
        let served = Served::start("save-time").await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let before = SystemTime::now();

        served
            .save("Build steps", &facts("- Run `make lint`."))
            .await
            .unwrap();

        let after = SystemTime::now();
        let file = std::fs::metadata(served.note("build-steps")).unwrap();
        let modified = file.modified().unwrap();
        served.stop().await;
        // The clock of the file system can be a few milliseconds behind.
        let behind = before.duration_since(modified).unwrap_or_default();
        assert!(
            behind < Duration::from_millis(100) && modified <= after,
            "{modified:?} is not between {before:?} and {after:?}"
        );
    }

    #[tokio::test]
    async fn a_note_of_a_session_shows_in_its_folder_and_another_session_keeps_its_own() {
        let served = Served::start("replace").await;

        served
            .save_in(Some("s-1"), "Build steps", &facts("- Run `make lint`."))
            .await
            .unwrap();
        let replaced = served
            .save_in(Some("s-1"), "Build steps", &facts("- Run `make ci`."))
            .await;
        let other = served
            .save_in(Some("s-2"), "Build steps", &facts("- other"))
            .await;

        let shown = served.shown("s-1/build-steps");
        let saved = served.saved();
        let expected = served.note("s-2/build-steps");
        let at_top = served.note("build-steps").exists();
        served.stop().await;
        assert!(replaced.is_ok(), "{replaced:?}");
        assert_eq!(
            other.map(|(path, _, _)| path),
            Ok(expected.display().to_string())
        );
        assert_eq!(
            shown.as_deref(),
            Some("## Key facts\n- Run `make ci`.\n"),
            "the other session does not replace the note of s-1"
        );
        assert!(
            !at_top,
            "a note of a session is not shown outside its folder"
        );
        assert_eq!(saved.len(), 2, "one line for each session: {saved:?}");
    }

    #[tokio::test]
    async fn a_note_stays_after_a_stop_and_a_new_start_outside_the_budget() {
        let served = Served::start("restart").await;
        served.save("Build steps", &facts("a fact")).await.unwrap();
        let written = served.shown("build-steps");

        let served = Served::on(served.end().await).await;

        let restored = served.shown("build-steps");
        served.stop().await;
        assert!(written.is_some());
        assert_eq!(restored, written, "the budget of 0 bytes keeps the note");
    }

    #[tokio::test]
    async fn a_note_file_that_someone_deleted_stays_deleted_after_a_restart() {
        let served = Served::start("deleted").await;
        served.save("Build steps", &facts("a fact")).await.unwrap();
        let root = served.end().await;
        std::fs::remove_file(root.join("mnt/local/memories/build-steps.md")).unwrap();

        let served = Served::on(root).await;

        let shown = served.shown("build-steps");
        served.stop().await;
        assert_eq!(shown, None, "a start does not draw the note again");
    }

    #[tokio::test]
    async fn a_note_file_that_someone_edited_stays_until_the_next_save_of_its_note() {
        use std::os::unix::fs::PermissionsExt;
        let served = Served::start("edited").await;
        served
            .save_in(Some("s-1"), "Build steps", &facts("- make lint"))
            .await
            .unwrap();
        let root = served.end().await;
        let file = root.join("mnt/local/memories/s-1/build-steps.md");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::write(&file, "an edit by hand").unwrap();

        let served = Served::on(root).await;
        let kept = served.shown("s-1/build-steps");
        let saved = (served.save_in(Some("s-1"), "Build steps", &facts("- make ci"))).await;

        let shown = served.shown("s-1/build-steps");
        served.stop().await;
        assert_eq!(
            kept.as_deref(),
            Some("an edit by hand"),
            "a start keeps the edit"
        );
        assert!(saved.is_ok(), "{saved:?}");
        assert_eq!(
            shown.as_deref(),
            Some("## Key facts\n- make ci\n"),
            "the next save writes the note again"
        );
    }

    #[tokio::test]
    async fn a_save_into_a_mount_that_stopped_is_refused_and_saves_nothing() {
        let served = Served::start("stopped").await;

        let refused = served
            .mount
            .ask(|mount| async move {
                mount.files.lock().await.take();
                save(&mount, "Build steps", &facts("- a fact"), None).await
            })
            .await;

        let saved = served.saved();
        served.stop().await;
        assert_eq!(refused, Err("the mount has stopped".to_string()));
        assert!(saved.is_empty(), "{saved:?}");
    }

    #[tokio::test]
    async fn a_saved_note_gives_a_copy_of_its_file_keyed_by_its_store_and_session() {
        let served = Served::start("copies").await;

        let first = (served.save_in(Some("s-1"), "Build steps", &facts("- make lint"))).await;
        let other = (served.save_in(Some("s-2"), "Build steps", &facts("- other"))).await;

        let store = std::fs::read_to_string(served.root.join("store-id")).unwrap();
        let shown = served.shown("s-1/build-steps").unwrap();
        served.stop().await;
        let (first, other) = (first.unwrap().2.unwrap(), other.unwrap().2.unwrap());
        assert_eq!(first.key(), format!("{store}:s-1/build-steps"));
        assert_eq!(
            other.key(),
            format!("{store}:s-2/build-steps"),
            "each session has its own record"
        );
        assert_eq!(first.text, "## Key facts\n- make lint\n");
        assert_eq!(shown, first.text, "the copy is the note file");
    }

    #[test]
    fn the_copy_of_a_note_of_a_session_names_the_file_of_the_note_in_its_folder() {
        let note = Note {
            session: Some(SessionId::try_from("s-1").unwrap()),
            ..note::entry("Build steps", &facts("- a fact")).unwrap()
        };
        let shown = local_root().join_file(&BackendFilePath::parse(&note.path()).unwrap());

        let copies = by_key("store", &[note.name()]);

        assert_eq!(copies, [(Arc::from("store:s-1/build-steps"), shown)]);
    }
}
