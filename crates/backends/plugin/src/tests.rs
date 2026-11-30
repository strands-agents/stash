use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use serde_json::json;
use stash_backend::stdio::fake::{Reply, Seen, boxed, starter};
use stash_backend::{
    AnySource, BackendErrorKind, FilterOp, FilterValue, Intervals, MetadataFilter, Mounted,
    NamespaceScope, SessionId, TrajectoryBatch, Turn,
};

use super::*;

fn config(table: &str) -> PluginConfig {
    toml::from_str(table).unwrap()
}

fn ok(message: &Value, result: Value) -> Reply {
    Reply::Lines(vec![
        json!({ "jsonrpc": "2.0", "id": message["id"], "result": result }).to_string(),
    ])
}

fn fail(message: &Value, kind: &str, text: &str) -> Reply {
    Reply::Lines(vec![
        json!({ "jsonrpc": "2.0", "id": message["id"],
                "error": { "code": -32000, "message": text, "data": { "kind": kind } } })
        .to_string(),
    ])
}

/// The answer to `initialize`, for a script that only cares about the other
/// methods.
fn hello(message: &Value, capabilities: &[&str]) -> Option<Reply> {
    (message["method"] == "initialize").then(|| {
        ok(
            message,
            json!({ "protocol_version": 1, "capabilities": capabilities,
                    "description": "The notes of a test." }),
        )
    })
}

/// A plugin over a fake process that answers with `script`, and what the fake
/// saw.
async fn start(
    config: &PluginConfig,
    script: impl Fn(&Value, usize) -> Reply + Send + Sync + 'static,
) -> (Result<Plugin>, Seen) {
    let (start, seen) = starter(Arc::new(script));
    (Plugin::with_start(config, boxed(start)).await, seen)
}

fn record(id: &str) -> Value {
    json!({ "id": id, "body": format!("The text of {id}.") })
}

/// Each `request` span in `spans`, as (API name, source kind, outcome).
fn requests(spans: &stash_backend::spans::SpanLog) -> Vec<(String, Option<String>, String)> {
    spans
        .take_named("request")
        .iter()
        .map(|span| {
            (
                span.inherited("stash.source.operation")
                    .unwrap_or("<none>")
                    .to_owned(),
                span.inherited("stash.source.kind").map(str::to_owned),
                span.field("stash.outcome").unwrap_or("<none>").to_owned(),
            )
        })
        .collect()
}

#[tokio::test]
async fn a_plugin_offers_only_the_capabilities_that_it_declares_at_start() {
    let (plugin, _) = start(&config("plugin = \"notes\""), |message, _| {
        hello(message, &["get", "search", "ingest", "teleport"]).unwrap_or(Reply::Silence)
    })
    .await;
    let source = Mounted::new(plugin.unwrap(), Intervals::default(), &[]);

    assert!(source.can(Capability::Get));
    assert!(source.can(Capability::Search));
    assert!(!source.can(Capability::List), "it did not declare list");
    assert!(!source.can(Capability::Ingest), "the config does not write");
    assert!(source.hydration_plan().listings().is_empty());
    assert_eq!(
        source.source_description().unwrap(),
        "Served by the plugin `notes`.\n\nThe notes of a test.\n"
    );
}

#[tokio::test]
async fn a_plugin_that_does_not_plan_loads_nothing_at_start() {
    let (plugin, seen) = start(&config("plugin = \"notes\""), |message, _| {
        hello(message, &["list", "search"]).unwrap_or(Reply::Silence)
    })
    .await;

    let plan = Mounted::new(plugin.unwrap(), Intervals::default(), &[]).hydration_plan();

    assert!(plan.steps.is_empty());
    assert!(plan.directories.is_empty());
    assert_eq!(seen.methods(), ["initialize"]);
}

