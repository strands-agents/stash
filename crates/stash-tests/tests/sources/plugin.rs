//! A `plugin` source, with the example plugin of the Python SDK,
//! `integrations/plugin-sdk/python/examples/notes.py`: it serves the Markdown
//! files of one folder, and writes each session that it ingests to
//! `sessions/` of that folder. It needs `python3`, and no AWS.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;
use stash_tests::init_logging;
use stash_tests::mount::{Mount, Source, scratch_dir};
use stash_tests::sync::{assistant, await_drained, fire_stop_hook, user, write_transcript};

const NAME: &str = "notes";
/// The text of `team/deploy.md`.
const DEPLOY_NOTE: &str = "Run make deploy, then check the deploy log.";
/// The text of `lunch.md`.
const LUNCH_NOTE: &str = "Tacos on Friday.";

fn sdk() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../integrations/plugin-sdk/python")
}

/// A new folder of two notes: `team/deploy.md` and `lunch.md`.
pub(crate) fn notes_folder() -> PathBuf {
    let root = scratch_dir().join("notes");
    fs::create_dir_all(root.join("team")).unwrap();
    fs::write(root.join("team/deploy.md"), DEPLOY_NOTE).unwrap();
    fs::write(root.join("lunch.md"), LUNCH_NOTE).unwrap();
    root
}

/// The keys of a source that runs `notes.py` over `root`, then `more`.
pub(crate) fn notes_keys(root: &Path, more: &str) -> String {
    plugin_keys(&sdk().join("examples/notes.py"), root, more)
}

/// The keys of a source that runs the Python `script` over `root`, then
/// `more`. The script can import the SDK and the examples.
fn plugin_keys(script: &Path, root: &Path, more: &str) -> String {
    format!(
        "plugin = \"notes\"\n\
         command = [\"python3\", \"-u\", {script:?}]\n\
         settings = {{ root = {root:?} }}\n\
         env = {{ PYTHONPATH = {path:?} }}\n\
         {more}",
        script = script.display().to_string(),
        root = root.display().to_string(),
        path = format!(
            "{}:{}",
            sdk().join("src").display(),
            sdk().join("examples").display()
        ),
    )
}

/// `notes.py` with a plan: show `team/` and `empty/`, and list `team/`.
const PLANNED_NOTES: &str = r#"
from notes import plugin

@plugin.plan
def plan(root, replays):
    return {
        "directories": ["team", "empty"],
        "steps": [{"list": {"limit": 10, "scope": {"subtree": "team"}}}],
    }

plugin.run()
"#;

/// A mount whose only source is `source`, once the mount is ready.
fn mount_on(source: Source) -> Mount {
    let mut mount = Mount::builder().source(source).start();
    let page = mount.mount_point().join(format!("_sources/{NAME}.md"));
    mount.await_ready(&page, |file| file.is_file());
    mount
}

fn source_page(mount: &Mount) -> String {
    fs::read_to_string(mount.mount_point().join(format!("_sources/{NAME}.md"))).unwrap()
}

/// The report of `stash search` for `query` in `path`, as JSON.
fn search(mount: &Mount, path: &str, query: &str) -> Value {
    let out = mount.cli_bare(&["search", mount.name(), query, "--path", path, "--json"]);
    assert_eq!(
        out.code,
        0,
        "{}\n--- mount log ---\n{}",
        out.text,
        mount.log()
    );
    serde_json::from_str(&out.text).unwrap_or_else(|e| panic!("{e}: {}", out.text))
}

/// The path of each hit of a search report.
fn hits(report: &Value) -> Vec<PathBuf> {
    report["results"][0]["hits"]
        .as_array()
        .unwrap_or_else(|| panic!("no hits in {report}"))
        .iter()
        .map(|hit| PathBuf::from(hit["path"].as_str().unwrap()))
        .collect()
}

#[test]
fn a_plugin_that_does_not_plan_starts_with_no_files_and_a_search_writes_each_hit() {
    init_logging();
    let root = notes_folder();
    let mount = mount_on(Source::plugin(NAME, &notes_keys(&root, "")));

    let page = source_page(&mount);
    assert!(!page.contains("Status: failed"), "{page}");
    assert!(page.contains("Served by the plugin `notes`."), "{page}");
    assert!(page.contains("The Markdown files of one folder."), "{page}");
    let folder = mount.mount_point().join(format!("plugin/{NAME}"));
    assert!(
        !mount.files().iter().any(|file| file.starts_with(&folder)),
        "no plan, so nothing loads\n{}",
        mount.tree()
    );

    let found = hits(&search(&mount, "/plugin/notes/*", "deploy"));
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].starts_with(folder.join("team")),
        "the hit is in the folder of its note: {found:?}"
    );
    let text = fs::read_to_string(&found[0]).unwrap();
    assert!(text.starts_with(DEPLOY_NOTE), "{text}");

    let none = hits(&search(&mount, "/plugin/notes/*", "nothingmatches"));
    assert!(none.is_empty(), "{none:?}");
}

