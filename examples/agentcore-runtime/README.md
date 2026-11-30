# Stash on Amazon Bedrock AgentCore Runtime

These examples show three ways to add Stash to an agent on Amazon Bedrock
AgentCore Runtime. Start with the shorter
[deployment guide](../../docs/user/integrations/agentcore-runtime.md).

## Choose an integration

| Model | Use it when | Sample |
|---|---|---|
| In-process SDK | Your application constructs the agent | [Strands SDK](strands-sdk/README.md) |
| Agent harness | A harness such as Claude Code owns the model loop | [Claude Code harness](claude-code-harness/README.md) |
| SDK in a Box | The agent must reach Stash and AWS only through a policy | [Strands SDK in a Box](strands-sdk-box/README.md) |

The Strands sample passes `StrandsStash` to an application-owned agent. The
Claude sample uses `stash attach` to configure a harness workspace. The Box
sample runs the Strands agent in a Box, and a trusted handler serves the mount.

## Start here

1. Read [Deploy on AgentCore Runtime](../../docs/user/integrations/agentcore-runtime.md)
   for the minimal configuration and deployment path.
2. Choose the SDK or harness sample above.
3. Follow that sample's quick start.
4. Use the [examples guide](GUIDE.md) to compare the samples, their shared AWS
   prerequisites, verification steps, and cleanup responsibilities.

You provide the sources that Stash connects to, including the AgentCore Memory
and Gateway WebSearch target used by the Strands SDK and Claude samples. Those
samples can use
existing networking and S3 Files resources, or optionally create isolated
networking and S3 Files infrastructure for a development deployment. The
optional infrastructure does not create Memory, Gateway, or other Stash
sources.

## Runtime storage and session behavior

Set `STASH_STORAGE_PREFIX` to a directory that Runtime has already mounted as
writable, durable session storage. Stash does not provision or mount that
storage. Container files and `/tmp` are ephemeral, so Stash does not use them
as a fallback for its durable home.

### Supported storage

Stash needs a writable filesystem that supports directories, locks, temporary
files, in-place updates, and renames. AgentCore Runtime documents its managed
and bring-your-own options under
[file system configurations](https://docs.aws.amazon.com/bedrock-agentcore/latest/devguide/runtime-filesystem-configurations.html).

| Runtime storage mode | Stash support | Guidance |
|---|---|---|
| [Managed session storage (Preview)](https://docs.aws.amazon.com/bedrock-agentcore/latest/devguide/runtime-filesystem-configurations.html) | Supported | Set `STASH_STORAGE_PREFIX` below its mount path. Data expires after 14 idle days and resets when the Runtime version changes. |
| [Capacity provider volume](https://docs.aws.amazon.com/bedrock-agentcore/latest/devguide/runtime-filesystem-configurations.html) | Supported | Available to Instances runtimes. Set `STASH_STORAGE_PREFIX` below the mounted block-storage volume. |
| [Amazon S3 Files access point](https://docs.aws.amazon.com/bedrock-agentcore/latest/devguide/runtime-filesystem-configurations.html) | Supported | Recommended for the examples. Runtime mounts S3 Files over NFSv4.2. Use a session-scoped Stash prefix because the file system can be shared by sessions and agents. |
| [Amazon EFS access point](https://docs.aws.amazon.com/bedrock-agentcore/latest/devguide/runtime-filesystem-configurations.html) | Supported | Runtime mounts EFS over NFSv4.1 with full POSIX semantics. Use a session-scoped Stash prefix because the file system can be shared by sessions and agents. |
| [Amazon S3 bucket mount](https://docs.aws.amazon.com/bedrock-agentcore/latest/devguide/runtime-filesystem-configurations.html) | Not supported with the default mount client | Runtime implements this mode with Mountpoint for Amazon S3. It does not support the rename and in-place file operations Stash requires. Do not point `STASH_STORAGE_PREFIX` at this mount. |

Runtime V2 also lets a container
[mount its own file systems](https://docs.aws.amazon.com/bedrock-agentcore/latest/devguide/runtime-fuse-mounts.html#runtime-fuse-mounts-mountpoint).

> “Mountpoint is one FUSE client. Because the container exposes `/dev/fuse`, you can run others, such as s3fs-fuse for in-place writes over Amazon S3 or JuiceFS for full POSIX semantics over object storage with a separate metadata engine.
>
> Install the client in your image and run it the same way as Mountpoint."

To use an S3 bucket for Stash, mount it with
[`s3fs-fuse`](https://github.com/s3fs-fuse/s3fs-fuse) and point
`STASH_STORAGE_PREFIX` below that mount. See the
[`s3fs-fuse` documentation](https://github.com/s3fs-fuse/s3fs-fuse/blob/master/README.md)
for installation and mount options. A container-managed Mountpoint for Amazon
S3 mount has the same filesystem limitations as `s3BucketMount` and is not
supported.

> **Important:** `/dev/fuse` is a device, not a filesystem contract.
> Compatibility depends on the mount client. Mountpoint for Amazon S3 lacks
> operations that Stash requires, while
> [`s3fs-fuse`](https://github.com/s3fs-fuse/s3fs-fuse) provides the
> filesystem behavior Stash needs.

The [Strands SDK example](strands-sdk/README.md) uses Amazon S3 Files.

On the first `create`, Stash combines the prefix, Runtime session ID, and mount
name:

```text
$STASH_STORAGE_PREFIX/
└── sessions/
    └── <sessionId>/
        ├── .stash/                 durable Stash home
        └── mounts/
            └── <mount-name>/       context projection
```

Restarting with the same prefix and session ID finds the same configuration,
queued write-back, logs, metrics, and projected context. The path convention
organizes data. Use separate access points when sessions require storage
isolation.

The control socket, `control.lock`, `active-home.lock`, and active-home locator
remain under `/tmp` and are recreated after a restart. The locator lets later
commands find the session.

Stash detects Runtime through `AWS_EXECUTION_ENV`. On Runtime it ignores
`STASH_DATA_ROOT` and the authored `mount_point`.

### Local development and Runtime

| Behavior | Local development | AgentCore Runtime |
|---|---|---|
| Durable Stash home | `STASH_DATA_ROOT`, or `~/.stash` by default | `$STASH_STORAGE_PREFIX/sessions/<session-id>/.stash`; `STASH_DATA_ROOT` is ignored |
| Mount path | The absolute `mount_point` from the config | `$STASH_STORAGE_PREFIX/sessions/<session-id>/mounts/<mount-name>`; the authored path is ignored |
| Session ID | Optional; it can supply the `${sessionId}` binding | Required by the first `create`; it selects the durable home and mount |
| Storage prefix | Not used for local path selection | Required before `create` |
| Explicit daemon root | `stash daemon start --data-root ...` is supported | Rejected; Stash derives the home from the storage prefix and session |
| Credentials | Local AWS chain, profiles, environment variables, or files | Source-specific Runtime credentials, profiles, or files |
| Restart | Reuses the selected local home | Reuses durable state only with the same prefix and session ID |

Put deployment-specific variables in source settings, not the ignored
`mount_point`. Bind a session-specific actor or namespace when source data
must be isolated by session.

For source authentication, config bindings, lifecycle, and security guidance,
read [Adapt the examples](GUIDE.md#adapt-the-examples).
