//! The CLI: its help, and what a command refuses and how it says so: a bad
//! value of a config at `create`, a secret that cannot be read when its source
//! starts, and a command on a mount that it cannot work on. Nothing here
//! reaches AWS.

use std::fs;
use std::path::{Path, PathBuf};

use stash_tests::mount::{Mount, Source, scratch_dir};
use stash_tests::{Output, init_logging, stash, stash_command};

#[test]
fn help_describes_the_tool_and_lists_every_subcommand() {
    let help = stash(&["--help"]);

    assert_eq!(help.code, 0, "`--help` should exit 0:\n{}", help.text);

    for expected in [
        "Strands Stash",
        "Usage: stash [OPTIONS] <COMMAND>",
        "daemon",
        "create",
        "delete",
        "attach",
        "detach",
        "ls",
        "status",
        "search",
        "redrive",
    ] {
        assert!(
            help.text.contains(expected),
            "`--help` is missing {expected:?}:\n{}",
            help.text
        );
    }
}

// A bad value in a config: what `stash create` refuses, with the table, the
// key, and the reason, and a secret that cannot be read when its source starts.

const MEMORY: &str = "[sources.memory]\n\
     kind = \"agentcore-memory\"\n\
     arn = \"arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/test-abcdefghij\"\n\
     auth = { sigv4 = {} }\n";

/// The ARN of [`MEMORY`].
const ARN: &str = "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/test-abcdefghij";

const GATEWAY_URL: &str = "https://gw.gateway.bedrock-agentcore.us-east-1.amazonaws.com/mcp";

/// `stash create` of a mount with the source tables `sources`, in a new data
/// root: its exit code, and what it printed.
fn create(sources: &str) -> (i32, String) {
    let root = scratch_dir();
    let config = root.join("config.toml");
    fs::write(
        &config,
        format!(
            "version = 1\nmount_point = {:?}\nharnesses = [\"claude\"]\n\n{sources}",
            root.join("mnt").display().to_string()
        ),
    )
    .unwrap();
    let out = stash_command()
        .args(["create", "refused", "--config"])
        .arg(&config)
        .env("STASH_DATA_ROOT", root.join("state"))
        .env("STASH_CONTROL_ROOT", root.join("control"))
        .output()
        .expect("run stash create");
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.code().expect("stash create exited"), text)
}