#[test]
fn a_plugin_that_plans_loads_what_its_plan_lists_when_the_mount_starts() {
    init_logging();
    let root = notes_folder();
    let script = root.parent().unwrap().join("planned_notes.py");
    fs::write(&script, PLANNED_NOTES).unwrap();
    let mount = mount_on(Source::plugin(NAME, &plugin_keys(&script, &root, "")));

    let folder = mount.mount_point().join(format!("plugin/{NAME}"));
    let loaded: Vec<PathBuf> = mount
        .files()
        .into_iter()
        .filter(|file| file.starts_with(&folder))
        .collect();
    assert_eq!(
        loaded.len(),
        1,
        "the plan lists team/ only\n{}",
        mount.tree()
    );
    assert!(loaded[0].starts_with(folder.join("team")), "{loaded:?}");
    let text = fs::read_to_string(&loaded[0]).unwrap();
    assert!(text.starts_with(DEPLOY_NOTE), "{text}");
    assert!(
        folder.join("empty").is_dir(),
        "a folder of the plan shows with no record in it\n{}",
        mount.tree()
    );
}

#[test]
fn a_search_of_one_folder_of_a_plugin_finds_only_the_notes_in_it() {
    init_logging();
    let root = notes_folder();
    let mount = mount_on(Source::plugin(NAME, &notes_keys(&root, "")));

    let everywhere = hits(&search(&mount, "/plugin/notes/*", "friday"));
    assert_eq!(everywhere.len(), 1, "{everywhere:?}");
    assert!(
        fs::read_to_string(&everywhere[0])
            .unwrap()
            .starts_with(LUNCH_NOTE),
        "{everywhere:?}"
    );

    let in_team = hits(&search(&mount, "/plugin/notes/team/*", "deploy"));
    assert_eq!(in_team.len(), 1, "{in_team:?}");
    assert!(
        fs::read_to_string(&in_team[0])
            .unwrap()
            .starts_with(DEPLOY_NOTE),
        "{in_team:?}"
    );

    let not_in_team = hits(&search(&mount, "/plugin/notes/team/*", "friday"));
    assert!(
        not_in_team.is_empty(),
        "lunch.md is not in team/: {not_in_team:?}"
    );
}

#[test]
fn a_session_is_written_back_to_a_plugin_that_ingests() {
    init_logging();
    let root = notes_folder();
    let mount = mount_on(Source::plugin(
        NAME,
        &notes_keys(&root, "write.trajectory = {}\n"),
    ));

    let session = "plugin-write";
    let transcript = mount.project().join(format!("{session}.jsonl"));
    write_transcript(
        &transcript,
        &[
            user("u1", "Where is the deploy log?"),
            assistant("u2", "It is in the deploy folder."),
        ],
    );
    let hook = fire_stop_hook(&mount, session, &transcript);
    assert_eq!(hook.code, 0, "{}", hook.text);
    await_drained(&mount, session);

    let sessions: Vec<PathBuf> = fs::read_dir(root.join("sessions"))
        .unwrap_or_else(|e| panic!("no sessions/ in {}: {e}\n{}", root.display(), mount.log()))
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(sessions.len(), 1, "one batch, one file: {sessions:?}");
    let name = sessions[0].file_name().unwrap().to_string_lossy();
    assert!(name.starts_with(&format!("{session}-")), "{name}");
    let text = fs::read_to_string(&sessions[0]).unwrap();
    assert!(text.contains("**user**"), "{text}");
    assert!(text.contains("Where is the deploy log?"), "{text}");
    assert!(text.contains("It is in the deploy folder."), "{text}");
}

