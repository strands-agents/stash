---
name: run-tests
description: Run the Stash gates (lint, unit, and the AWS end-to-end suite) and read the results correctly, including skips that show as passes. Use to verify a change, before a PR, when asked to "run the tests", or when a gate is red. Also has a live-mount check. Not for writing tests (`develop`).
---

# Testing Stash

**Scope.** How to run each gate, and how to tell a pass from a skip, a defect
from an environment problem, and a slow gate from a stalled one. Run the gates
from the repository root through the `make` targets, which have the CI flags,
never bare `cargo`.

**Send the output of each gate except end-to-end to a log** in the `target/`
folder of the worktree, so that two `pm` workers on one host do not share a
file. Read it with `tail` and `grep`. Run each gate **once**: a second run of a
long suite gives no new information.

## Skill Invocation

`/run-tests` (lint and unit), `/run-tests e2e`, `/run-tests all` (lint, unit,
end-to-end), or `/run-tests live`.

## The tiers

| tier | command | needs | warm cost |
|---|---|---|---|
| lint | `make lint` | `cargo-machete`, `cargo-deny` | seconds |
| unit | `make test-unit` | `python3` | a minute or so |
| end-to-end | see [below](#end-to-end) | AWS credentials, a seeded test memory, `claude` on `PATH` | minutes |
| live mount (not a gate) | see [below](#live-mount) | AWS credentials, a config file from the user | a minute or so |

Run lint and unit for each change to a file that is not Markdown. A
Markdown-only change cannot change them: record that, and skip them. Run
end-to-end when the change touches the daemon, the CLI, the backends, sync,
the hooks, or the content that a mount serves, or when the user asks for all
tests. CI: `.github/workflows/ci.yml` runs `make build` (which runs `lint`)
and `make test-unit`; `.github/workflows/e2e.yml` runs `make test-e2e`.

**Before you raise or update a PR, run lint, unit, and end-to-end.** Only two
things stop the end-to-end run:

- An explicit instruction from the user in this session ("skip e2e"). A
  missing credential is not one: ask for it. Write "End-to-end not run:
  skipped at the user's request."
- A Markdown-only PR. Write "End-to-end not run: Markdown-only change."

Write the line in `## Tests` of the commit message **and** in the PR
description. Run end-to-end before `run-code-review`, so that the review sees
the result.

## AWS account and credentials

The end-to-end suite creates and deletes a real AgentCore Memory, so it runs
only in an account that the user chose. **Never choose an account or
credentials yourself**, and never reuse those of an earlier task unless the
user says so.

1. **Ask the user** for the account, how to reach it (a named `AWS_PROFILE`,
   or exported credentials), and `AWS_REGION`. It must be a test or dev
   account. If the name or role looks like production, stop and get
   confirmation.
2. **If the user has no credentials ready**, ask the user to get them with
   their own tool, and to tell you when. Do not select a tool or run a
   credential command for the user.
3. **Confirm the identity** before you provision anything, and show it:

   ```sh
   aws sts get-caller-identity --output table
   echo "region=${AWS_REGION:-<unset>}"
   ```

   If the account id is not the one that the user named, stop.
4. Give the same `AWS_PROFILE` / `AWS_REGION` to each step. The test tools use
   the default SDK credential chain.

## Lint

```sh
mkdir -p target && make lint > target/lint.log 2>&1; echo "rc=$?"; tail -n 30 target/lint.log
```

- A missing tool: `cargo install --locked cargo-machete cargo-deny`.
- If `cargo deny fetch db` fails, `make lint` continues `--offline` against
  the cached advisory database, which can be old. Fix a new advisory by
  changing the dependency. Ask the user before you add an ignore to
  `deny.toml`.
- Fix a clippy finding with the idioms in `develop`. Never use `#[allow]`.

## Unit

```sh
mkdir -p target && make test-unit > target/unit.log 2>&1; echo "rc=$?"
grep -E '^test result|FAILED|panicked' target/unit.log
```

`--no-fail-fast` is set, so one run shows all failures.

## End-to-end

Do [AWS account and credentials](#aws-account-and-credentials) first. Then:

```sh
make test-e2e-aws 2>&1 | tail -n 80
```

It provisions a memory and a gateway in the account of the shell, runs
`stash-tests` with `--no-fail-fast`, and deletes them on each exit path. The
first run in an account also makes the gateway role, a bucket, and a test
knowledge base, which later runs reuse and `make test-teardown-infra` deletes:
tell the user before the first run in an account. It needs `claude` on `PATH`
and `STASH_TEST_CONTEXT_GRAPH_ID` set to a context graph that it does not make
(see the comment of `test-e2e-aws` in the `Makefile`). It prints the result
lines again at the end, and a skip fails it. It writes the ids, the ARNs, and
the output only to the terminal, so do not send it to a log. If a teardown
fails, give the ids to the user.

With no AWS, the tests of the mock gateway and the stdio mock run, and the
others skip: about 38 run, and about 24 of them log `skipping:`. This run is
not the gate:

```sh
cargo build -p stash-cli && cargo test -p stash-tests --test sources -- --nocapture mcp:: gateway::
```

### A skip passes

With `make test-e2e` or a plain `cargo test -p stash-tests`, a test whose
environment is missing logs `skipping: <reason>` and returns, and cargo counts
a pass. cargo shows the line only with `--nocapture`. Report each skipped test
as not run, never as passed.

## Live mount

Not a gate, and no replacement for end-to-end. Do it when the user asks, or
when the change changes the tree layout, hydration, search, or `_sources/`.
You see the mount of a real config as an agent does.

1. Do [AWS account and credentials](#aws-account-and-credentials).
2. **Ask the user for the config file.** Do not write one or put one in the
   repository: it holds the ARNs of the account. Its `mount_point` must be
   missing or empty.
3. Run `make build` if the binary is older than the change.
4. Run the steps as **one** script, so that the `trap` stays in effect. Both
   roots go to a new temporary directory, so the user's daemon is not touched.
   Do not override `HOME`: the AWS SDK reads `~/.aws` from it. The control
   root must have mode 0700, and `stash` does not change the mode of a
   directory that exists.

```sh
export AWS_REGION=<region the user named>
CONFIG=<config file from the user>; MOUNT=<mount_point of that config>
S=$(mktemp -d /tmp/stash-live.XXXXXX) && mkdir -m 700 "$S/control"
export STASH_DATA_ROOT="$S/data" STASH_CONTROL_ROOT="$S/control"
B=./target/debug/stash
trap '$B daemon stop' EXIT
$B create live --config "$CONFIG" || exit 1
for _ in $(seq 30); do $B status live | grep -q 'state: ready' && break; sleep 2; done
$B status live
ls -A "$MOUNT"
$B search live "<query>" --path "/<kind>/<source>/*" --top-k 2
ls -A "$MOUNT"
$B daemon stop
ls -A "$MOUNT"
$B daemon start
for _ in $(seq 30); do $B status live | grep -q 'state: ready' && break; sleep 2; done
$B delete live -y --remove-data --force
$B daemon stop && trap - EXIT
```

Do one search for each kind of source in the config. In the path, `<kind>`
has a folder for each part of the kind, as `sources::root` makes it:
`gateway/web-search`. Do not run `attach`: it writes harness files, and with a
writer the harness sessions go to the memory.

**Look for:** `status` shows `state: ready`; the mount root has only the
entries that the change expects; each search returns hits under the mount
point; after `daemon stop`, the projection and the ownership marker remain;
after `daemon start`, the mount returns to `ready`; after `delete`, the
projection paths that Stash owns are gone.

If a step fails, read the daily files under `$S/data/logs/daemon/`. At the end,
remove `$S`.

## Three reasons a gate is red

- **A defect in the change.** Fix the cause.
- **The environment.** `ExpiredToken` or `UnrecognizedClient` means that the
  AWS credentials expired. Stop, and ask the user to refresh them. Do not look
  for other credentials or use another account. A missing tool is the same
  class.
- **Already red on the default branch.** Before you say so, run the same test
  on `origin/HEAD`, and tell the user that you did.

## A stalled gate is a finding

Each agent test has a limit of 300 s, and the suite takes minutes. A run that
goes on much longer is stalled. Do not wait for it:

```sh
ps -eo pid,etime,args | grep -E 'target/debug/(deps|stash)' | grep -v grep
```

Name the process that does not exit. **A gate that needed a signal to stop did
not pass.** Wait for the process to exit, not for EOF on the pipe: a daemon
that a test started can keep the pipe open.

## When a test fails

- The transcript of an agent test is `agent.out` in its project; the panic
  shows it.
- The daemon logs are the daily files under `logs/daemon/` in the
  `STASH_DATA_ROOT` of the mount. A `stash-tests` failure message includes
  them.
- Run one test by name with
  `cargo test -p <crate> <module::path::name> -- --exact --nocapture`.
  `--exact` needs the full path (`tests::name`). With a short name, cargo runs
  no test, prints `0 passed`, and exits 0, so make sure that one test ran. An
  end-to-end test is a top-level function in its own binary, which is not
  rebuilt for you:
  `cargo build -p stash-cli && cargo test -p stash-tests --test <file> <name> -- --exact --nocapture`.

## Report

Write as `AGENTS.md` → "Writing" says, and paste log lines as they are. For
each tier, give the command, the pass and fail counts, the skip count for
end-to-end, and the tail of each failure. For the live mount, give the root
listing and the result of each item that it looks for. Name each tier that you
did not run, and why. Report the live mount as not run only when the user
asked for it, or when the change changes what it examines.
