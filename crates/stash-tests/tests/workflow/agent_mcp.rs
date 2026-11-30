//! An agent uses a tool of a real remote MCP server through Stash, with each
//! way that an `mcp` source authenticates: SigV4 and a bearer token. Each test
//! runs once for each harness.
//!
//! The prompt needs the web and names no tool, so the steering has to lead the
//! agent to the tool. A real search answers differently each time, so a test
//! checks the metrics of the mount instead of the answer: the tool was called
//! and succeeded. An agent may also check what it found against a page of its
//! own, so a test does not look at the other tools that it ran.

use std::fs;

use serde_json::Value;

use stash_tests::agent::Harness;
use stash_tests::mount::{Mount, MountBuilder, Source};
use stash_tests::{provision, skip_unless_ci, test_gateway_url};

stash_tests::for_each_harness!(
    an_agent_uses_a_tool_of_a_real_remote_mcp_server_through_sigv4,
    an_agent_uses_a_tool_of_a_real_remote_mcp_server_through_a_bearer_token,
);

/// The one source of each mount.
const SOURCE: &str = "web";

/// A question whose answer changes over time, so the agent cannot take it from
/// what it already knows, and the hint to look it up. It names no source, no
/// tool, and not Stash: the steering of the mount leads the agent to the web
/// search of the source, the one way that the session has to the web.
const PROMPT: &str = "What is the latest stable release of the Rust programming language, and \
    when was it released? Check the web; don't answer from memory. Reply with the version and \
    the date.";

/// The MCP endpoint of a gateway at `url`.
fn mcp(url: &str) -> String {
    format!("{}/mcp", url.trim_end_matches('/'))
}

/// The calls of the source to `tool` in the metrics of a mount, and how many of
/// them succeeded. Each line of the file is one snapshot, whose counts are the
/// requests since the one before, so the lines add up.
fn calls_to(metrics: &str, tool: &str) -> (u64, u64) {
    let (mut calls, mut succeeded) = (0, 0);
    for line in metrics.lines() {
        let Ok(snapshot) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let points = snapshot["resourceMetrics"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|resource| resource["scopeMetrics"].as_array().into_iter().flatten())
            .flat_map(|scope| scope["metrics"].as_array().into_iter().flatten())
            .filter(|metric| metric["name"] == "stash.backend.requests")
            .flat_map(|metric| metric["sum"]["dataPoints"].as_array().into_iter().flatten());
        for point in points {
            let attribute = |key: &str| {
                point["attributes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|pair| pair["key"] == key)
                    .and_then(|pair| pair["value"]["stringValue"].as_str())
            };
            if attribute("stash.source.name") != Some(SOURCE)
                || attribute("stash.source.operation") != Some(tool)
            {
                continue;
            }
            // OTLP JSON may write a 64-bit integer as a string.
            let count = point["asInt"]
                .as_u64()
                .or_else(|| point["asInt"].as_str().and_then(|count| count.parse().ok()))
                .unwrap_or(0);
            calls += count;
            if attribute("stash.response.class") == Some("2xx") {
                succeeded += count;
            }
        }
    }
    (calls, succeeded)
}

/// Start the mount of `builder`, whose one source is `SOURCE`, attach the
/// project with the `stash` MCP server, and have a real session of `harness`
/// search the web through the source. Check that the source made a call to the
/// web-search tool that succeeded, and that no log or transcript shows `secret`.
fn search_the_web_through(harness: Harness, builder: MountBuilder, secret: Option<&str>) {
    let tool = provision::WEB_SEARCH
        .exposed_tool()
        .expect("a web-search tool");
    let mut mount = builder.harness(harness).start();
    let page = mount.mount_point().join(format!("_sources/{SOURCE}.md"));
    mount.await_ready(&page, |file| file.is_file());
    let text = fs::read_to_string(&page).unwrap_or_default();
    assert!(
        !text.contains("Status: failed"),
        "the source did not start\n{text}\n--- mount log ---\n{}",
        mount.log()
    );
    mount.attach(&[]);

    let session = harness.session(&mount, PROMPT);

    // The last snapshot of the metrics is written when the daemon stops.
    mount.stop_daemon();
    let metrics =
        fs::read_to_string(mount.mount_dir().join("metrics/metrics.jsonl")).unwrap_or_default();
    let (calls, succeeded) = calls_to(&metrics, &tool);
    let report = format!(
        "--- calls to {tool}: {calls}, succeeded: {succeeded} ---\n\
         --- tools the agent ran ---\n{:#?}\n\
         --- agent transcript (exit {}) ---\n{}\n--- mount log ---\n{}",
        session
            .tools
            .iter()
            .map(|tool| format!("{}: {}", tool.name, tool.target()))
            .collect::<Vec<_>>(),
        session.code,
        session.transcript,
        mount.log(),
    );
    assert_eq!(
        session.code, 0,
        "the agent did not finish cleanly\n{report}"
    );
    assert!(
        succeeded > 0,
        "the source made no successful call to {tool}\n{report}"
    );
    if let Some(secret) = secret {
        assert!(
            !mount.log().contains(secret) && !session.transcript.contains(secret),
            "no log or transcript shows the bearer token"
        );
    }
}

fn an_agent_uses_a_tool_of_a_real_remote_mcp_server_through_sigv4(harness: Harness) {
    stash_tests::init_logging();
    if !harness.ready() {
        return;
    }
    let Some(url) = test_gateway_url() else {
        skip_unless_ci("STASH_TEST_GATEWAY_URL");
        return;
    };
    search_the_web_through(
        harness,
        Mount::builder().source(Source::mcp(SOURCE, &mcp(&url)).signed()),
        None,
    );
}

fn an_agent_uses_a_tool_of_a_real_remote_mcp_server_through_a_bearer_token(harness: Harness) {
    stash_tests::init_logging();
    if !harness.ready() {
        return;
    }
    let url = std::env::var("STASH_TEST_JWT_GATEWAY_URL")
        .ok()
        .filter(|url| !url.is_empty());
    let (Some(url), Some(jwt)) = (url, provision::Jwt::from_env()) else {
        skip_unless_ci("STASH_TEST_JWT_GATEWAY_URL and STASH_TEST_JWT_*");
        return;
    };
    let token = tokio::runtime::Runtime::new()
        .expect("a runtime")
        .block_on(jwt.token())
        .unwrap_or_else(|e| panic!("get an access token: {e}"));
    search_the_web_through(
        harness,
        Mount::builder()
            // `Source::bearer` sends the token that the daemon holds.
            .bearer_token(&token)
            .source(Source::mcp(SOURCE, &mcp(&url)).bearer()),
        Some(&token),
    );
}
