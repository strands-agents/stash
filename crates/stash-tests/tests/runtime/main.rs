use stash_tests::runtime::{
    DisposableRuntime, EXPECTED_ACCOUNT_ENV, Exercise, Foundation, IMAGE_ENV, Scenario,
    required_env,
};
use stash_tests::{events, init_logging, marker, memory_id, skip_unless_ci, test_memory_arn};

const ACTOR: &str = "stash-runtime-e2e";

macro_rules! progress {
    ($($arg:tt)*) => {
        tracing::info!(target: "stash_tests::runtime", $($arg)*)
    };
}

struct S3FilesMarkers<'a> {
    ingest: &'a str,
    langgraph_sdk: &'a str,
    strands_sdk: &'a str,
    transcript: &'a str,
}

#[tokio::test]
async fn s3_files_runtime_is_session_scoped_and_recovers_after_stop() {
    init_logging();
    progress!(
        "starting S3 Files read/write scenario: lifecycle, isolation, delete/recreate, and recovery"
    );
    let Some(memory_arn) = test_memory_arn() else {
        return;
    };
    for variable in [EXPECTED_ACCOUNT_ENV, IMAGE_ENV] {
        if required_env(variable).is_err() {
            skip_unless_ci(variable);
            return;
        }
    }

    let sdk = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .load()
        .await;
    let foundation = Foundation::load(&sdk)
        .await
        .expect("load the Runtime test-foundation contract");
    let runtime =
        DisposableRuntime::create(&sdk, &foundation, Scenario::S3FilesReadWrite, &memory_arn)
            .await
            .expect("create the disposable S3 Files Runtime");
    let first_session = format!("stash-runtime-s3-a-{}", marker());
    let second_session = format!("stash-runtime-s3-b-{}", marker());
    let conflicting_session = format!("stash-runtime-conflict-{}", marker());
    let ingest_marker = marker();
    let langgraph_sdk_marker = marker();
    let strands_sdk_marker = marker();
    let transcript_marker = marker();
    let markers = S3FilesMarkers {
        ingest: &ingest_marker,
        langgraph_sdk: &langgraph_sdk_marker,
        strands_sdk: &strands_sdk_marker,
        transcript: &transcript_marker,
    };

    let result = exercise_s3_files(
        &runtime,
        &first_session,
        &second_session,
        &conflicting_session,
        &memory_arn,
        &markers,
    )
    .await;
    progress!("S3 Files read/write checks finished; cleaning up Runtime resources");
    let cleanup = runtime.delete().await;
    finish(
        result,
        cleanup,
        "exercise the S3 Files Runtime",
        "delete the disposable S3 Files Runtime",
    );
}

#[tokio::test]
async fn runtime_without_storage_prefix_reports_required_configuration() {
    init_logging();
    progress!("starting missing storage-prefix configuration scenario");
    let Some(memory_arn) = test_memory_arn() else {
        return;
    };
    for variable in [EXPECTED_ACCOUNT_ENV, IMAGE_ENV] {
        if required_env(variable).is_err() {
            skip_unless_ci(variable);
            return;
        }
    }

    let sdk = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .load()
        .await;
    let foundation = Foundation::load(&sdk)
        .await
        .expect("load the Runtime test-foundation contract");
    let runtime = DisposableRuntime::create(
        &sdk,
        &foundation,
        Scenario::MissingStoragePrefix,
        &memory_arn,
    )
    .await
    .expect("create the disposable Runtime without a storage prefix");
    let session_id = format!("stash-runtime-missing-storage-prefix-{}", marker());
    tracing::info!("invoking Runtime session without a storage prefix: {session_id}");
    let result = runtime
        .invoke(
            "verify the missing storage-prefix error",
            &session_id,
            serde_json::json!({"storage_probe": true}),
        )
        .await;
    progress!("missing storage-prefix probe finished; cleaning up Runtime resources");
    let cleanup = runtime.delete().await;
    let result = result.expect("invoke the Runtime without a storage prefix");
    cleanup.expect("delete the disposable Runtime without a storage prefix");

    assert_ne!(result.create.code, 0, "create unexpectedly succeeded");
    assert!(
        result
            .create
            .output
            .contains("STASH_STORAGE_PREFIX is required"),
        "missing storage prefix did not produce the required error:\n{}",
        result.create.output
    );
}

