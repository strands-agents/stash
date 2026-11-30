# Guide to the AgentCore Runtime examples

This page compares the standalone Runtime examples and the AWS resources they
expect. For detailed session paths, storage behavior, configuration
differences, and source authentication, read the
[Runtime examples overview](README.md).

## Choose an example

| Example | Choose it when | Stash integration |
|---|---|---|
| [Strands SDK](strands-sdk/README.md) | Your Python application constructs and runs a Strands agent | Pass `StrandsStash` to the application-owned agent loop |
| [Claude Code harness](claude-code-harness/README.md) | A harness owns the model loop and workspace | Prepare the mount, then use `stash attach` to install steering, hooks, and `stash mcp` |

The [Strands SDK in a Box](strands-sdk-box/README.md) sample runs the Strands agent in a Box. It
uses only AgentCore Memory and managed session storage, so the rest of this page does not apply
to it. Follow its own README.

Both examples are self-contained within this repository. Each contains its
image definition, launcher, deployment, invocation, tests, and cleanup scripts.
You do not need to clone or modify a separate AWS sample.

## What the examples demonstrate

Both examples:

- install a specific Stash release in a Linux ARM64 Runtime image;
- use an existing AgentCore Memory and Gateway WebSearch target;
- mount S3 Files into Runtime;
- create and bind a Stash mount before the agent starts;
- verify Memory hydration and Gateway search;
- synchronize completed work to Memory;
- reuse a stable Runtime session ID when reconnecting;
- emit Runtime output to CloudWatch Logs and retain Stash diagnostics and
  metrics in the session's durable home;
- clean up the Runtime resources created by the sample.

The Strands example focuses on an application-owned agent loop. The Claude
example additionally demonstrates a dedicated harness workspace, session-start
and turn-end hooks, steering, and a workspace-scoped MCP server.

## Shared AWS prerequisites

Each example expects:

- an ECR repository for the Runtime image;
- VPC subnets and security groups that can reach the configured services;
- an S3 Files access point that Runtime can mount;
- an AgentCore Memory;
- an AgentCore Gateway with a WebSearch target;
- access to the selected Bedrock model.

The deployment scripts create a dedicated Runtime execution role and scope it
to the configured Memory, Gateway, ECR repository, S3 Files resources, model,
and Runtime log namespace. The optional infrastructure templates create
isolated networking and S3 Files resources for development. They do not create
Memory or Gateway resources.

The source configuration in these examples uses SigV4. The execution role is
therefore one source of credentials, not a universal Stash requirement.

## Install the sample dependencies

The Runtime images install the released Stash Linux ARM64 binary through npm:

```dockerfile
ARG STASH_VERSION
RUN npm install --global "@strands-agents/stash@${STASH_VERSION}"
```

Pin a tested release in `.env`. Do not build the Rust workspace in the agent
image.

The Strands image also installs `strands-agents` and the package that supplies
`StrandsStash`. Follow its sample README for the versions currently supported
by the example.

## Configure the examples

Each sample includes:

- `sample.env`, which lists deployment-specific values;
- `stash.toml`, which declares the Memory and Gateway sources;
- an image build script;
- a deployment script;
- an invocation or connection script;
- a cleanup script;
- an optional `infra/template.yaml` for development infrastructure.

The `${...}` values in `stash.toml` are Stash bindings, not shell expansion.
The launcher supplies them with `stash bind`. Do not put AWS credentials,
bearer tokens, or other secrets in the config, image, `.env`, or generated
deployment metadata.

On first deployment, the script writes an ignored `.sample-owner` identifier
and tags or describes the Runtime resources with it. Later deploy and cleanup
runs refuse to modify a same-named Runtime, endpoint, or IAM role owned by a
different checkout. The script also verifies that the active AWS account and
Region match the configured image and source resources before creating IAM
resources.

## Adapt the examples

Authentication belongs to each source. A source with
`auth = { sigv4 = {} }` uses the Runtime credential chain, normally the
execution role. A SigV4 source can also select a profile from
`AWS_CONFIG_FILE`.

For a third-party endpoint, application code can refresh a bearer token in a
file:

```toml
[sources.provider]
kind = "mcp"
url = "https://api.example.com/mcp"
auth = { bearer = { file = "/tmp/stash-auth/${sessionId}/provider-token" } }
```

Write the token with mode `0600` in an owner-only directory. Stash reads it for
every request, so rotation needs no restart. Keep token and header files under
session-local `/tmp`, not durable storage. See
[Secret values](../../docs/user/configuration.md#secret-values).

The Runtime session ID always selects the Stash home and mount. It becomes a
config value only when the config declares `${sessionId}`:

```toml
headers = { X-Agent-Session = "${sessionId}" }
```

`stash create --session-id "$RUNTIME_SESSION_ID"` supplies that value. Other
variables require `stash bind`, and a config holds at most ten variables. The
same `create` is idempotent; a conflicting session ID is rejected.

`stash daemon stop` keeps durable state. `stash delete NAME --yes` keeps mount
data; add `--remove-data` to remove it. Set `DO_NOT_TRACK=1` before `create` to
disable usage analytics.

Use opaque session and actor IDs. Keep secrets out of configs, images, and
`.env` files. Scope each source permission to the resources the agent needs.

## Verify an example

After deployment, verify the outcomes described by the selected sample:

1. The Runtime becomes ready.
2. `stash status <mount>` reports a ready mount and healthy sources.
3. `_sources/` describes the configured Memory and Gateway sources.
4. Memory hydration or semantic search returns expected context.
5. WebSearch reaches Gateway through Stash.
6. A completed turn is accepted by AgentCore Memory.
7. Reconnecting with the same Runtime session ID reuses that session's
   workspace and Stash state.

`CreateEvent` confirms event acceptance; long-term Memory extraction can be
asynchronous. Verify extracted records separately before treating hydration as
failed.

## Observe and clean up

Runtime sends process stdout and stderr to CloudWatch Logs. The sample READMEs
identify the Stash log and metrics paths used for deeper inspection.

Run the sample cleanup script before deleting shared infrastructure. It removes
the Runtime resources and dedicated execution role created by that sample. It
does not delete the ECR repository, Memory, Gateway, S3 Files data, or optional
infrastructure stack unless the sample guide explicitly says so.

These examples create billable AWS resources. Review IAM, networking,
observability, retention, and cleanup before production use.

## Security and privacy

- No AWS access keys are copied into the image.
- Use opaque, non-PII Runtime session IDs and Memory actor IDs; they can appear
  in durable paths and operational logs.
- Keep `.env`, `.image-uri`, generated Runtime metadata, and any token files
  out of source control.
- Narrow model and source permissions to the resources approved for your
  deployment.
- Treat the sample's session path layout as organization, not isolation. Use
  storage and source-level controls when sessions require access boundaries.