#[tokio::test]
async fn a_plugin_that_plans_gets_the_plan_that_it_answers() {
    let asked = Arc::new(Mutex::new(Value::Null));
    let seen = Arc::clone(&asked);
    let (plugin, _) = start(&config("plugin = \"notes\""), move |message, _| {
        hello(message, &["list", "search", "plan"]).unwrap_or_else(|| {
            *seen.lock().unwrap() = message["params"].clone();
            ok(
                message,
                json!({
                    "directories": ["health", "team/ops"],
                    "steps": [
                        { "list": { "limit": 5, "scope": { "exact": "health" },
                                    "filters": [{ "key": "createdAt", "op": "gte",
                                                  "value": { "datetime": "2026-10-14T00:00:00Z" } }] } },
                        { "search": { "query": "deploy", "limit": 3,
                                      "scope": { "subtree": "team" } } },
                    ],
                }),
            )
        })
    })
    .await;
    let plan = Mounted::new(plugin.unwrap(), Intervals::default(), &[]).hydration_plan();

    assert_eq!(*asked.lock().unwrap(), json!({}));
    let dir = |path| BackendDirPath::parse(path).unwrap();
    assert_eq!(plan.directories, vec![dir("health"), dir("team/ops")]);
    let listing = ListRequest::in_scope(NamespaceScope::exact(dir("health")))
        .with_limit(NonZeroUsize::new(5).unwrap())
        .with_filters(vec![MetadataFilter {
            key: "createdAt".into(),
            op: FilterOp::GreaterThanOrEquals,
            value: FilterValue::DateTime(1_791_936_000),
        }]);
    assert_eq!(plan.listings(), vec![&listing]);
    let search = SearchRequest::new(
        "deploy",
        NamespaceScope::subtree(dir("team")),
        NonZeroUsize::new(3).unwrap(),
    );
    assert_eq!(plan.searches(), vec![&search]);
}

#[tokio::test]
async fn a_plan_that_the_plugin_cannot_serve_or_that_is_malformed_fails_at_start_and_says_why() {
    let searches = |n| {
        (0..n)
            .map(|_| json!({ "search": { "query": "q", "limit": 1 } }))
            .collect::<Vec<_>>()
    };
    let since = |text: &str| {
        json!({ "steps": [{ "list": { "filters": [
            { "key": "createdAt", "op": "gte", "value": { "datetime": text } }] } }] })
    };
    let cases = [
        (
            json!(["search", "plan"]),
            json!({ "steps": [{ "list": {} }] }),
            "does not serve `list`",
        ),
        (
            json!(["list", "plan"]),
            json!({ "steps": searches(1) }),
            "does not serve `search`",
        ),
        (
            json!(["search", "plan"]),
            json!({ "steps": searches(11) }),
            "at most 10",
        ),
        (
            json!(["list", "plan"]),
            json!({ "steps": [{ "list": {} }] }),
            "needs a `limit` of at most 100",
        ),
        (
            json!(["list", "plan"]),
            json!({ "steps": [{ "list": { "limit": 101 } }] }),
            "needs a `limit` of at most 100",
        ),
        (
            json!(["search", "plan"]),
            json!({ "steps": [{ "search": { "query": "q", "limit": 101 } }] }),
            "needs a `limit` of at most 100",
        ),
        (
            json!(["list", "plan"]),
            json!({ "directories": ["../up"] }),
            "../up",
        ),
        (
            json!(["list", "plan"]),
            json!({ "steps": [{ "list": { "limit": 0 } }] }),
            "plan",
        ),
        (
            json!(["search", "plan"]),
            json!({ "steps": [{ "search": { "query": " ", "limit": 1 } }] }),
            "plan",
        ),
        (json!(["list", "plan"]), since("yesterday"), "yesterday"),
        (
            json!(["list", "plan"]),
            json!({ "steps": [{ "invoke": { "tool": "t", "input": {} } }] }),
            "has no tools",
        ),
    ];
    for (capabilities, planned, reason) in cases {
        let answer = planned.clone();
        let (plugin, _) = start(&config("plugin = \"notes\""), move |message, _| {
            let capabilities: Vec<&str> = capabilities
                .as_array()
                .unwrap()
                .iter()
                .map(|name| name.as_str().unwrap())
                .collect();
            hello(message, &capabilities).unwrap_or_else(|| ok(message, answer.clone()))
        })
        .await;
        let error = plugin.err().unwrap_or_else(|| panic!("{planned} started"));
        let code = error.code.unwrap_or_default();
        assert!(code.contains(reason), "{planned}: {code}");
    }
}

