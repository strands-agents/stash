# Complete guide: Strands SDK with Stash on AgentCore Runtime

This standalone sample deploys a Python Strands agent and Stash together on
Amazon Bedrock AgentCore Runtime V2. The agent uses `StrandsStash` as its
Strands memory manager, reads hydrated and searched context through Stash MCP,
and writes completed turns back to AgentCore Memory.

## What this demonstrates

- installing released Stash and Strands packages in a Linux ARM64 image;
- preparing one session-scoped Stash home and mount from the Runtime session ID;
- hydrating AgentCore Memory before the first turn;
- searching Memory and Gateway WebSearch through `stash mcp`;
- letting the Strands file editor open files named by search results;
- persisting Strands turns and tool activity through the memory manager;
- reusing durable context when the same Runtime session is invoked again.

When deployed, the sample uses the same VPC, S3 Files, IAM, image, and Runtime
deployment shape as the Claude harness sample. The difference is ownership of
the model loop: this application constructs the Strands `Agent` and passes
`StrandsStash` as its `memory_manager`.

## Request flow

```text
invoke.py
  │ Runtime session ID + prompt
  ▼
AgentCore Runtime V2
  ├─ app.py
  │   ├─ runtime_stash.prepare(session ID)
  │   │   ├─ render the resolved Runtime mount path
  │   │   ├─ stash create --session-id
  │   │   ├─ stash bind
  │   │   └─ wait for ready
  │   └─ Agent(memory_manager=StrandsStash(...))
  │       ├─ session context and hydrated files
  │       ├─ stash mcp search and source tools
  │       └─ trajectory write-back
  └─ /mnt/s3files/stash/sessions/<session-id>/
      ├─ .stash/
      └─ mounts/research/
```

The launcher follows the
[Runtime mount path contract](../../../docs/user/integrations/agentcore-runtime.md#application-owned-strands-agent).
It renders `stash.template.toml`, then replaces the expected path with the
authoritative `mount_point` reported by `stash status` before constructing
`StrandsStash`.

## Prerequisites

- AWS CLI, Docker Buildx, and Python 3.11 or later;
- a VPC and S3 Files access point, or the optional `infra/` stack;
- an AgentCore Memory;
- an AgentCore Gateway with a WebSearch target;
- access to the configured Bedrock model;
- released versions of `@strands-agents/stash`, `strands-agents`, and the
  `strands-stash-memory-manager` package.

The last package is the planned distribution of `StrandsStash`. This sample is
a preview until compatible `@strands-agents/stash` and
`strands-stash-memory-manager` releases are available from public package
indexes. When Strands vends the manager directly, remove that package and
import it from the Strands SDK instead.

## Configure

```sh
python3 -m venv .venv
source .venv/bin/activate
pip install -r requirements.txt
cp sample.env .env
```

Fill every `REPLACE_ME` value. All resources must use one account and Region.
Use `./infra/deploy.sh us-west-2` if you need dedicated sample networking and
S3 Files resources; it fills those values in `.env`.

`S3_FILES_ACCESS_POINT_ARN` must include both resources:

```text
arn:aws:s3files:<region>:<account>:file-system/fs-<id>/access-point/fsap-<id>
```

The Runtime execution role created by `deploy.py` can pull the image, emit
logs, invoke the model and Gateway, read and write the configured Memory, and
mount the configured S3 Files access point. The sample's Stash sources use
SigV4 and therefore use this role. No developer credentials are copied into
the image.

Third-party sources can use a file-backed bearer token supplied by the Strands
application or trusted startup code. See
[Source authentication](../README.md#source-authentication).

## Build and deploy

```sh
./build-and-push.sh
python deploy.py
```

The image installs pinned package versions. It does not build Stash or the
Strands integration from this repository.

## Prepare Memory

The sample prefetches `/actor/<actor>/facts/*`. To see hydrated content on the
first run, use a Memory that already has a record in that namespace. If you
seed Memory with `CreateEvent`, wait for the configured long-term memory
strategy to extract a record before expecting hydration or semantic search to
return it. Event acceptance and record extraction are separate steps.

## Invoke and verify

```sh
python invoke.py \
  --session 00000000-0000-4000-8000-000000000123 \
  "Use prior context and current web results to summarize recent AgentCore changes."
```

The sample accepts Runtime session IDs of 33-100 ASCII letters, digits,
underscores, or hyphens. Invoke the same session again to verify reuse by the
active Runtime process:

```sh
python invoke.py \
  --session 00000000-0000-4000-8000-000000000123 \
  "What did we establish in the previous turn?"
```

To verify recovery from durable storage rather than reuse by the active
process, record the exact path and content of a materialized Gateway result
that is not represented in Memory. Stop the Runtime session, then invoke the
same session ID again:

```sh
python stop-session.py 00000000-0000-4000-8000-000000000123
python invoke.py \
  --session 00000000-0000-4000-8000-000000000123 \
  "Open the existing file at <recorded-path> without running a new search."
```

`invoke.py` retries retryable session-transition conflicts for up to two
minutes. The unchanged file proves S3 Files recovery; recalling the prior
conversation alone does not, because Memory hydration could supply it.

Verify:

1. Runtime logs show the `research` mount becoming ready.
2. The agent receives `_sources/` and hydrated Memory context.
3. Search calls use Stash MCP and return files beneath the Runtime mount.
4. The file editor can open those files.
5. AgentCore Memory receives the completed Strands event; long-term record
   extraction may occur asynchronously.
6. The second invocation reuses the active session home.
7. The post-stop invocation starts a new process and opens the existing
   S3-backed file without rerunning its source search.

Useful diagnostics:

```text
stash status research
state: ready
```

Runtime process logs appear under the AgentCore Runtime CloudWatch log group.
If `stash status research` is degraded, inspect the source-level diagnostic
before debugging the agent prompt.

## Local development

The existing
[AgentCore dev example](../../../integrations/strands-memory-store/examples/agentcore/README.md)
is the shorter local loop. It uses a local `STASH_DATA_ROOT` and authored
`mount_point`. This sample instead exercises Runtime session-path resolution,
SigV4 source credentials from the execution role, and S3 Files.

The local loop validates agent behavior and the manager contract. It does not
emulate Runtime session IDs, execution-role credential delivery, or the S3
Files mount; use the deployed sample for those checks.

## Cleanup

```sh
python cleanup.py
```

This deletes the Runtime endpoint, Runtime, and sample execution role. It
keeps ECR, Memory, Gateway, VPC, and S3 Files so they are not removed
accidentally. Delete the optional infrastructure stack separately when it is
dedicated to this sample.

```sh
aws cloudformation delete-stack \
  --stack-name stash-strands-runtime-infra \
  --region us-west-2
```

The dedicated bucket is versioned and intentionally not deleted by
`cleanup.py`. Empty and delete it only when you have confirmed that no other
sample or CI flow uses it.