#[test]
fn create_refuses_each_bad_value_and_names_its_key_and_why() {
    let mcp = |keys: &str| format!("[sources.issues]\nkind = \"mcp\"\n{keys}");
    let url = "url = \"https://issues.example.com/mcp\"\n";
    let gateway = |target: &str| {
        format!(
            "[sources.web]\nkind = \"gateway.web-search\"\ngateway_url = {GATEWAY_URL:?}\n\
             target = {target:?}\nauth = {{ sigv4 = {{}} }}\n"
        )
    };
    let memory = |arn: &str, keys: &str| {
        format!("[sources.memory]\nkind = \"agentcore-memory\"\narn = {arn:?}\n{keys}")
    };
    let cases: Vec<(&str, String, &[&str])> = vec![
        (
            "a header that is not a header name",
            mcp(&format!(
                "{url}headers = {{ \"bad name\" = {{ env = \"X\" }} }}\n"
            )),
            &["sources.issues", "must be an HTTP header name"],
        ),
        (
            "a header that the client sets",
            mcp(&format!(
                "{url}headers = {{ Content-Type = {{ env = \"X\" }} }}\n"
            )),
            &["sources.issues", "the client sets it"],
        ),
        (
            "the same header twice in another case",
            mcp(&format!(
                "{url}headers = {{ X-Team = {{ env = \"A\" }}, x-team = {{ env = \"B\" }} }}\n"
            )),
            &["sources.issues", "is named twice"],
        ),
        (
            "a bearer token from a variable and a file",
            mcp(&format!(
                "{url}auth = {{ bearer = {{ env = \"T\", file = \"/tmp/token\" }} }}\n"
            )),
            &["sources.issues", "set `env` or `file`, not both"],
        ),
        (
            "a bearer token from nowhere",
            mcp(&format!("{url}auth = {{ bearer = {{}} }}\n")),
            &["sources.issues", "missing field `env` or `file`"],
        ),
        (
            "SigV4 on a host that names no region",
            mcp(&format!("{url}auth = {{ sigv4 = {{}} }}\n")),
            &["sources.issues", "set `region`"],
        ),
        (
            "a target name with a slash",
            gateway("team/web"),
            &["sources.web", "must be one target name"],
        ),
        (
            "an empty target name",
            gateway(""),
            &["sources.web", "must name the connector target"],
        ),
        (
            "a namespace with an empty part",
            format!("{MEMORY}namespaces = [\"/actor//facts/*\"]\n"),
            &["sources.memory", "has an empty part between two '/'"],
        ),
        (
            "a namespace with a '*' that is not last",
            format!("{MEMORY}namespaces = [\"/actor/*/facts/*\"]\n"),
            &["sources.memory", "has a '*' that is not a last '/*'"],
        ),
        (
            "a prefetch window with an unknown unit",
            format!(
                "{MEMORY}prefetch = [{{ from = \"/*\", where = [\
                 {{ field = \"createdAt\", op = \"gt\", value = \"now-7w\" }}] }}]\n"
            ),
            &["sources.memory", "must end in d, h, or m"],
        ),
        (
            "a prefetch time that is not a time",
            format!(
                "{MEMORY}prefetch = [{{ from = \"/*\", where = [\
                 {{ field = \"createdAt\", op = \"gt\", value = \"yesterday\" }}] }}]\n"
            ),
            &["sources.memory", "RFC 3339"],
        ),
        (
            "a memory ARN whose region is not a region name",
            memory(
                "arn:aws:bedrock-agentcore:US_EAST_1:123456789012:memory/test-abcdefghij",
                "auth = { sigv4 = {} }\n",
            ),
            &["sources.memory", "is not a memory ARN"],
        ),
        (
            "an ARN of a resource that is not a memory",
            memory(
                "arn:aws:bedrock-agentcore:us-east-1:123456789012:gateway/test-abcdefghij",
                "auth = { sigv4 = {} }\n",
            ),
            &["sources.memory", "is not a memory ARN"],
        ),
        (
            "a memory endpoint that is not a URL",
            memory(ARN, "endpoint = \"not a url\"\nauth = { none = {} }\n"),
            &["sources.memory", "endpoint"],
        ),
        (
            "the Memory API of a China region without SigV4",
            memory(
                ARN,
                "endpoint = \"https://bedrock-agentcore.cn-north-1.amazonaws.com.cn\"\n\
                 auth = { none = {} }\n",
            ),
            &["sources.memory", "the Memory API takes only SigV4"],
        ),
    ];

    let mut wrong = Vec::new();
    for (what, sources, expected) in &cases {
        let (code, text) = create(sources);
        let missing: Vec<&str> = expected
            .iter()
            .copied()
            .filter(|part| !text.contains(part))
            .collect();
        if code != 1 || !missing.is_empty() {
            wrong.push(format!(
                "{what}: exit {code}, without {missing:?}\n{sources}\n--- output ---\n{text}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
}

/// A secret that is read only when its source starts: a source whose secret
/// cannot be read does not start, its `_sources` page says why, and the other
/// sources of the mount serve.
#[test]
fn a_source_whose_secret_cannot_be_read_does_not_start_and_its_page_says_why() {
    let server = env!("CARGO_BIN_EXE_mock-mcp-stdio");
    let cases: [(&str, &str, &str); 4] = [
        ("fails", r#"{ command = ["false"] }"#, "false failed"),
        (
            "silent",
            r#"{ command = ["true"] }"#,
            "true printed nothing",
        ),
        (
            "unset",
            r#"{ from_env = "STASH_TEST_NEVER_SET" }"#,
            "STASH_TEST_NEVER_SET is not set in the daemon's environment",
        ),
        (
            "nofile",
            r#"{ file = "/nonexistent/stash-token" }"#,
            "/nonexistent/stash-token",
        ),
    ];
    let mut builder = Mount::builder().source(Source::mcp_command("starts", server, &[]));
    for (name, value, _) in cases {
        builder = builder.source(Source::mcp_command(name, server, &[]).env("TOKEN", value));
    }
    let mount = builder.start();
    mount.await_state("ready");

    let page = |name: &str| {
        fs::read_to_string(mount.mount_point().join(format!("_sources/{name}.md")))
            .unwrap_or_default()
    };
    assert!(
        !page("starts").contains("Status: failed"),
        "{}",
        page("starts")
    );
    for (name, _, reason) in cases {
        let text = page(name);
        assert!(
            text.contains("Status: failed") && text.contains(reason),
            "{name}: the page names the reason {reason:?}\n{text}\n--- mount log ---\n{}",
            mount.log()
        );
    }
}

// A command that names a mount it cannot work on, or a mount that cannot be
// made: it exits 1, and says why and what to do.

/// A data root, its control root, and the mount point of a config, all below
/// one new folder.
struct Home {
    root: PathBuf,
}

impl Home {
    fn new() -> Home {
        Home {
            root: scratch_dir(),
        }
    }

    fn state(&self) -> PathBuf {
        self.root.join("state")
    }

    fn stash(&self, args: &[&str]) -> Output {
        let out = stash_command()
            .args(args)
            .env("STASH_DATA_ROOT", self.state())
            .env("STASH_CONTROL_ROOT", self.root.join("control"))
            .output()
            .expect("run stash");
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&out.stderr));
        Output {
            code: out.status.code().expect("stash exited"),
            text,
        }
    }

    /// A config with `mount_point` and `sources`, and its path.
    fn config(&self, mount_point: &Path, sources: &str) -> String {
        let path = self.root.join(format!(
            "config-{}.toml",
            fs::read_dir(&self.root).map_or(0, |dir| dir.count())
        ));
        fs::write(
            &path,
            format!(
                "version = 1\nmount_point = {:?}\nharnesses = [\"claude\"]\n\n{sources}",
                mount_point.display().to_string()
            ),
        )
        .unwrap();
        path.display().to_string()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = self.stash(&["daemon", "stop"]);
    }
}

/// A memory source whose actor is a template value, so the mount waits for
/// `bind` and makes no backend.
const PENDING: &str = "[sources.memory]\n\
     kind = \"agentcore-memory\"\n\
     arn = \"arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/test-abcdefghij\"\n\
     auth = { sigv4 = {} }\n\
     write.trajectory.actor = \"${actorId}\"\n";

/// A local server that cannot start: its program does not exist.
const BROKEN: &str = "[sources.broken]\nkind = \"mcp\"\ncommand = \"/no/such/server\"\n";

/// Asserts that `out` exits 1 and holds each of `parts`.
fn refused(what: &str, out: &Output, parts: &[&str]) -> Option<String> {
    let missing: Vec<&&str> = parts
        .iter()
        .filter(|part| !out.text.contains(**part))
        .collect();
    (out.code != 1 || !missing.is_empty()).then(|| {
        format!(
            "{what}: exit {}, without {missing:?}\n{}",
            out.code, out.text
        )
    })
}

#[test]
fn a_command_on_a_mount_that_does_not_exist_exits_1_and_says_to_create_it() {
    init_logging();
    let home = Home::new();
    // A mount that waits for `bind` keeps the daemon running.
    let config = home.config(&home.root.join("mnt"), PENDING);
    let out = home.stash(&["create", "pending", "--config", &config]);
    assert_eq!(out.code, 0, "{}", out.text);

    let workspace = home.root.join("project");
    fs::create_dir_all(&workspace).unwrap();
    let workspace = workspace.display().to_string();
    let wrong: Vec<String> = [
        (
            "bind",
            vec!["bind", "nope", "--set", "actorId=alice"],
            "does not exist",
        ),
        (
            "attach",
            vec!["attach", "nope", &workspace],
            "does not exist",
        ),
        ("compact", vec!["compact", "nope"], "is serving"),
    ]
    .iter()
    .filter_map(|(what, args, reason)| refused(what, &home.stash(args), &["\"nope\"", reason]))
    .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
}

/// `stash ls` prints a table of each mount, and `stash redrive` with no name
/// takes each mount and passes one that waits for `bind`, which has no writer.
#[test]
fn ls_prints_each_mount_and_a_redrive_of_every_mount_passes_one_that_waits_for_bind() {
    init_logging();
    let home = Home::new();
    let mount_point = home.root.join("mnt");
    let config = home.config(&mount_point, PENDING);
    let out = home.stash(&["create", "pending", "--config", &config]);
    assert_eq!(out.code, 0, "{}", out.text);

    let listed = home.stash(&["ls"]);
    assert_eq!(listed.code, 0, "{}", listed.text);
    let mut lines = listed.text.lines();
    let header = lines.next().unwrap_or_default();
    for column in ["NAME", "MOUNT POINT", "STATE", "UPTIME"] {
        assert!(
            header.contains(column),
            "no {column} in {header:?}\n{}",
            listed.text
        );
    }
    assert!(
        lines.any(|line| line.starts_with("pending ")
            && line.contains(&mount_point.display().to_string())),
        "no row of the mount\n{}",
        listed.text
    );

    let redriven = home.stash(&["redrive"]);
    assert_eq!(redriven.code, 0, "{}", redriven.text);
    assert!(
        redriven.text.contains("redriven_records"),
        "{}",
        redriven.text
    );
}

/// An HTTP source whose request cannot get its credential does not start, and
/// its `_sources` page says why: SigV4 with no AWS credentials, a bearer token
/// from a variable that is not set, and one whose value is not a header value.
/// The daemon starts with no AWS credentials, so no request leaves.
#[test]
fn an_http_source_whose_credential_cannot_be_had_does_not_start_and_its_page_says_why() {
    init_logging();
    let home = Home::new();
    let token = home.root.join("token");
    fs::create_dir_all(&home.root).unwrap();
    fs::write(&token, "one\ntwo").unwrap();
    let url = "https://gw.gateway.bedrock-agentcore.us-east-1.amazonaws.com/mcp";
    let cases = [
        (
            "signed",
            "auth = { sigv4 = {} }".to_string(),
            "no AWS credentials available",
        ),
        (
            "unset",
            "auth = { bearer = { env = \"STASH_TEST_NEVER_SET\" } }".to_string(),
            "STASH_TEST_NEVER_SET",
        ),
        (
            "broken",
            format!(
                "auth = {{ bearer = {{ file = {:?} }} }}",
                token.display().to_string()
            ),
            "the token is not a valid header value",
        ),
    ];
    // A source that starts, so the mount serves and writes the page of each.
    let server = env!("CARGO_BIN_EXE_mock-mcp-stdio");
    let mut sources =
        format!("[sources.starts]\nkind = \"mcp\"\ncommand = {server:?}\nargs = []\n\n");
    for (name, auth, _) in &cases {
        sources.push_str(&format!(
            "[sources.{name}]\nkind = \"mcp\"\nurl = {url:?}\n{auth}\n\n"
        ));
    }
    let mount_point = home.root.join("mnt");
    let config = home.config(&mount_point, &sources);
    let mut create = stash_command();
    create
        .args(["create", "nocreds", "--config", &config])
        .env("STASH_DATA_ROOT", home.state())
        .env("STASH_CONTROL_ROOT", home.root.join("control"))
        .env("AWS_CONFIG_FILE", "/nonexistent/aws-config")
        .env(
            "AWS_SHARED_CREDENTIALS_FILE",
            "/nonexistent/aws-credentials",
        )
        .env("AWS_EC2_METADATA_DISABLED", "true");
    for variable in [
        "AWS_ACCESS_KEY_ID",
        "AWS_SECRET_ACCESS_KEY",
        "AWS_SESSION_TOKEN",
        "AWS_PROFILE",
        "AWS_WEB_IDENTITY_TOKEN_FILE",
        "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
        "AWS_CONTAINER_CREDENTIALS_FULL_URI",
    ] {
        create.env_remove(variable);
    }
    let out = create.output().expect("run stash create");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let page_of = |name: &str| {
        fs::read_to_string(mount_point.join(format!("_sources/{name}.md"))).unwrap_or_default()
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while cases
        .iter()
        .any(|(name, _, _)| !page_of(name).contains("Status:"))
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    for (name, _, reason) in &cases {
        let page = page_of(name);
        assert!(
            page.contains("Status: failed") && page.contains(reason),
            "{name}: the page names {reason:?}\n{page}\n--- create ---\n{text}"
        );
    }
}

#[test]
fn bind_refuses_a_variable_that_the_config_does_not_name() {
    init_logging();
    let home = Home::new();
    let config = home.config(&home.root.join("mnt"), PENDING);
    assert_eq!(
        home.stash(&["create", "pending", "--config", &config]).code,
        0
    );

    let out = home.stash(&["bind", "pending", "--set", "userId=alice"]);
    let wrong = refused(
        "a variable that the config does not name",
        &out,
        &["has no variable", "userId"],
    );
    assert!(wrong.is_none(), "{}", wrong.unwrap_or_default());
}

#[test]
fn a_create_again_of_a_mount_that_failed_says_why_and_to_delete_it_first() {
    init_logging();
    let home = Home::new();
    let config = home.config(&home.root.join("mnt"), BROKEN);
    let out = home.stash(&["create", "broken", "--config", &config]);
    assert_eq!(out.code, 0, "create starts the mount: {}", out.text);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !home
        .stash(&["status", "broken"])
        .text
        .contains("state: failed")
    {
        assert!(
            std::time::Instant::now() < deadline,
            "the mount did not fail"
        );
        std::thread::sleep(std::time::Duration::from_millis(250));
    }

    let out = home.stash(&["create", "broken", "--config", &config]);
    let wrong = refused(
        "a create again of a failed mount",
        &out,
        &["/no/such/server", "delete it, then create it again"],
    );
    assert!(wrong.is_none(), "{}", wrong.unwrap_or_default());
}

#[test]
fn create_refuses_a_mount_that_cannot_be_made_and_says_why() {
    init_logging();
    let home = Home::new();
    fs::create_dir_all(home.state()).unwrap();
    let file = home.root.join("a-file");
    fs::write(&file, "not a folder").unwrap();

    let cases = [
        (
            "a mount point in the data root",
            "inside",
            home.config(&home.state().join("mnt"), PENDING),
            vec!["must not overlap the reserved Stash state directory"],
        ),
        (
            "a mount point that is a file",
            "onfile",
            home.config(&file, PENDING),
            vec!["exists and is not a directory"],
        ),
        (
            "a mount name with a slash",
            "team/memory",
            home.config(&home.root.join("mnt"), PENDING),
            vec!["invalid mount name", "team/memory"],
        ),
    ];
    let wrong: Vec<String> = cases
        .iter()
        .filter_map(|(what, name, config, parts)| {
            refused(
                what,
                &home.stash(&["create", name, "--config", config]),
                parts,
            )
        })
        .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
}

#[test]
fn a_data_root_that_is_a_file_is_refused_and_named() {
    init_logging();
    let root = scratch_dir();
    let file = root.join("state");
    fs::write(&file, "not a folder").unwrap();
    let out = stash_command()
        .args(["daemon", "start"])
        .env("STASH_DATA_ROOT", &file)
        .env("STASH_CONTROL_ROOT", root.join("control"))
        .output()
        .expect("run stash daemon start");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(
        text.contains("is not a directory") && text.contains(&file.display().to_string()),
        "{text}"
    );
}