#[tokio::test]
async fn a_listing_sends_its_folder_and_its_filters() {
    let (plugin, _) = start(&config("plugin = \"notes\""), |message, _| {
        hello(message, &["list"]).unwrap_or_else(|| {
            assert_eq!(
                message["params"],
                json!({ "cursor": null, "limit": 10,
                        "scope": { "exact": "health" },
                        "filters": [{ "key": "tag", "op": "eq", "value": { "text": "ops" } }] })
            );
            ok(message, json!({ "records": [] }))
        })
    })
    .await;
    let request = ListRequest::in_scope(NamespaceScope::exact(
        BackendDirPath::parse("health").unwrap(),
    ))
    .with_limit(NonZeroUsize::new(10).unwrap())
    .with_filters(vec![MetadataFilter {
        key: "tag".into(),
        op: FilterOp::Equals,
        value: FilterValue::Text("ops".into()),
    }]);

    let page = plugin.unwrap().list(&request).await.unwrap();

    assert!(page.items.is_empty());
}

#[tokio::test]
async fn a_listed_record_is_a_file_in_its_folder_with_its_name_or_else_its_date_and_body() {
    let asked = Arc::new(Mutex::new(Value::Null));
    let seen = Arc::clone(&asked);
    let (plugin, _) = start(&config("plugin = \"notes\""), move |message, _| {
        hello(message, &["list", "get"]).unwrap_or_else(|| {
            *seen.lock().unwrap() = message["params"].clone();
            ok(
                message,
                json!({
                    "records": [
                        { "id": "r1", "dir": "team/runbooks", "name": "Deploy runbook.md",
                          "body": "Run make deploy." },
                        { "id": "r2", "dir": "team/runbooks", "body": "Roll back first.",
                          "created_at": "2026-10-14T09:00:00+02:00" },
                    ],
                    "next": "page-2",
                }),
            )
        })
    })
    .await;
    let source = Mounted::new(plugin.unwrap(), Intervals::default(), &[]);

    let page = source.list(&ListRequest::new()).await.unwrap();

    assert_eq!(
        *asked.lock().unwrap(),
        json!({ "cursor": null, "limit": null })
    );
    let paths: Vec<_> = page
        .items
        .iter()
        .map(|entry| entry.path.to_string())
        .collect();
    assert_eq!(
        paths,
        [
            "team/runbooks/Deploy runbook.md",
            "team/runbooks/2026-10-14__roll-back-first.md"
        ]
    );
    let text = String::from_utf8(page.items[0].content.as_ref().unwrap().bytes.to_vec()).unwrap();
    assert!(text.starts_with("Run make deploy.\n"), "{text}");
    assert!(text.contains("stash-fetched-at:"), "{text}");
    assert_eq!(page.next, Some(Cursor::new("page-2")));
}

#[tokio::test]
async fn a_file_that_is_not_markdown_holds_the_body_exactly() {
    let body = "id,name\n1,peanut\n";
    let (plugin, _) = start(&config("plugin = \"notes\""), move |message, _| {
        hello(message, &["get"]).unwrap_or_else(|| {
            ok(
                message,
                json!({ "record": { "id": "r1", "name": "allergies.csv", "body": body } }),
            )
        })
    })
    .await;
    let source = Mounted::new(plugin.unwrap(), Intervals::default(), &[]);

    let content = source.get(&BackendId::from("r1")).await.unwrap();

    assert_eq!(content.bytes.as_ref(), body.as_bytes());
}

#[tokio::test]
async fn a_record_with_a_time_a_folder_a_name_or_an_id_that_does_not_parse_is_malformed_and_names_it()
 {
    let cases = [
        ("updated_at", json!("2026-10-14 09:00"), "2026-10-14 09:00"),
        ("dir", json!("team/runbooks/"), "team/runbooks/"),
        ("dir", json!("team/.git"), ".git"),
        ("name", json!(".env"), ".env"),
        ("name", json!("team/notes.md"), "team/notes.md"),
        ("id", json!(" "), "empty"),
    ];
    for (field, value, named) in cases {
        let (plugin, _) = start(&config("plugin = \"notes\""), move |message, _| {
            hello(message, &["get"]).unwrap_or_else(|| {
                let mut bad = record("r1");
                bad[field] = value.clone();
                ok(message, json!({ "record": bad }))
            })
        })
        .await;

        let Err(error) = plugin.unwrap().get(&BackendId::from("r1")).await else {
            panic!("the {field} parses");
        };

        assert_eq!(error.kind, BackendErrorKind::Malformed, "{field}");
        assert!(error.to_string().contains(named), "{field}: {error}");
    }
}