#[tokio::test]
async fn s3fs_fuse_runtime_uses_session_scoped_storage() {
    run_scenario(Scenario::S3FsFuse, true).await;
}

#[tokio::test]
async fn s3_files_read_only_reports_an_actionable_stash_error() {
    init_logging();
    progress!("starting S3 Files read-only failure-reporting scenario");
    let Some(memory_arn) = test_memory_arn() else {
        return;
    };
    for variable in [EXPECTED_ACCOUNT_ENV, IMAGE_ENV] {
        if required_env(variable).is_err() {
            skip_unless_ci(variable);
            return;
        }
    }

    let sdk = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .load()
        .await;
    let foundation = Foundation::load(&sdk)
        .await
        .expect("load the Runtime test-foundation contract");
    let runtime =
        DisposableRuntime::create(&sdk, &foundation, Scenario::S3FilesReadOnly, &memory_arn)
            .await
            .expect("create the disposable read-only Runtime");
    let session_id = format!("stash-runtime-read-only-{}", marker());
    tracing::info!("invoking read-only Runtime session {session_id}");
    let result = runtime
        .invoke(
            "verify the read-only S3 Files error",
            &session_id,
            serde_json::json!({"read_only_probe": true}),
        )
        .await;
    progress!("S3 Files read-only probe finished; cleaning up Runtime resources");
    let cleanup = runtime.delete().await;
    let result = result.expect("invoke the read-only Runtime");
    cleanup.expect("delete the disposable read-only Runtime");

    if result.create.code == 0 {
        panic!(
            "Stash unexpectedly created writable state on the read-only storage mount: {}",
            result.create.output
        );
    }
    let output = [
        &result.create,
        &result.bind,
        &result.bind_again,
        &result.status,
        &result.search,
    ]
    .iter()
    .map(|command| command.output.to_ascii_lowercase())
    .collect::<Vec<_>>()
    .join("\n");
    assert!(
        [
            "read-only",
            "permission denied",
            "access denied",
            "operation not permitted"
        ]
        .iter()
        .any(|message| output.contains(message)),
        "read-only storage failure was not actionable:\n{output}"
    );
}

async fn run_scenario(scenario: Scenario, durable_marker_survives_stop: bool) {
    init_logging();
    progress!("starting {scenario:?} Runtime lifecycle scenario");
    let Some(memory_arn) = test_memory_arn() else {
        return;
    };
    for variable in [EXPECTED_ACCOUNT_ENV, IMAGE_ENV] {
        if required_env(variable).is_err() {
            skip_unless_ci(variable);
            return;
        }
    }

    let sdk = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .load()
        .await;
    let foundation = Foundation::load(&sdk)
        .await
        .expect("load the Runtime test-foundation contract");
    let runtime = DisposableRuntime::create(&sdk, &foundation, scenario, &memory_arn)
        .await
        .expect("create the disposable Runtime");
    let session_id = format!("stash-runtime-e2e-{}", marker());
    progress!("invoking {scenario:?} Runtime session {session_id}");

    let result = exercise(
        &runtime,
        &session_id,
        &memory_arn,
        durable_marker_survives_stop,
    )
    .await;
    progress!("{scenario:?} lifecycle checks finished; cleaning up Runtime resources");
    let cleanup = runtime.delete().await;
    let storage_cleanup = if scenario == Scenario::S3FsFuse {
        foundation.cleanup_s3fs_session(&sdk, &session_id).await
    } else {
        Ok(())
    };
    result.expect("exercise the Runtime");
    cleanup.expect("delete the disposable Runtime");
    storage_cleanup.expect("delete the disposable s3fs session prefix");
}

