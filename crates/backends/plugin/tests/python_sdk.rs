//! The Python SDK and its example plugin, run as a real process.

#![cfg(test)]

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use stash_backend::{
    AnySource, BackendDirPath, BackendErrorKind, BackendId, Capability, FilterOp, FilterValue,
    Intervals, ListRequest, MetadataFilter, Mounted, NamespaceScope, Role, SearchRequest,
    SessionId, SharedClients, TrajectoryBatch, Turn,
};
use stash_backend_plugin::{Plugin, PluginConfig};

/// The example plugin over a new folder `root` with two notes:
/// `team/deploy.md` and `lunch.md`.
async fn example(root: &Path) -> Mounted<Plugin> {
    let sdk =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../integrations/plugin-sdk/python");
    std::fs::create_dir_all(root.join("team")).unwrap();
    std::fs::write(
        root.join("team/deploy.md"),
        "Run make deploy, then check the deploy log.",
    )
    .unwrap();
    std::fs::write(root.join("lunch.md"), "Tacos on Friday.").unwrap();
    let table = format!(
        r#"
        plugin = "notes"
        command = ["python3", "-u", "{example}"]
        settings = {{ root = "{root}" }}
        env = {{ PYTHONPATH = "{src}" }}
        write.trajectory = {{}}
        "#,
        example = sdk.join("examples/notes.py").display(),
        root = root.display(),
        src = sdk.join("src").display(),
    );
    let config: PluginConfig = toml::from_str(&table).unwrap();
    Mounted::init(config, &SharedClients::default(), Intervals::default())
        .await
        .unwrap()
}

fn root(test: &str) -> PathBuf {
    std::env::temp_dir().join(format!("stash-notes-{test}-{}", std::process::id()))
}

#[tokio::test]
async fn the_example_plugin_of_the_python_sdk_lists_gets_searches_and_ingests() {
    let root = root("all");
    let source = example(&root).await;

    for capability in [
        Capability::List,
        Capability::Get,
        Capability::Search,
        Capability::Ingest,
    ] {
        assert!(source.can(capability), "{capability}");
    }
    let page = source.list(&ListRequest::new()).await.unwrap();
    let paths: Vec<String> = page
        .items
        .iter()
        .map(|entry| entry.path.to_string())
        .collect();
    assert_eq!(paths, ["lunch.md", "team/deploy.md"]);

    let content = source
        .get(&BackendId::from("team/deploy.md"))
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&content.bytes).starts_with("Run make deploy"));
    let missing = source
        .get(&BackendId::from("../etc/passwd"))
        .await
        .err()
        .map(|error| error.kind);
    assert_eq!(missing, Some(BackendErrorKind::NotFound));

    let limit = NonZeroUsize::new(5).unwrap();
    let hits = source
        .search(&SearchRequest::new("deploy", NamespaceScope::All, limit))
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].item.id.as_ref(), "team/deploy.md");

    let at = UNIX_EPOCH + Duration::from_secs(1_791_936_000);
    let batch = TrajectoryBatch::new(
        SessionId::try_from("session-1").unwrap(),
        vec![Turn::new(Role::User, "Deploy it.", at, "turn-1")],
    );
    let written = source
        .ingest(stash_backend::WriteItem::Trajectory(&batch))
        .await
        .unwrap();
    let text = std::fs::read_to_string(root.join(&*written)).unwrap();
    assert_eq!(text, "**user** (2026-10-14T00:00:00Z): Deploy it.");

    std::fs::remove_dir_all(&root).unwrap();
}

#[tokio::test]
async fn the_example_plugin_lists_and_searches_one_folder_and_refuses_a_filter() {
    let root = root("folder");
    let source = example(&root).await;
    let team = NamespaceScope::subtree(BackendDirPath::parse("team").unwrap());
    let limit = NonZeroUsize::new(5).unwrap();

    let in_team = source
        .list(&ListRequest::in_scope(team.clone()))
        .await
        .unwrap();
    let ids: Vec<&str> = in_team
        .items
        .iter()
        .map(|entry| entry.id.as_ref())
        .collect();
    assert_eq!(
        ids,
        ["team/deploy.md"],
        "a listing of team/ has only its notes"
    );
    let at_root = NamespaceScope::exact(BackendDirPath::root());
    let hits = source
        .search(&SearchRequest::new("deploy", at_root, limit))
        .await
        .unwrap();
    assert!(hits.is_empty(), "the deploy note is not at the root");
    let filtered = SearchRequest::new("deploy", team, limit).with_filters(vec![MetadataFilter {
        key: "size".into(),
        op: FilterOp::Equals,
        value: FilterValue::number(1.0),
    }]);
    let refused = source.search(&filtered).await.err().map(|error| error.kind);
    assert_eq!(
        refused,
        Some(BackendErrorKind::Unsupported),
        "the example takes no filters"
    );

    std::fs::remove_dir_all(&root).unwrap();
}
