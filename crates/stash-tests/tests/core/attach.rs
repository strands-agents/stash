//! `stash attach` and `stash detach` for Kiro and Codex, local and global: the
//! files that each harness reads, what a second attach changes, and what
//! detach leaves. No harness runs, and the memory is a `MockGateway`.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;
use stash_tests::init_logging;
use stash_tests::mock_gateway::MockGateway;
use stash_tests::mount::{Mount, SOURCE, scratch_dir};

const BEGIN: &str = "<!-- BEGIN strands-stash -->";
const END: &str = "<!-- END strands-stash -->";

/// A ready mount whose config names `harnesses`.
fn mount_for(gateway: &MockGateway, harnesses: &[&str]) -> Mount {
    let mount = Mount::builder()
        .source(gateway.memory_source(SOURCE))
        .harnesses(harnesses)
        .start();
    mount.await_state("ready");
    mount
}

fn attach(mount: &Mount, args: &[&str]) {
    let mut all = vec!["attach", mount.name()];
    all.extend_from_slice(args);
    let out = mount.cli_bare(&all);
    assert_eq!(out.code, 0, "stash {all:?}:\n{}\n{}", out.text, mount.log());
}

fn detach(mount: &Mount, args: &[&str]) {
    let mut all = vec!["detach"];
    all.extend_from_slice(args);
    let out = mount.cli_bare(&all);
    assert_eq!(out.code, 0, "stash {all:?}:\n{}\n{}", out.text, mount.log());
}

fn json(path: &Path) -> Value {
    let text = fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}\n{text}", path.display()))
}

/// The text of each file of `files`, or `None` for a file that is not there.
fn contents(files: &[PathBuf]) -> Vec<Option<String>> {
    files
        .iter()
        .map(|path| fs::read_to_string(path).ok())
        .collect()
}

/// The command of the Kiro hook of `trigger` in the hook file `hooks`.
fn kiro_command<'a>(hooks: &'a Value, trigger: &str) -> &'a str {
    hooks["hooks"]
        .as_array()
        .unwrap_or_else(|| panic!("no hooks in {hooks}"))
        .iter()
        .find(|hook| hook["trigger"] == trigger)
        .and_then(|hook| hook["action"]["command"].as_str())
        .unwrap_or_else(|| panic!("no {trigger} hook in {hooks}"))
}

/// Asserts that the Kiro files below `home` are those of an attach of `mount`.
fn assert_kiro_attached(mount: &Mount, home: &Path) {
    let hooks = json(&home.join(".kiro/hooks/strands-stash.json"));
    assert_eq!(hooks["version"], "v1", "{hooks}");
    assert_eq!(
        hooks["hooks"].as_array().map(Vec::len),
        Some(2),
        "Kiro gets a Stop and a SessionStart hook, and no PostToolUse: {hooks}"
    );
    for (trigger, event) in [("Stop", "turn-end"), ("SessionStart", "session-start")] {
        let command = kiro_command(&hooks, trigger);
        assert!(
            command.contains(&format!(
                "hook --name {} --event {event} --source kiro",
                mount.name()
            )),
            "{trigger}: {command}"
        );
    }
    let steering = fs::read_to_string(home.join(".kiro/steering/strands-stash.md")).unwrap();
    assert!(
        steering.contains(BEGIN) && steering.contains(END),
        "{steering}"
    );
    assert!(
        steering.contains(&mount.mount_point().display().to_string()),
        "the steering names the mount point: {steering}"
    );
    let mcp = json(&home.join(".kiro/settings/mcp.json"));
    assert_eq!(
        mcp["mcpServers"]["stash"]["args"],
        serde_json::json!(["mcp", mount.name()]),
        "{mcp}"
    );
}

#[test]
fn a_kiro_attach_writes_its_hook_steering_and_mcp_files_once_and_detach_removes_them() {
    init_logging();
    let gateway = MockGateway::start();
    let mount = mount_for(&gateway, &["kiro"]);
    let project = mount.project().to_path_buf();
    let files = [
        project.join(".kiro/hooks/strands-stash.json"),
        project.join(".kiro/steering/strands-stash.md"),
        project.join(".kiro/settings/mcp.json"),
    ];

    attach(&mount, &[&project.to_string_lossy()]);
    assert_kiro_attached(&mount, &project);
    let first = contents(&files);
    attach(&mount, &[&project.to_string_lossy()]);
    assert_eq!(contents(&files), first, "a second attach changes nothing");

    detach(&mount, &[&project.to_string_lossy()]);
    assert_eq!(
        contents(&files),
        [None, None, None],
        "detach removes each file that attach made"
    );
}

