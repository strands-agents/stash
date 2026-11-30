//! What `stash attach` records when a harness does not install, against a real
//! daemon.

mod binary;
mod common;
mod scratch;

use std::fs;
use std::io;

use common::run_local;
use scratch::Removed;

#[test]
fn an_attach_whose_kiro_install_fails_records_only_claude_and_a_retry_records_both()
-> io::Result<()> {
    let state = common::scratch_dir();
    let _removed_at_the_end = Removed(state.clone());
    let workspace = state.join("ws");
    fs::create_dir_all(workspace.join(".kiro/settings"))?;
    let kiro_mcp = workspace.join(".kiro/settings/mcp.json");
    fs::write(&kiro_mcp, "{not json")?;
    let workspace = fs::canonicalize(&workspace)?.display().to_string();
    let config = state.join("stash.toml");
    fs::write(
        &config,
        format!(
            "version = 1\nmount_point = {:?}\nharnesses = [\"claude\", \"kiro\"]\n",
            state.join("mnt").display().to_string()
        ),
    )?;
    let config = config.display().to_string();

    let (code, text) = run_local(&state, &["create", "m", "--config", &config])?;
    assert_eq!(code, 0, "create failed:\n{text}");
    let (failed, failure) = run_local(&state, &["attach", "m", &workspace])?;
    let (_, after_failure) = run_local(&state, &["status", "m"])?;
    let kiro_hooks = state.join("ws/.kiro/hooks/strands-stash.json").exists();
    fs::write(&kiro_mcp, "{}")?;
    let (retried, retry) = run_local(&state, &["attach", "m", &workspace])?;
    let (_, after_retry) = run_local(&state, &["status", "m"])?;
    let (stopped, text) = run_local(&state, &["daemon", "stop"])?;
    assert_eq!(stopped, 0, "daemon stop failed:\n{text}");

    assert_eq!(failed, 1, "{failure}");
    assert!(failure.contains("kiro"), "the error names kiro:\n{failure}");
    assert!(
        after_failure.contains(&format!("{workspace} [claude]\n")),
        "only claude is attached:\n{after_failure}"
    );
    assert!(
        !kiro_hooks,
        "the kiro hooks of the failed install were taken out"
    );
    assert_eq!(retried, 0, "{retry}");
    assert!(
        after_retry.contains(&format!("{workspace} [claude, kiro]\n")),
        "the retry attaches both:\n{after_retry}"
    );
    Ok(())
}
