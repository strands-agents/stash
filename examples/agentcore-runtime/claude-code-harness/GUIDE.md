# Complete guide: Claude Code with Stash on AgentCore Runtime

This standalone sample runs Claude Code and Stash together on Amazon Bedrock
AgentCore Runtime V2. This directory contains the image definition, application
code, configuration, and workflows used to build, deploy, connect to, and
clean up the sample.

You do not need to clone or modify another sample.

## Why use Stash with a coding agent

Claude Code can inspect a project and use tools during one session. Stash adds
durable context and external sources without modifying Claude Code:

- AgentCore Memory provides facts and prior work.
- Gateway WebSearch provides current public information.
- Stash projects source results into files that Claude can inspect.
- The Stash Model Context Protocol (MCP) server gives Claude search tools.
- Claude hooks send completed turns back to AgentCore Memory.
- S3 Files keeps each Runtime session's Stash state and workspace durable.

The sample's Memory and Gateway sources use SigV4, so Stash signs those
requests with the Runtime execution role. Stash is not bound to that role:
third-party sources can instead use a bearer token file written and refreshed
by trusted launcher or agent-application code. No credentials are baked into
the image.

## What this directory provides

- a Dockerfile and build workflow for a Linux ARM64 Runtime image;
- version-pinned installation of published Claude Code and Stash npm packages;
- an AgentCore Runtime V2 health-process implementation;
- scripts to publish the built image to Amazon Elastic Container Registry
  (ECR);
- scripts to create or update a scoped Runtime execution role and Runtime;
- a command-shell connector that reuses stable Runtime session IDs;
- launch code for session-scoped Stash storage and Claude workspaces;
- idempotent `stash create`, `stash bind`, and `stash attach` setup;
- Claude session-start, turn-end, and post-tool hook configuration;
- workspace-scoped `stash mcp` and Stash steering configuration;
- cleanup scripts for the Runtime and its execution role;
- an optional template and deployment script for dedicated VPC and S3 Files
  infrastructure.

## What you provide

- an AgentCore Memory resource;
- an AgentCore Gateway with a WebSearch target;
- access to the selected Amazon Bedrock model;
- AWS credentials that can create ECR, IAM, and AgentCore Runtime resources;
- either existing VPC and S3 Files identifiers or the optional infrastructure
  stack in this sample.

The Dockerfile installs the published Stash CLI from
`@strands-agents/stash` on npm. It does not build Stash in the Runtime image.
This harness integration uses `stash attach` and `stash mcp`; it does not
install the Strands memory-manager package.

## Architecture

```text
developer workstation
  │
  ├─ build-and-push.sh ──► ECR
  ├─ deploy.py ──────────► execution role + AgentCore Runtime V2
  └─ connect.py
       │ stable Runtime session ID
       ▼
AgentCore Runtime session
  ├─ healthcheck.py                         PID 1
  ├─ run-with-stash.sh
  │    ├─ prepare_stash.py
  │    │    ├─ stash create
  │    │    ├─ stash bind
  │    │    ├─ wait for ready
  │    │    └─ stash attach
  │    └─ run-claude.sh ─────────────────► Claude Code
  ├─ Stash daemon
  ├─ stash mcp
  ├─ /mnt/s3files/stash/sessions/<session-id>/
  │    ├─ .stash/
  │    ├─ mounts/research/
  │    └─ workspace/
  ├─ AgentCore Memory
  └─ Gateway WebSearch
```

The connector supplies the same Runtime session ID to AgentCore and Stash.
That ID selects the durable Stash home and Claude workspace.

## Before you begin

Install these tools:

- AWS CLI;
- Docker with Buildx;
- Python 3.11 or later;
- Git.

Your Docker builder must support Linux ARM64 images.

Create and activate a Python environment:

```sh
python3 -m venv .venv
source .venv/bin/activate
pip install -r requirements.txt
```

Configure AWS credentials and confirm the target account:

```sh
aws sts get-caller-identity
```

All resources in this example must use one AWS account and Region.

## 1. Prepare networking and S3 Files

Choose one option.

### Option A: use existing resources

You need:

- two private subnet IDs;
- one Runtime security group ID;
- one S3 Files access point ARN;
- mount targets for the access point's file system in the selected subnets;
- outbound access to ECR, Bedrock, AgentCore Memory, and Gateway.

Copy the sample configuration:

```sh
cp sample.env .env
```

Set these entries:

```dotenv
AWS_REGION=us-west-2
SUBNET_IDS=subnet-aaa,subnet-bbb
SECURITY_GROUP_IDS=sg-aaa
S3_FILES_ACCESS_POINT_ARN=arn:aws:s3files:us-west-2:123456789012:file-system/fs-aaa/access-point/fsap-aaa
```

The access point, subnets, Memory, Gateway, and Runtime must be in the Region
named by `AWS_REGION`.

### Option B: create dedicated sample infrastructure

The optional stack creates:

- a VPC;
- two public and two private subnets;
- a NAT gateway;
- a Runtime security group;
- an S3 bucket;
- an S3 Files file system, access point, and two mount targets;
- the S3 Files service role.