#[tokio::test]
async fn a_record_shows_the_preview_that_the_plugin_gives_or_else_its_body() {
    let (plugin, _) = start(&config("plugin = \"notes\""), |message, _| {
        hello(message, &["search"]).unwrap_or_else(|| {
            let mut short = record("short");
            short["preview"] = json!("A short line.");
            ok(
                message,
                json!({ "results": [{ "record": short }, { "record": record("plain") }] }),
            )
        })
    })
    .await;
    let source = Mounted::new(plugin.unwrap(), Intervals::default(), &[]);
    let request = SearchRequest::new("q", NamespaceScope::All, NonZeroUsize::new(2).unwrap());

    let hits = source.search(&request).await.unwrap();

    let previews: Vec<_> = hits.iter().map(|hit| hit.item.preview.as_deref()).collect();
    assert_eq!(
        previews,
        [Some("A short line."), Some("The text of plain.")]
    );
}

#[tokio::test]
async fn an_error_has_the_kind_that_the_plugin_names_and_keeps_the_plugin() {
    let calls = Arc::new(Mutex::new(0));
    let counted = Arc::clone(&calls);
    let (plugin, seen) = start(
        &config("plugin = \"notes\"\nenv = { TOKEN = \"t\" }"),
        move |message, _| {
            hello(message, &["get"]).unwrap_or_else(|| {
                let mut calls = counted.lock().unwrap();
                *calls += 1;
                match *calls {
                    1 => fail(message, "not_found", "no record r1"),
                    2 => fail(message, "access_denied", "the token expired"),
                    3 => Reply::Lines(vec![
                        json!({ "jsonrpc": "2.0", "id": message["id"],
                                "error": { "code": -32601, "message": "no such method" } })
                        .to_string(),
                    ]),
                    _ => ok(message, json!({ "record": record("r1") })),
                }
            })
        },
    )
    .await;
    let plugin = plugin.unwrap();
    let id = BackendId::from("r1");
    let kind = |result: Result<Box<dyn FileProjection>>| result.err().map(|error| error.kind);

    assert_eq!(
        kind(plugin.get(&id).await),
        Some(BackendErrorKind::NotFound)
    );
    assert_eq!(seen.starts(), 1, "a missing record keeps the plugin");
    assert_eq!(
        kind(plugin.get(&id).await),
        Some(BackendErrorKind::AccessDenied)
    );
    assert_eq!(
        kind(plugin.get(&id).await),
        Some(BackendErrorKind::Unsupported)
    );
    assert_eq!(kind(plugin.get(&id).await), None);

    assert_eq!(seen.starts(), 1, "a refused credential keeps the plugin");
}

#[tokio::test]
async fn a_plugin_that_exits_is_unavailable_and_the_next_call_starts_it_again() {
    let (plugin, seen) = start(&config("plugin = \"notes\""), |message, start| {
        hello(message, &["get"]).unwrap_or_else(|| match start {
            1 => Reply::Exit,
            _ => ok(message, json!({ "record": record("r1") })),
        })
    })
    .await;
    let plugin = plugin.unwrap();
    let id = BackendId::from("r1");

    let Err(error) = plugin.get(&id).await else {
        panic!("the plugin exited");
    };
    assert_eq!(error.kind, BackendErrorKind::Unavailable);
    assert!(error.is_transient(), "so `Mounted` retries it");
    assert!(plugin.get(&id).await.is_ok());
    assert_eq!(seen.starts(), 2);
}