#[test]
fn a_plugin_that_is_not_on_the_path_fails_alone_and_names_the_plugin() {
    init_logging();
    let good = Source::plugin("good", &notes_keys(&notes_folder(), ""));
    let mount = Mount::builder()
        .source(Source::plugin(NAME, "plugin = \"no-such-plugin\"\n"))
        .source(good)
        .start();
    mount.await_state("ready");

    let page = source_page(&mount);
    assert!(page.contains("Status: failed"), "{page}");
    assert!(
        page.contains("no-such-plugin"),
        "the reason names the plugin: {page}"
    );
    let good = fs::read_to_string(mount.mount_point().join("_sources/good.md")).unwrap();
    assert!(
        !good.contains("Status: failed"),
        "the other source still serves: {good}"
    );
}

/// A record whose refresh interval ends is got again from the plugin by its
/// id, so its file follows a note that changed in the store of the plugin.
/// An update of the source then stops the plugin and starts it again.
#[test]
fn a_planned_record_is_got_again_from_the_plugin_when_its_refresh_interval_ends() {
    init_logging();
    let root = notes_folder();
    let script = root.parent().unwrap().join("planned_notes.py");
    fs::write(&script, PLANNED_NOTES).unwrap();
    let mount = mount_on(Source::plugin(
        NAME,
        &plugin_keys(&script, &root, "refresh_interval_seconds = 1\n"),
    ));
    let folder = mount.mount_point().join(format!("plugin/{NAME}/team"));
    let file = mount
        .files()
        .into_iter()
        .find(|file| file.starts_with(&folder))
        .unwrap_or_else(|| panic!("no planned file\n{}", mount.tree()));

    let changed = "Run make deploy twice, then check the deploy log.";
    fs::write(root.join("team/deploy.md"), changed).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !fs::read_to_string(&file)
        .unwrap_or_default()
        .starts_with(changed)
    {
        assert!(
            std::time::Instant::now() < deadline,
            "the file did not follow the note\n{}",
            mount.log()
        );
        std::thread::sleep(std::time::Duration::from_millis(250));
    }

    let config = fs::read_to_string(mount.config()).unwrap();
    let new = mount.config().with_file_name("new.toml");
    fs::write(
        &new,
        config.replace(
            "refresh_interval_seconds = 1",
            "refresh_interval_seconds = 2",
        ),
    )
    .unwrap();
    let updated = mount.cli_bare(&["update", mount.name(), "--config", &new.to_string_lossy()]);
    assert_eq!(updated.code, 0, "{}\n{}", updated.text, mount.log());
    mount.await_state("ready");
    assert!(
        fs::read_to_string(&file)
            .unwrap_or_default()
            .starts_with(changed),
        "the plugin that started again serves the note\n{}",
        mount.tree()
    );
}

/// A plan that a plugin may not run fails its source alone, and the page of the
/// source names why: a plan calls no tool, because a plugin has none; each
/// listing has a `limit`; and each search has a query.
#[test]
fn a_plan_that_calls_a_tool_lists_with_no_limit_or_searches_for_nothing_fails_its_source() {
    init_logging();
    let root = notes_folder();
    let plan = |name: &str, steps: &str| {
        let script = root.parent().unwrap().join(format!("{name}.py"));
        fs::write(
            &script,
            format!(
                "from notes import plugin\n\n\
                 @plugin.plan\n\
                 def plan(root, replays):\n    return {{\"steps\": [{steps}]}}\n\n\
                 plugin.run()\n"
            ),
        )
        .unwrap();
        script
    };
    let cases = [
        (
            "calls",
            plan("calls", r#"{"invoke": {"tool": "graph", "input": {}}}"#),
            "calls a tool, and a plugin has no tools",
        ),
        (
            "unlimited",
            plan("unlimited", r#"{"list": {"scope": {"subtree": "team"}}}"#),
            "needs a `limit` of at most",
        ),
        (
            "empty",
            plan(
                "empty",
                r#"{"search": {"query": " ", "limit": 5, "scope": {"subtree": ""}}}"#,
            ),
            "has a search with no query",
        ),
    ];
    let mut builder = Mount::builder().source(Source::plugin("good", &notes_keys(&root, "")));
    for (name, script, _) in &cases {
        builder = builder.source(Source::plugin(name, &plugin_keys(script, &root, "")));
    }
    let mount = builder.start();
    mount.await_state("ready");

    let page = |name: &str| {
        fs::read_to_string(mount.mount_point().join(format!("_sources/{name}.md")))
            .unwrap_or_default()
    };
    for (name, _, reason) in &cases {
        let text = page(name);
        assert!(
            text.contains("Status: failed") && text.contains(reason),
            "{name}: the page names {reason:?}\n{text}\n--- mount log ---\n{}",
            mount.log()
        );
    }
    assert!(!page("good").contains("Status: failed"), "{}", page("good"));
}