Run:

```sh
./infra/deploy.sh us-west-2
```

The script copies `sample.env` to `.env` and fills the network and S3 Files
values. It does not create Memory or Gateway.

The NAT gateway and other resources incur charges until you delete the stack.
Use existing infrastructure when your environment already provides it.

The included infrastructure template is based on the AWS
[`sample-amazon-bedrock-agentcore-coding-agents`](https://github.com/aws-samples/sample-amazon-bedrock-agentcore-coding-agents)
sample. It is pinned to upstream commit
`f5c4b533feca12e8bdcefebad797ab49c86715b6` so changes to that repository do
not alter this sample unexpectedly. The template is included here; you do not
need to clone the upstream repository.

## 2. Configure Memory, Gateway, and package versions

Create or select:

1. an AgentCore Memory;
2. an AgentCore Gateway;
3. a WebSearch target on that Gateway.

Complete `.env`:

```dotenv
RUNTIME_NAME=stash_claude_runtime
ECR_REPOSITORY=stash-claude-runtime

STASH_VERSION=RELEASED_STASH_VERSION
CLAUDE_CODE_VERSION=TESTED_CLAUDE_CODE_VERSION

MEMORY_ARN=arn:aws:bedrock-agentcore:us-west-2:123456789012:memory/MEMORY_ID
STASH_ACTOR_ID=claude-runtime

GATEWAY_ARN=arn:aws:bedrock-agentcore:us-west-2:123456789012:gateway/GATEWAY_ID
GATEWAY_URL=https://GATEWAY_ID.gateway.bedrock-agentcore.us-west-2.amazonaws.com/mcp
GATEWAY_TARGET=web-search

CLAUDE_MODEL_ID=global.anthropic.claude-sonnet-5-5
```

Pin both npm versions to values you tested. Do not use `latest` in a deployed
image.

Do not put AWS access keys, session tokens, bearer tokens, or request headers in
`.env`. Runtime supplies execution-role credentials for the sample's SigV4
sources.

## 3. Review the Stash configuration

`stash.template.toml` defines one mount named `research` with two sources:

```toml
[sources.memory]
kind = "agentcore-memory"
arn = "${memoryArn}"
auth = { sigv4 = {} }
namespaces = ["/actor/${actorId}/*"]
write.trajectory.actor = "${actorId}"

[sources.web]
kind = "gateway.web-search"
gateway_url = "${gatewayUrl}"
target = "${gatewayTarget}"
auth = { sigv4 = {} }
fetch_pages = true
```

The `${...}` entries are Stash template variables. `prepare_stash.py` supplies
them with `stash bind` after it creates the mount.

Use `auth = { sigv4 = {} }` to sign source requests with the Runtime execution
role.

Third-party sources can use a file-backed bearer token supplied by trusted
launcher code. See
[Source authentication](../README.md#source-authentication).

To see hydrated content on the first run, use a Memory that already contains a
record under `/actor/<actor>/facts/*`. `CreateEvent` acceptance and long-term
record extraction are separate steps; the configured Memory strategy may
extract records asynchronously.

## 4. Build and publish the Runtime image

Run:

```sh
./build-and-push.sh
```

The script:

1. creates the ECR repository when needed;
2. builds a Linux ARM64 image;
3. installs the pinned Claude Code and Stash npm releases;
4. pushes the image to ECR;
5. writes the immutable deployment input to `.image-uri`.

The image build downloads published packages. It does not compile Stash.

## 5. Deploy Runtime V2

Run:

```sh
python deploy.py
```

The deployer creates or updates:

- a dedicated Runtime execution role;
- one AgentCore Runtime using platform version V2;
- the S3 Files mount at `/mnt/s3files`;
- the non-secret environment used by the launcher.

It writes the accepted Runtime ARN and revision to `runtime_config.json`.

The role grants:

| Capability | Scope |
|---|---|
| Pull the image | the sample ECR repository |
| Invoke Claude | Bedrock foundation models and inference profiles |
| Read and write Memory | the configured Memory ARN |
| Invoke WebSearch | the configured Gateway ARN |
| Mount durable storage | the configured S3 Files file system and access point |
| Emit Runtime logs | the AgentCore Runtime log group namespace |

The deployer does not create endpoints. This sample uses the Runtime command
shell directly.

## 6. Connect and run Claude

Start a new Runtime session:

```sh
python connect.py
```

The connector prints the generated session ID. Reuse it later:

```sh
python connect.py --session SESSION_ID
```

Run one prompt without opening the interactive terminal:

```sh
python connect.py \
  --session SESSION_ID \
  --prompt "Search current AWS documentation and summarize the answer."
```

Run one diagnostic command:

```sh
python connect.py \
  --session SESSION_ID \
  --cmd "stash status research"
```

On each connection, the launcher runs:

```text
stash create → stash bind → wait for ready → stash attach → Claude Code
```

These operations are idempotent for the same session and binding values.

## 7. Verify the integration

Check the mount:

```sh
python connect.py --session SESSION_ID --cmd "stash status research"
```

Inspect the files that `stash attach` owns:

```sh
python connect.py --session SESSION_ID --cmd \
  'find "$STASH_AGENT_WORKSPACE" -maxdepth 3 \
    \( -name CLAUDE.md -o -name settings.local.json -o -name .mcp.json \) -print'
```

Inside Claude, verify:

1. The session-start hook describes the `research` mount.
2. `/mcp` lists a server named `stash`.
3. A question about a remembered fact searches AgentCore Memory.
4. A question about current information can search WebSearch through Gateway.
5. Search results materialize under the Stash mount.
6. Ending a turn queues the Claude transcript for Memory write-back.
7. The completed trajectory appears in AgentCore Memory.

Reconnect with the same session ID and confirm that the same Stash home and
Claude workspace remain. A new session ID resolves to a separate home path.

## How Claude receives Stash

`stash attach research <workspace>` preserves customer content and adds only
Stash-owned entries:

- `.claude/settings.local.json` receives SessionStart, Stop, and PostToolUse hooks;
- `CLAUDE.md` receives a marked steering block;
- `.mcp.json` receives a `stash` stdio server.

The SessionStart hook warms the mount and returns current guidance. Claude calls
`stash mcp` for search and source tools. The Stop hook captures completed turns
for Memory write-back.

## Storage layout

Each session receives:

```text
/mnt/s3files/stash/sessions/<session-id>/
├── .stash/               configuration, queues, logs, and metrics
├── mounts/research/      projected Memory and Gateway results
└── workspace/            Claude project and Stash harness configuration
```

Stash derives a local control directory under `/tmp` for the active Runtime
environment. The launcher does not override it. That directory contains only
process-control state; durable state remains on S3 Files.

## Observability

Runtime captures process standard output and standard error in CloudWatch Logs.
Stash also writes:

- daily daemon logs under `.stash/logs/daemon/`;
- daily search logs under the mount data;
- metrics under `.stash/mounts/research/metrics/metrics.jsonl`.

Use `stash status research` first when the mount does not become ready.

## Cleanup

Delete the Runtime and its execution role:

```sh
python cleanup.py
```

This command deliberately keeps:

- the ECR repository;
- the VPC and S3 Files infrastructure;
- Memory;
- Gateway;
- durable session data.

While connected to a session, remove the Stash mount data with:

```sh
stash delete research --yes --remove-data
```

Review the session workspace before deleting its S3 Files prefix. Never
recursively delete `/mnt/s3files` or the shared `stash/sessions` directory.

If you used the optional stack, delete the CloudFormation stack first:

```sh
aws cloudformation delete-stack \
  --stack-name stash-claude-runtime-infra \
  --region us-west-2

aws cloudformation wait stack-delete-complete \
  --stack-name stash-claude-runtime-infra \
  --region us-west-2
```

The bucket is versioned and was created outside the stack. Delete all versions
and the bucket after the stack is gone, and only after confirming that no other
sample or CI flow uses it.

## Security notes

- The Stash MCP server uses standard input and output. It opens no network
  listener.
- The Runtime execution role is scoped to the configured Memory, Gateway, ECR,
  and S3 Files resources.
- Durable S3 Files storage is not a credential store.
- The example uses Claude's permission-bypass mode to keep the terminal flow
  non-interactive. Use explicit tool permissions and approvals before
  production.
- Keep `.env`, `.image-uri`, and `runtime_config.json` out of source control.

## Troubleshooting

### The mount remains in `starting`

Run:

```sh
python connect.py --session SESSION_ID --cmd "stash status research"
```

Check all binding values in `.env`. Confirm the Runtime role can read Memory,
invoke Gateway, and mount S3 Files.

### Claude does not list the Stash MCP server

Inspect `.mcp.json` and `.claude/settings.local.json` in the session workspace. Run
the same connection again. `stash attach` repairs its entries idempotently.

### Memory works but WebSearch fails

Confirm that `GATEWAY_TARGET` is the target name, not its generated target ID.
Confirm that `GATEWAY_ARN` and `GATEWAY_URL` name the same Gateway.

### A reconnect shows a fresh mount

Reuse the session ID printed by `connect.py`. A new ID deliberately creates a
new durable prefix.

## Project structure

```text
claude-code-harness/
├── infra/
│   ├── deploy.sh
│   └── template.yaml
├── tests/
├── Dockerfile
├── build-and-push.sh
├── cleanup.py
├── connect.py
├── deploy.py
├── healthcheck.py
├── prepare_stash.py
├── run-claude.sh
├── run-with-stash.sh
├── sample.env
├── stash.template.toml
└── requirements.txt
```

## Local validation

Run:

```sh
python -m unittest discover -s tests -v
python -m py_compile \
  cleanup.py connect.py deploy.py healthcheck.py prepare_stash.py
shellcheck build-and-push.sh infra/deploy.sh run-claude.sh run-with-stash.sh
```

The unit tests do not call AWS. They verify the Stash command sequence, session
validation, standalone image, connector boundary, deployment request, and
storage configuration.