#[tokio::test]
async fn a_stop_ends_the_running_plugin_and_the_next_call_starts_it_again() {
    let (plugin, seen) = start(&config("plugin = \"notes\""), |message, _| {
        hello(message, &["get"]).unwrap_or_else(|| ok(message, json!({ "record": record("r1") })))
    })
    .await;
    let plugin = plugin.unwrap();
    let id = BackendId::from("r1");
    assert!(plugin.get(&id).await.is_ok());

    plugin.stop().await;

    assert!(plugin.get(&id).await.is_ok());
    assert_eq!(seen.starts(), 2, "the stop ended the first process");
}

#[tokio::test]
async fn a_plugin_that_starts_again_with_other_methods_is_refused_until_the_mount_restarts() {
    let (plugin, _) = start(&config("plugin = \"notes\""), |message, start| {
        if message["method"] == "initialize" {
            let capabilities = if start == 1 {
                json!(["search", "get"])
            } else {
                json!(["get"])
            };
            return ok(
                message,
                json!({ "protocol_version": 1, "capabilities": capabilities }),
            );
        }
        match start {
            1 => Reply::Exit,
            _ => ok(message, json!({ "record": record("r1") })),
        }
    })
    .await;
    let plugin = plugin.unwrap();
    let id = BackendId::from("r1");
    assert!(plugin.get(&id).await.is_err(), "the first plugin exits");

    let Err(error) = plugin.get(&id).await else {
        panic!("the new plugin does not search");
    };

    assert_eq!(error.kind, BackendErrorKind::Validation);
    assert!(error.to_string().contains("restart the mount"), "{error}");
}

#[tokio::test]
async fn a_plugin_that_cannot_start_names_the_plugin_and_not_its_program() {
    let config = config("plugin = \"notes\"\ncommand = [\"/no/such/python3\"]");

    let Err(error) = Plugin::init(config, &SharedClients::default()).await else {
        panic!("the program does not exist");
    };

    assert!(
        error.to_string().contains("could not start notes"),
        "{error}"
    );
}

#[tokio::test]
async fn write_back_to_a_plugin_that_does_not_ingest_fails_at_start() {
    let (plugin, _) = start(
        &config("plugin = \"notes\"\nwrite.trajectory = {}"),
        |message, _| hello(message, &["search"]).unwrap_or(Reply::Silence),
    )
    .await;

    let Err(error) = plugin else {
        panic!("the plugin does not ingest");
    };
    assert_eq!(error.kind, BackendErrorKind::Validation);
}

#[tokio::test]
async fn a_plugin_of_another_protocol_version_fails_at_start() {
    let (plugin, _) = start(&config("plugin = \"notes\""), |message, _| {
        ok(
            message,
            json!({ "protocol_version": 2, "capabilities": ["list"] }),
        )
    })
    .await;

    let Err(error) = plugin else {
        panic!("the versions differ");
    };
    assert_eq!(error.kind, BackendErrorKind::Validation);
    assert!(error.to_string().contains("protocol 2"), "{error}");
}

#[tokio::test]
async fn a_search_sends_its_text_folder_and_filters_and_keeps_the_order() {
    let (plugin, _) = start(&config("plugin = \"notes\""), |message, _| {
        hello(message, &["search"]).unwrap_or_else(|| {
            assert_eq!(
                message["params"],
                json!({ "query": "deploy", "limit": 5,
                        "scope": { "subtree": "team/ops" },
                        "filters": [
                            { "key": "size", "op": "eq", "value": { "number": 3.0 } },
                            { "key": "createdAt", "op": "gte",
                              "value": { "datetime": "2026-10-14T00:00:00Z" } },
                        ] })
            );
            ok(
                message,
                json!({ "results": [
                    { "record": record("best"), "score": 0.9 },
                    { "record": record("next") },
                ] }),
            )
        })
    })
    .await;
    let folder = NamespaceScope::subtree(BackendDirPath::parse("team/ops").unwrap());
    let request =
        SearchRequest::new("deploy", folder, NonZeroUsize::new(5).unwrap()).with_filters(vec![
            MetadataFilter {
                key: "size".into(),
                op: FilterOp::Equals,
                value: FilterValue::number(3.0),
            },
            MetadataFilter {
                key: "createdAt".into(),
                op: FilterOp::GreaterThanOrEquals,
                value: FilterValue::DateTime(1_791_936_000),
            },
        ]);

    let hits = plugin.unwrap().search(&request).await.unwrap();

    let ids: Vec<&str> = hits.iter().map(|hit| hit.item.id()).collect();
    assert_eq!(ids, ["best", "next"]);
    assert_eq!(hits[0].score, Some(0.9));
}