async fn exercise(
    runtime: &DisposableRuntime,
    session_id: &str,
    memory_arn: &str,
    durable_marker_survives_stop: bool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let write_back_marker = marker();
    progress!("initial invocation: create, bind, hydrate, CLI search, and Memory write-back");
    let first = runtime
        .invoke(
            "create/bind the mount, hydrate it, run CLI search, and enqueue Memory write-back",
            session_id,
            serde_json::json!({"write_back_marker": write_back_marker}),
        )
        .await?;
    assert_healthy(&first)?;
    progress!(
        "initial mount is ready; CLI search found the seeded fixture; projection contains {} files",
        first.files.len()
    );
    progress!("initial mount status:\n{}", first.status.output);
    if first.durable_marker_before || first.local_marker_before {
        return Err("a new Runtime session unexpectedly found an earlier marker".into());
    }
    progress!("waiting for the Runtime write-back marker to reach AgentCore Memory");
    let seen =
        events::await_event_containing(memory_id(memory_arn), ACTOR, &write_back_marker).await?;
    if !seen.iter().any(|line| line.contains(&write_back_marker)) {
        return Err(format!("write-back marker did not reach Memory: {seen:#?}").into());
    }
    progress!(
        "Memory write-back verified: marker observed in {} returned event lines",
        seen.len()
    );

    progress!("stopping the Runtime session, then verifying durable recovery");
    runtime.stop_session(session_id).await?;
    let recovered = runtime
        .invoke(
            "recover the mount after StopRuntimeSession",
            session_id,
            serde_json::json!({}),
        )
        .await?;
    assert_healthy(&recovered)?;
    if recovered.durable_marker_before != durable_marker_survives_stop {
        return Err(format!(
            "durable marker after StopRuntimeSession was {}, expected {}",
            recovered.durable_marker_before, durable_marker_survives_stop
        )
        .into());
    }
    if recovered.local_marker_before {
        return Err("ephemeral /tmp survived StopRuntimeSession unexpectedly".into());
    }
    progress!(
        "Runtime recovery verified: durable marker survived={}, ephemeral /tmp marker survived={}",
        recovered.durable_marker_before,
        recovered.local_marker_before
    );
    Ok(())
}