#[test]
fn an_attach_notes_a_claude_code_older_than_the_exec_form_of_its_hooks() {
    init_logging();
    let gateway = MockGateway::start();
    let mount = mount_for(&gateway, &["claude"]);
    let project = mount.project().to_string_lossy().into_owned();
    let bin = scratch_dir().join("fake-claude");
    fs::create_dir_all(&bin).unwrap();
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let attach = |version: &str| {
        let claude = bin.join("claude");
        fs::write(&claude, format!("#!/bin/sh\necho '{version}'\n")).unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&claude, fs::Permissions::from_mode(0o755)).unwrap();
        mount.cli_bare_env(&["attach", mount.name(), &project], &[("PATH", &path)])
    };

    let old = attach("2.1.138 (Claude Code)");
    assert_eq!(old.code, 0, "the hooks are still installed:\n{}", old.text);
    assert!(
        old.text
            .contains("Claude Code 2.1.138 is older than 2.1.139"),
        "{}",
        old.text
    );
    let new = attach("2.1.139 (Claude Code)");
    assert_eq!(new.code, 0, "{}", new.text);
    assert!(!new.text.contains("is older than"), "{}", new.text);
}

#[test]
fn a_codex_attach_keeps_the_users_own_entries_and_detach_gives_them_back() {
    init_logging();
    let gateway = MockGateway::start();
    let mount = mount_for(&gateway, &["codex"]);
    let project = mount.project().to_path_buf();
    fs::create_dir_all(project.join(".codex")).unwrap();
    let agents = project.join("AGENTS.md");
    let hooks = project.join(".codex/hooks.json");
    let config = project.join(".codex/config.toml");
    fs::write(&agents, "# My project\n\nUse tabs.\n").unwrap();
    fs::write(
        &hooks,
        r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"my-own-hook"}]}]}}"#,
    )
    .unwrap();
    fs::write(&config, "[mcp_servers.other]\ncommand = \"other\"\n").unwrap();
    let before = contents(&[agents.clone(), hooks.clone(), config.clone()]);

    attach(&mount, &[&project.to_string_lossy()]);

    let steering = fs::read_to_string(&agents).unwrap();
    assert!(
        steering.starts_with("# My project\n\nUse tabs.\n"),
        "{steering}"
    );
    assert!(
        steering.contains(BEGIN) && steering.contains(END),
        "{steering}"
    );
    let written = json(&hooks);
    let commands = |event: &str| -> Vec<String> {
        written["hooks"][event]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|group| group["hooks"].as_array().cloned().unwrap_or_default())
            .filter_map(|hook| hook["command"].as_str().map(str::to_string))
            .collect()
    };
    assert!(
        commands("Stop").contains(&"my-own-hook".to_string()),
        "{written}"
    );
    for (event, argument) in [
        ("Stop", "turn-end"),
        ("SessionStart", "session-start"),
        ("PostToolUse", "tool-end"),
    ] {
        assert!(
            commands(event)
                .iter()
                .any(|command| command.contains(&format!(
                    "hook --name {} --event {argument} --source codex",
                    mount.name()
                ))),
            "{event}: {written}"
        );
    }
    let toml = fs::read_to_string(&config).unwrap();
    assert!(toml.contains("[mcp_servers.other]"), "{toml}");
    assert!(toml.contains("[mcp_servers.stash]"), "{toml}");
    assert!(
        toml.contains(&format!("\"mcp\", \"{}\"", mount.name())),
        "{toml}"
    );

    detach(&mount, &[&project.to_string_lossy()]);
    let after = contents(&[agents, hooks.clone(), config]);
    assert_eq!(
        after[0], before[0],
        "AGENTS.md is the user's again, byte for byte"
    );
    assert_eq!(
        after[2], before[2],
        "config.toml is the user's again, byte for byte"
    );
    // Stash writes hooks.json again as formatted JSON, so only its content is
    // the user's.
    assert_eq!(
        json(&hooks),
        serde_json::from_str::<Value>(before[1].as_deref().unwrap()).unwrap(),
        "only the user's hook stays"
    );
}

#[test]
fn a_global_kiro_attach_writes_into_the_harness_home_and_detach_global_removes_it() {
    init_logging();
    let gateway = MockGateway::start();
    let mount = mount_for(&gateway, &["kiro"]);
    // A local test home: the harness home of a global attach is the folder
    // around the data root, not the real home of the user.
    let home = mount
        .data_root()
        .parent()
        .expect("a data root in a folder")
        .to_path_buf();
    let files = [
        home.join(".kiro/hooks/strands-stash.json"),
        home.join(".kiro/steering/strands-stash.md"),
        home.join(".kiro/settings/mcp.json"),
    ];

    attach(&mount, &["--global"]);
    assert_kiro_attached(&mount, &home);
    assert!(
        !mount.project().join(".kiro").exists(),
        "a global attach writes nothing in the workspace"
    );

    detach(&mount, &["--global"]);
    assert_eq!(contents(&files), [None, None, None]);
}