#[tokio::test]
async fn an_ingest_sends_one_token_for_one_batch_and_returns_the_plugins_id() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&sent);
    let (plugin, _) = start(
        &config("plugin = \"notes\"\nwrite.trajectory = {}\nsettings = { user = \"alice\" }"),
        move |message, _| {
            hello(message, &["ingest"]).unwrap_or_else(|| {
                kept.lock().unwrap().push(message["params"].clone());
                ok(message, json!({ "id": "event-1" }))
            })
        },
    )
    .await;
    let source = Mounted::new(
        plugin.unwrap(),
        Intervals::default(),
        &[stash_backend::WriteBack::Trajectory],
    );
    let at = UNIX_EPOCH + Duration::from_secs(1_791_936_000);
    let batch = TrajectoryBatch::new(
        SessionId::try_from("session-1").unwrap(),
        vec![Turn::new(Role::User, "Deploy it.", at, "turn-1")],
    );

    assert!(source.can(Capability::Ingest));
    assert_eq!(
        source
            .ingest(stash_backend::WriteItem::Trajectory(&batch))
            .await
            .unwrap()
            .as_ref(),
        "event-1"
    );
    source
        .ingest(stash_backend::WriteItem::Trajectory(&batch))
        .await
        .unwrap();

    let sent = sent.lock().unwrap();
    assert_eq!(
        sent[0]["token"], sent[1]["token"],
        "a retry is the same write"
    );
    assert_eq!(sent[0]["session"], "session-1");
    assert_eq!(
        sent[0]["turns"],
        json!([{ "id": "turn-1", "role": "user", "text": "Deploy it.",
                 "at": "2026-10-14T00:00:00Z" }])
    );
}

#[test]
fn a_plugin_destination_is_its_name_program_environment_and_settings_for_turns_only() {
    let writer = "plugin = \"notes\"\nwrite.trajectory = {}\nsettings = { user = \"alice\" }";
    let destination = |table: &str| Plugin::destination(&config(table), WriteBack::Trajectory);
    assert_eq!(
        destination(writer),
        Some(vec![
            "notes".to_string(),
            r#"["stash-source-notes"]"#.to_string(),
            "{}".to_string(),
            r#"{"user":"alice"}"#.to_string(),
        ])
    );
    for (keys, moves) in [
        ("command = [\"stash-source-notes\"]", false),
        ("command = [\"python3\", \"notes.py\"]", true),
        ("env = { NOTES_URL = \"https://notes.example.com\" }", true),
    ] {
        let edited = destination(&format!("{writer}\n{keys}"));
        assert_eq!(edited != destination(writer), moves, "{keys}");
    }
    assert_ne!(
        destination(&writer.replace("alice", "bob")),
        destination(writer),
        "the settings name the store"
    );
    assert_eq!(Plugin::destination(&config(writer), WriteBack::Notes), None);
    assert_eq!(
        destination("plugin = \"notes\""),
        None,
        "a plugin that writes nothing back has no destination"
    );
}

#[test]
fn a_plugin_runs_its_named_program_unless_a_command_replaces_it() {
    let named = config("plugin = \"mem0\"");
    assert_eq!(named.program(), ("stash-source-mem0".to_string(), &[][..]));

    let replaced = config("plugin = \"mem0\"\ncommand = [\"python3\", \"mem0.py\"]");
    assert_eq!(
        replaced.program(),
        ("python3".to_string(), &["mem0.py".to_string()][..])
    );
}