async fn exercise_s3_files(
    runtime: &DisposableRuntime,
    first_session: &str,
    second_session: &str,
    conflicting_session: &str,
    memory_arn: &str,
    markers: &S3FilesMarkers<'_>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    progress!(
        "S3 Files step 1/5: primary/secondary hydration and CLI search, MCP stdio, Runtime-header and JWT-file forwarding, hooks, and delete/recreate"
    );
    let first = runtime
        .invoke(
            "run hydration, CLI and MCP search, hook capture, and secondary mount delete/recreate",
            first_session,
            serde_json::json!({
                "canonical_s3": true,
                "conflicting_session_id": conflicting_session,
                "log_rollover_probe": true,
                "langgraph_sdk_marker": markers.langgraph_sdk,
                "strands_sdk_marker": markers.strands_sdk,
                "transcript_marker": markers.transcript,
                "write_back_marker": markers.ingest,
            }),
        )
        .await
        .map_err(|error| format!("invoke the first S3 Files session: {error:?}"))?;
    assert_healthy(&first)?;
    if first.durable_marker_before || first.local_marker_before {
        return Err("the first Runtime session unexpectedly found an earlier marker".into());
    }
    progress!(
        "primary mount ready: CLI search found the fixture and {} projected files are visible",
        first.files.len()
    );
    progress!("primary mount status:\n{}", first.status.output);

    for name in [
        "secondary_create",
        "secondary_bind",
        "secondary_status",
        "secondary_search",
        "mcp_stdio",
        "langgraph_sdk",
        "strands_sdk",
        "credential_file_rotation",
        "jwt_gateway_status",
        "attach",
        "turn_end",
        "secondary_delete",
        "primary_status_after_secondary_delete",
        "secondary_recreate",
        "secondary_rebind",
        "secondary_status_after_recreate",
        "secondary_search_after_recreate",
        "daemon_log_rollover",
        "search_log_rollover",
        "retention_daemon_stop",
        "retention_runtime_create",
        "retention_status",
        "retention_search",
        "metrics_retention",
    ] {
        assert_command_succeeded(&first, name)?;
    }
    for (fact_name, description) in [
        (
            "daemon_log_rotated",
            "daemon logs retained fourteen daily files",
        ),
        (
            "search_log_rotated",
            "search logs retained fourteen daily files and recorded the query",
        ),
        (
            "expired_metrics_removed",
            "the canonical metrics file removed its expired snapshot",
        ),
        (
            "recent_metrics_retained",
            "the canonical metrics file retained its recent snapshot",
        ),
        (
            "metrics_remain_canonical",
            "metrics remained in one canonical JSON-lines file",
        ),
    ] {
        if !fact(&first, fact_name)? {
            return Err(format!("Runtime observability check failed: {description}").into());
        }
        progress!("Runtime observability verified: {description}");
    }
    progress!(
        "secondary mount lifecycle verified: create, bind, search, delete --remove-data, recreate, and search"
    );
    for name in [
        "mcp_initialized",
        "mcp_lists_search",
        "mcp_search_found_fixture",
    ] {
        if !fact(&first, name)? {
            return Err(format!(
                "`stash mcp` Runtime check {name:?} failed:\n{}",
                command(&first, "mcp_stdio")?.output
            )
            .into());
        }
    }
    progress!(
        "MCP stdio verified: initialized Stash, listed the search tool, and returned the seeded fixture"
    );
    for (fact_name, description) in [
        (
            "langgraph_context_loaded",
            "the middleware added fresh Stash session context to the model request",
        ),
        (
            "langgraph_context_uses_virtual_mount",
            "the middleware described projected files through the agent-visible /context route",
        ),
        (
            "langgraph_context_hides_physical_mount",
            "the middleware kept the Runtime session's physical mount path out of steering",
        ),
        (
            "langgraph_filesystem_read",
            "the standard filesystem tool read projected Memory context",
        ),
        (
            "langgraph_search_found_fixture",
            "the native search tool returned the seeded Memory fixture",
        ),
        (
            "langgraph_mcp_tools_listed",
            "the integration discovered the configured MCP source tool",
        ),
        (
            "langgraph_mcp_tool_invoked",
            "the integration invoked MCP with the session's forwarded credentials",
        ),
        (
            "langgraph_web_search_completed",
            "the native search tool queried the authenticated WebSearch source",
        ),
        (
            "langgraph_note_saved",
            "the native note tool saved session knowledge",
        ),
        (
            "langgraph_turn_completed",
            "both LangGraph turns completed and reached Stash ingest",
        ),
        (
            "langgraph_checkpoint_restored",
            "the second invocation restored the first turn from the checkpointer",
        ),
    ] {
        if !fact(&first, fact_name)? {
            return Err(format!(
                "LangGraph Runtime check failed: {description}\n{}",
                command(&first, "langgraph_sdk")?.output
            )
            .into());
        }
        progress!("LangGraph integration verified: {description}");
    }
    for (fact_name, description) in [
        (
            "strands_context_loaded",
            "the manager added Stash session context to the agent prompt",
        ),
        (
            "strands_mcp_search_registered",
            "the manager registered the real Stash MCP search tool",
        ),
        (
            "strands_mcp_search_invoked",
            "a direct Strands tool call searched Stash MCP and returned the seeded fixture",
        ),
        (
            "strands_search_found_fixture",
            "the manager searched the served mount and read the seeded fixture",
        ),
        (
            "strands_save_note_registered",
            "the extraction-enabled mount registered the Stash note-taking tool",
        ),
        (
            "strands_note_saved",
            "a direct Strands tool call saved a note in the active Runtime session",
        ),
        (
            "strands_turn_completed",
            "the Strands agent completed and flushed a turn through the ingest hook",
        ),
    ] {
        if !fact(&first, fact_name)? {
            return Err(format!(
                "Strands SDK Runtime check failed: {description}\n{}",
                command(&first, "strands_sdk")?.output
            )
            .into());
        }
        progress!("Strands SDK integration verified: {description}");
    }
    progress!(
        "Runtime credential-file probe:\n{}",
        command(&first, "credential_file_rotation")?.output
    );
    for (fact_name, command_name, description) in [
        (
            "credential_files_reloaded_without_restart",
            "credential_file_rotation",
            "file-backed header and bearer credentials handled A, A, B, B without a daemon restart",
        ),
        (
            "jwt_gateway_authenticated_with_file",
            "jwt_gateway_status",
            "Cognito bearer token reached the JWT Gateway through a /tmp file",
        ),
    ] {
        if !fact(&first, fact_name)? {
            return Err(format!(
                "Runtime downstream-auth check failed: {description}\n{}",
                command(&first, command_name)?.output
            )
            .into());
        }
        progress!("Runtime downstream-auth verified: {description}");
    }
    let conflicting = command(&first, "conflicting_session_create")?;
    if conflicting.code == 0 || !conflicting.output.contains("another data root") {
        return Err(format!(
            "an active process did not reject a conflicting Runtime session:\n{}",
            conflicting.output
        )
        .into());
    }
    if fact(&first, "conflicting_session_root_exists")? {
        return Err("the rejected Runtime session created durable state".into());
    }
    if !fact(&first, "attach_installed_turn_end_hook")?
        || !fact(&first, "attach_installed_steering")?
    {
        return Err(format!(
            "attach did not install the Claude integration: {:#?}",
            first.facts
        )
        .into());
    }
    progress!("Claude integration verified: attach installed steering and the turn-end hook");
    let deleted_status = command(&first, "secondary_status_after_delete")?;
    if deleted_status.code != 1 || !deleted_status.output.contains("does not exist") {
        return Err(format!(
            "the deleted secondary mount did not report that it does not exist:\n{}",
            deleted_status.output
        )
        .into());
    }
    if fact(&first, "secondary_projection_after_delete")? {
        return Err("delete --remove-data left the secondary projection behind".into());
    }
    for name in ["secondary_search", "secondary_search_after_recreate"] {
        let search = command(&first, name)?;
        if !search.output.contains("tessik") {
            return Err(format!(
                "{name} did not find the seeded S3 fixture:\n{}",
                search.output
            )
            .into());
        }
    }
    if !first.file_sets.get("secondary").is_some_and(|paths| {
        paths
            .iter()
            .any(|path| path.contains("the-spare-lamp") || path.contains("locker-tessik"))
    }) {
        return Err(format!(
            "the recreated secondary mount has no hydrated fixture: {:#?}",
            first.file_sets
        )
        .into());
    }

    progress!("S3 Files step 2/5: waiting for ingest and transcript events in Memory");
    for (source, expected) in [
        ("explicit ingest hook", markers.ingest),
        ("LangGraph middleware", markers.langgraph_sdk),
        ("Strands SDK memory manager", markers.strands_sdk),
        ("Claude transcript hook", markers.transcript),
    ] {
        let seen = events::await_event_containing(memory_id(memory_arn), ACTOR, expected)
            .await
            .map_err(|error| format!("wait for Memory event containing {expected}: {error:?}"))?;
        if !seen.iter().any(|line| line.contains(expected)) {
            return Err(format!("write-back marker did not reach Memory: {seen:#?}").into());
        }
        progress!(
            "Memory sync verified for {source}: marker observed in {} returned event lines",
            seen.len()
        );
    }

    progress!("S3 Files step 3/5: validating isolation with a new Runtime session");
    let isolated = runtime
        .invoke(
            "start a different session and verify isolation from the first session",
            second_session,
            serde_json::json!({}),
        )
        .await
        .map_err(|error| format!("invoke the isolated S3 Files session: {error:?}"))?;
    assert_healthy(&isolated)?;
    if isolated.durable_marker_before || isolated.local_marker_before {
        return Err("a different Runtime session observed the first session's state".into());
    }
    progress!("new Runtime session is isolated: no durable or /tmp marker was inherited");
    let isolated_again = runtime
        .invoke(
            "invoke the second session again and verify its own durable state",
            second_session,
            serde_json::json!({}),
        )
        .await
        .map_err(|error| format!("reinvoke the isolated S3 Files session: {error:?}"))?;
    assert_healthy(&isolated_again)?;
    if !isolated_again.durable_marker_before {
        return Err("the second Runtime session did not recover its own durable marker".into());
    }
    progress!("repeat invocation recovered the second session's own durable marker");

    // Stop the Runtime session that owns this Stash home after its workload has
    // completed. Stopping a different Runtime session would leave this
    // session's daemon holding the durable lock.
    progress!("S3 Files step 4/5: stopping the first session that owns the primary mount");
    runtime
        .stop_session(first_session)
        .await
        .map_err(|error| format!("stop the owning S3 Files Runtime session: {error:?}"))?;

    progress!("S3 Files step 5/5: recovering durable state after StopRuntimeSession");
    let recovered = runtime
        .invoke(
            "recover the first session and verify both mounts and durable storage",
            first_session,
            serde_json::json!({
                "recovery_probe": true,
            }),
        )
        .await
        .map_err(|error| format!("invoke the S3 Files recovery session: {error:?}"))?;
    assert_healthy(&recovered)?;
    if !recovered.durable_marker_before {
        return Err("S3 Files state did not survive StopRuntimeSession".into());
    }
    if recovered.local_marker_before {
        return Err("ephemeral /tmp survived StopRuntimeSession unexpectedly".into());
    }
    assert_command_succeeded(&recovered, "secondary_status_after_recovery")?;
    progress!(
        "recovery verified: durable marker and secondary mount survived; ephemeral /tmp marker did not"
    );
    progress!("S3 Files read/write scenario checks passed");
    Ok(())
}

