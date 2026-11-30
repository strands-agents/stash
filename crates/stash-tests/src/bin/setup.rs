use aws_sdk_bedrockagentcore::error::DisplayErrorContext;
use std::time::Duration;

use stash_tests::infra;
use stash_tests::provision::{self, Error, Jwt, memory_id};
use stash_tests::runtime;

#[tokio::main]
async fn main() -> std::process::ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(stash_tests::filter())
        .with_writer(std::io::stderr)
        .init();

    match run().await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!("stash-tests-setup: {}", DisplayErrorContext(&*e));
            std::process::ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), Error> {
    match std::env::args().nth(1).unwrap_or_default().as_str() {
        "provision" => {
            let (id, arn) = provision::provision().await?;
            // CI appends stdout to $GITHUB_ENV, so these must stay bare lines on
            // stdout, not logger output on stderr.
            println!("STASH_TEST_MEMORY_ID={id}");
            println!("STASH_TEST_MEMORY_ARN={arn}");
        }
        "provision-runtime" => {
            let (id, arn) = provision::provision_runtime().await?;
            println!("STASH_TEST_MEMORY_ID={id}");
            println!("STASH_TEST_MEMORY_ARN={arn}");
        }
        "await-active" => provision::await_active(&memory_id()?).await?,
        "seed" => {
            let written = provision::seed(&memory_id()?).await?;
            tracing::info!("seeded {written} record(s)");
        }
        "teardown" => match provision::optional_memory_id() {
            None => tracing::info!("nothing to tear down"),
            Some(id) => {
                if provision::teardown(&id).await {
                    tracing::info!("tore down {id}");
                }
            }
        },
        "teardown-runtime" => match provision::optional_memory_id() {
            None => tracing::info!("nothing to tear down"),
            Some(id) => {
                if provision::teardown_runtime(&id).await {
                    tracing::info!("tore down {id}");
                } else {
                    return Err(format!("could not tear down Runtime test Memory {id}").into());
                }
            }
        },
        "cleanup-stale-runtime-resources" => {
            runtime::cleanup_stale_resources(Duration::from_secs(24 * 60 * 60)).await?;
        }
        "cleanup-recorded-runtime-resources" => runtime::cleanup_recorded_resources().await?,
        "provision-gateway" => {
            let memory = memory_id()?;
            let id = provision::create_gateway().await?;
            // Print the id first, so that teardown-gateway can delete a gateway
            // that the next step does not complete.
            println!("STASH_TEST_GATEWAY_ID={id}");
            let knowledge_base = provision::optional_knowledge_base_id();
            let context_graph = provision::optional_context_graph_id();
            let gateway = provision::add_targets(
                &id,
                &memory,
                knowledge_base.as_deref(),
                context_graph.as_deref(),
            )
            .await?;
            println!("STASH_TEST_GATEWAY_URL={}", gateway.url);
        }
        "ensure-infra" => {
            let context_graph = provision::optional_context_graph_id();
            let infra = infra::ensure(context_graph.as_deref()).await?;
            println!("STASH_TEST_GATEWAY_ROLE_ARN={}", infra.gateway_role_arn);
            println!("STASH_TEST_KB_ID={}", infra.knowledge_base_id);
        }
        "teardown-infra" => infra::teardown().await?,
        "teardown-gateway" => match provision::optional_gateway_id() {
            None => tracing::info!("nothing to tear down"),
            Some(id) => {
                if provision::teardown_gateway(&id).await {
                    tracing::info!("tore down {id}");
                }
            }
        },
        "provision-jwt-gateway" => {
            let jwt = Jwt::from_env().ok_or(
                "the STASH_TEST_JWT_* variables are not set; a JWT gateway needs the \
                 outputs of the TestJwtAuthStack test-infra stack",
            )?;
            let id = provision::create_jwt_gateway(&jwt).await?;
            // As for provision-gateway: the id first, so that teardown can find it.
            println!("STASH_TEST_JWT_GATEWAY_ID={id}");
            let gateway = provision::add_web_search(&id).await?;
            println!("STASH_TEST_JWT_GATEWAY_URL={}", gateway.url);
        }
        "teardown-jwt-gateway" => match provision::optional_jwt_gateway_id() {
            None => tracing::info!("nothing to tear down"),
            Some(id) => {
                if provision::teardown_gateway(&id).await {
                    tracing::info!("tore down {id}");
                }
            }
        },
        other => {
            return Err(format!(
                "usage: stash-tests-setup <provision|provision-runtime|await-active|seed|\
                 teardown|teardown-runtime|cleanup-stale-runtime-resources|provision-gateway|\
                 cleanup-recorded-runtime-resources|teardown-gateway|provision-jwt-gateway|\
                 teardown-jwt-gateway|ensure-infra|teardown-infra>; got {other:?}"
            )
            .into());
        }
    }
    Ok(())
}