#[test]
fn a_plugin_table_reads_each_kind_of_variable_and_refuses_an_unknown_key() {
    let table = config(
        r#"
        plugin = "mem0"
        settings = { user_id = "alice", page = 2 }
        env = { A = "text", B = { from_env = "HOME" }, C = { file = "/run/secrets/mem0" }, D = { command = ["op", "read", "x"] } }
        "#,
    );
    assert_eq!(table.settings["page"], json!(2));
    assert_eq!(table.env.len(), 4);
    assert!(Plugin::validate_config(&table).is_ok());

    for refused in [
        "plugin = \"mem0\"\nenv = { B = { from_env = \"HOME\", extra = 1 } }",
        "plugin = \"mem0\"\nenv = { D = { command = [] } }",
    ] {
        assert!(
            toml::from_str::<PluginConfig>(refused).is_err(),
            "{refused}"
        );
    }
    let typo = toml::from_str::<PluginConfig>("plugin = \"mem0\"\nsetings = {}");
    assert!(typo.unwrap_err().to_string().contains("setings"));
}

#[test]
fn a_plugin_name_or_a_variable_that_cannot_be_used_is_refused() {
    for table in [
        "plugin = \"../mem0\"",
        "plugin = \"Mem0\"",
        "plugin = \"mem0\"\ncommand = [\" \"]",
        "plugin = \"mem0\"\nenv = { \"A=B\" = \"x\" }",
    ] {
        assert!(
            Plugin::validate_config(&config(table)).is_err(),
            "{table} is refused"
        );
    }
}

#[tokio::test]
async fn each_request_to_a_plugin_is_named_by_its_method_and_keeps_its_outcome() {
    let (spans, _guard) = stash_backend::spans::capture();
    let calls = Arc::new(Mutex::new(0));
    let counted = Arc::clone(&calls);
    let (plugin, _) = start(&config("plugin = \"notes\""), move |message, _| {
        hello(message, &["get", "search"]).unwrap_or_else(|| {
            let mut calls = counted.lock().unwrap();
            *calls += 1;
            match (message["method"].as_str(), *calls) {
                (Some("get"), 1) => fail(message, "not_found", "no record r1"),
                (Some("get"), _) => ok(message, json!({ "record": record("r1") })),
                _ => ok(message, json!({ "results": [] })),
            }
        })
    })
    .await;
    let source =
        Mounted::new(plugin.unwrap(), Intervals::default(), &[]).labelled("plugin", "notes");
    let id = BackendId::from("r1");
    let request = SearchRequest::new("q", NamespaceScope::All, NonZeroUsize::new(2).unwrap());

    assert!(source.get(&id).await.is_err());
    assert!(source.get(&id).await.is_ok());
    assert!(source.search(&request).await.is_ok());

    let plugin = Some("plugin".to_owned());
    assert_eq!(
        requests(&spans),
        [
            // The handshake at start has no `call` span, so the layer does not count it.
            ("initialize".to_owned(), None, "ok".to_owned()),
            ("get".to_owned(), plugin.clone(), "not_found".to_owned()),
            ("get".to_owned(), plugin.clone(), "ok".to_owned()),
            ("search".to_owned(), plugin, "ok".to_owned()),
        ]
    );
}

#[tokio::test]
async fn a_plugin_that_starts_again_inside_a_call_counts_its_handshake_as_initialize() {
    let (spans, _guard) = stash_backend::spans::capture();
    let (plugin, seen) = start(&config("plugin = \"notes\""), |message, start| {
        hello(message, &["get"]).unwrap_or_else(|| match start {
            1 => Reply::Exit,
            _ => ok(message, json!({ "record": record("r1") })),
        })
    })
    .await;
    let source =
        Mounted::new(plugin.unwrap(), Intervals::default(), &[]).labelled("plugin", "notes");

    assert!(
        source.get(&BackendId::from("r1")).await.is_ok(),
        "the retry starts it again"
    );

    assert_eq!(seen.starts(), 2);
    let plugin = Some("plugin".to_owned());
    assert_eq!(
        requests(&spans),
        [
            ("initialize".to_owned(), None, "ok".to_owned()),
            ("get".to_owned(), plugin.clone(), "unavailable".to_owned()),
            ("initialize".to_owned(), plugin.clone(), "ok".to_owned()),
            ("get".to_owned(), plugin, "ok".to_owned()),
        ]
    );
}