fn finish<T, E>(
    result: Result<T, E>,
    cleanup: Result<(), E>,
    result_context: &str,
    cleanup_context: &str,
) -> T
where
    E: std::fmt::Display,
{
    match (result, cleanup) {
        (Ok(value), Ok(())) => value,
        (Err(error), Ok(())) => panic!("{result_context}: {error}"),
        (Ok(_), Err(error)) => panic!("{cleanup_context}: {error}"),
        (Err(error), Err(cleanup_error)) => {
            panic!("{result_context}: {error}; {cleanup_context}: {cleanup_error}")
        }
    }
}

fn command<'a>(
    run: &'a Exercise,
    name: &str,
) -> Result<&'a stash_tests::runtime::CommandResult, Box<dyn std::error::Error + Send + Sync>> {
    run.commands
        .get(name)
        .ok_or_else(|| format!("Runtime response omitted command {name:?}").into())
}

fn assert_command_succeeded(
    run: &Exercise,
    name: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let result = command(run, name)?;
    if result.code != 0 {
        return Err(format!("{name} failed:\n{}", result.output).into());
    }
    Ok(())
}

fn fact(run: &Exercise, name: &str) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
    run.facts
        .get(name)
        .copied()
        .ok_or_else(|| format!("Runtime response omitted fact {name:?}").into())
}

fn assert_healthy(run: &Exercise) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if let Some(storage_mount) = &run.storage_mount
        && storage_mount.code != 0
    {
        return Err(format!("storage mount failed:\n{}", storage_mount.output).into());
    }
    for (name, command) in [
        ("create", &run.create),
        ("bind", &run.bind),
        ("bind again", &run.bind_again),
        ("status", &run.status),
        ("search", &run.search),
    ] {
        if command.code != 0 {
            return Err(format!("{name} failed:\n{}", command.output).into());
        }
    }
    if let Some(ingest) = &run.ingest
        && ingest.code != 0
    {
        return Err(format!("ingest failed:\n{}", ingest.output).into());
    }
    if !run.search.output.contains("tessik") {
        return Err(format!(
            "semantic search did not find the fixture:\n{}",
            run.search.output
        )
        .into());
    }
    if !run
        .files
        .iter()
        .any(|path| path.contains("the-spare-lamp") || path.contains("locker-tessik"))
    {
        return Err(format!(
            "the recovered projection has no search fixture: {:#?}",
            run.files
        )
        .into());
    }
    Ok(())
}
