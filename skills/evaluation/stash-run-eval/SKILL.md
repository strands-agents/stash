---
name: stash-run-eval
description: Measure whether Stash helps an agent. Headless Claude Code sessions run the same multi-turn scenario from the user's real work, one with the native MCP servers and one through the `stash` MCP server, and the skill compares tokens, cost, turns, tool routing, and outcome, checked against the mount's metrics.jsonl. Use before or after a change to Stash (a release, a build, or a mount config), or when the user asks "does Stash help", "run the eval", or "measure it".
---

# Running the eval

This skill compares an agent that calls MCP servers directly with the same
agent that calls them through Stash. It ships no scripts: you write the driver,
the guard, and the analysis in the eval directory. The eval costs money and
uses real services. Tell the user the cost and what it touches, and get a yes
first.

The sessions run `claude -p`, so `claude` must be on `PATH`. For another
harness, give the user a manual A/B test: the same task in new sessions with
`stash detach .` and with `stash attach <mount> .`, three times each, with the
native servers off in the attached sessions.

## Skill Invocation

`/stash-run-eval` (ask for a scenario), or `/stash-run-eval <scenario file>`.

## Rules

1. **A real scenario, in turns.** Ask the user for a use case, for example
   "investigate an issue, fix it, and comment on the issue". Write 5 to 8
   prompts in a JSON list. The first turn uses `--session-id`. Each next turn
   uses `--resume` after the previous turn ends.
2. **Prompts that a headless session can finish.** A question ends the turn,
   because nobody answers. So each prompt says:
   - keep each file in the current directory, not in `/tmp` (parallel sessions
     pick the same names);
   - run each build and test in the foreground (a background task can hang the
     turn);
   - what to do when a step is blocked, for example "if a pre-commit hook fails
     because a tool is missing, skip it". Get each answer from the user first.
3. **Enough MCP calls.** Stash acts only on MCP calls. Name the tools of each
   turn. Aim for 10 or more MCP calls over at least 3 turns. Count them in a
   pilot, and change the scenario if there are too few. Report the calls of
   each session: an agent can take another path, such as `git clone`.
4. **Two sessions that differ only in the path to the tools.** They have the
   same prompts, harness settings, and guard:

   | session | MCP servers | workspace |
   |---|---|---|
   | `without` | the native servers | not attached |
   | `with` | only `stash` (`stash mcp <mount>`), whose mount has the same servers | `stash attach <mount> .` |

   Repeat each 2 or 3 times if the budget allows. One run is a story, not a
   result.
5. **One change at a time.** Measure the build before and after the change on
   the same scenario.
6. **Its own place.** Make a new eval directory for each run, with the measured
   binary at `bin/stash`. Give each `with` session its own `STASH_DATA_ROOT`
   and `STASH_CONTROL_ROOT` in it (mode `0700`), and `bin/` first on `PATH`.
   Give `without` other, empty roots. Use a new workspace for each session. Run
   with `SHELL=/bin/bash`, because an alias can name another build. After each
   build, attach each `with` workspace again, and check its steering block.
7. **Memory.** Each session starts each MCP server of the user's config and
   plugins. Measure one session (`ps -o rss`) before you choose how many to
   run. Then:
   - pass one MCP config for each session with `--strict-mcp-config
     --mcp-config <file>`, with only the scenario's servers. This flag ignores
     the `.mcp.json` of `attach`, so the `with` file has the `stash` entry:
     the command `<eval dir>/bin/stash`, the args `mcp <mount>`, and an `env`
     with the two roots of the session;
   - run the two sessions at the same time;
   - between runs, stop only the build daemons that started during the run,
     and the Stash daemon of each run;
   - stop the run before the free memory goes below about 20% of the host.
8. **A new daemon for each run.** Before each `with` session starts, create
   the mount in its roots. `stash mcp` lists its tools once, so with no daemon
   the session has no `stash` tools.
9. **Guard every write.** Sessions run with `--permission-mode
   bypassPermissions`, so the guard is the only barrier: a `PreToolUse` hook
   in the `.claude/settings.local.json` of each workspace, and the
   `bin/stash` wrapper ("The guard"). `--allowedTools` is not enough, because
   the user's settings can allow more. Use read-only cloud credentials. A real
   write needs the user's yes for that run.
10. **Test data that sessions cannot share.** Search finds copies made for
    other sessions and older runs. Give each copy a different title, and report
    what each session read of the others.
11. **Never handle a secret.** Each server gets its token from the user's
    environment. Do not read, print, or copy it.
12. **Count what is real.** On `--resume`, `total_cost_usd` is cumulative: the
    cost of a turn is the difference from the previous turn.

## What to build

Show each piece to the user before the run.

### The driver

One process for each session. For each prompt, in order:

- run `claude -p "<prompt>" --output-format stream-json --verbose
  --permission-mode bypassPermissions`, with `--session-id <uuid>` or
  `--resume <uuid>`, the MCP flags of rule 7, the workspace, and the
  environment of rule 6;
- write the stream to `<session>/turn<N>.jsonl`. Stop a turn after a time
  limit, for example 30 minutes. That ends the session;
- append to `<session>/turns.jsonl`: the turn, seconds, exit status, and
  `total_cost_usd`, `num_turns`, `is_error`, and `usage` of the `result`
  event. Skip a last line that is not complete JSON.

Auto mode does not let an agent start `claude -p` with `bypassPermissions`.
Write `launch.sh` to start the sessions of one run, detached. Ask the user to
allow it once (`Bash(<eval dir>/launch.sh:*)` in `/permissions`).

### The guard

A `PreToolUse` hook reads the tool call as JSON on stdin. To deny, it prints
`{"hookSpecificOutput": {"hookEventName": "PreToolUse",
"permissionDecision": "deny", "permissionDecisionReason": "..."}}`. It logs
each decision to `<session>/guard.log`. Its rules file has:

- `sources`: the server of each Stash source;
- `allow_writes`: each write that the scenario needs, as server, tool, and the
  allowed values of each argument that selects the target (for a comment: the
  owner, the repository, and the issue number);
- `deny_tools`: each write whose name has no write verb;
- `deny_commands`: each shell pattern to deny, with a reason.

One rule set covers a direct call (`mcp__<server>__<tool>`) and the same call
through Stash (`mcp__stash__<source>__<tool>`, or a shell
`stash tool call <mount> <source>/<tool>`). `mcp__stash__search` is a read.
A `stash` tool name is `<source>__<tool>`. If it is longer than 64 characters
(not counting `mcp__stash__`), or another tool has it, it ends with a hash. Map
each name to its source and tool from the `tools/list` of a pilot. Deny a
`stash` tool that is not in the map.

Split each tool name into words (snake_case, kebab-case, CamelCase). Deny a
tool that `allow_writes` does not list when a word of its name is a write verb.
Also check the first word of an argument that selects an operation (`action`,
`method`, `op`, or a key such as `update_action`). The write verbs: post, send,
bulk, update, delete, add, remove, set, schedule, draft, upload, invite, join,
leave, archive, create, kick, pin, unpin, react, write, rename, move, copy,
edit, merge, push, fork, assign, submit, dismiss, close, reopen, star, unstar,
mark, request, share, resolve, replace, insert, append, run, execute, manage,
subscribe, unsubscribe, approve, transfer, lock, unlock, clear, restructure,
delta, restore, save, unresolve, upvote, reply, link, unlink, enable, report,
engage, audit, book. For example, `issue_write` and `create_or_update_file`
are writes. An `issue_read` tool with the method `get_comments` is a read,
because only `get` is checked. A read whose name holds a verb, such as
`get_workflow_run` ("run"), goes in `allow_writes` with no pinned arguments.

Also deny `WebFetch`, `WebSearch`, `curl`, `wget`, `git push` (also with
options before `push`), each `gh` command that is not a read, and each AWS CLI
write (also `aws s3 cp` to `s3://`). A guard change during a run reaches both
sessions, so the report names its turn.

**Two layers for shell calls.** The agent can reach `stash` in ways that the
command text does not show: a script that it wrote, a variable as the command
word, or `python3 -c`. So:

1. `bin/stash` is a wrapper. For `tool call`, it applies the same rules to its
   arguments and `--input`, and denies with exit 1 and a reason. Otherwise it
   runs the measured binary from a path that is not on `PATH`.
2. The hook also reads each Bash command, so the agent gets the reason in the
   same turn. Find **each** `stash tool call` with a shell-aware lexer. `;`,
   `&&`, `||`, `|`, and a new line separate commands. A call can start with a
   path (`./bin/stash`), and `-v` or `--log-level` can come before `tool`.
   Read `--input` as JSON. Deny a call with a variable or a substitution, an
   address that is not `SOURCE/TOOL`, an unknown flag, an open quote, or a call
   inside `bash -c '...'`. With no rules file, or on any error, deny.

Test both layers before the run. Each of these must be denied: two calls where
the second writes; a write after `&&`; a tool name from a loop variable; a
write with a quoted address; a write with `-v` before `tool`; a write through
`./bin/stash`; a script that makes a write call (the wrapper denies it);
`issue_write`; `gh pr merge`; `gh api ... -f`; `git -C . push`;
`aws s3 cp ./f s3://b/k`; the allowed write on another repository. The same
forms with a read tool must be allowed.

### The analysis

Take the tokens of each turn from the `usage` of its `result` event
(`turns.jsonl`). The `usage` of a `stream-json` assistant event has only part
of its `output_tokens`, so do not sum those. Use distinct assistant message ids
only to count model calls and to find the context size of each call. Write a
`transcript.md` for each session.

## What to measure

| measure | how | why |
|---|---|---|
| **task tokens** | uncached input, cache writes, and output of each turn, without the first model call of the session | the first call is the fixed prompt and tool list |
| **total input read** | uncached input, cache writes, and cache reads of each turn | grows when the agent reads saved results back |
| **cost**, and **cost by token class** | the `total_cost_usd` difference per turn; each class times its price | task tokens can fall while cost stays, because cache reads rise with each model call |
| **time** | wall clock per turn | what the user waits |
| **cache reads**, **peak context**, **model calls** | the usage of each call; distinct message ids | each call reads the whole context again |
| **routing** | in `with`: `mcp__stash__*` calls, shell `stash tool call` and `stash search` | does the agent go around the `stash` tools |
| **result size** | characters of each tool result, by kind | where the tokens went |
| **reads of saved results** | shell and `Read` calls on a file that holds a tool result: under `_tools_results/` in `with`, or the file that the harness names for a large output in `without` | many reads in `with` point at the preview |
| **outcome** | the checks of the scenario (root cause, build, comment) | a cheaper, worse result is not a gain |

### Check the metrics

Before you stop the daemon, note `directory consumption` in
`stash status <mount>`. Then stop it, so that it writes its last snapshot to
`<data root>/mounts/<name>/metrics/metrics.jsonl`. Each line is one OTLP JSON
export. Sum a delta series (`aggregationTemporality` 1), and take the last
value of a cumulative series (2). Sum content metrics only where
`stash.operation` = `tool_call`. Report each difference:

- `stash.operation.requests` for `tool_call` equals the result folders under
  `_tools_results/`. A request that failed before the tool ran makes no
  folder. One shell loop can make several calls, so count from the metrics.
- `stash.content.retrieved` equals the bytes of the result files, without
  `call_metadata.json`, plus each file that was not saved. Stash does not save
  a file larger than 25% of `cache_max_bytes`, and the answer says `so it was
  not saved`. If a count still differs, a full mount evicted results: compare
  the `directory consumption` that you noted.
- `stash.content.surfaced` is what the answer printed. For a shell call, it is
  more than the model saw when the agent piped it to `head` or a file.
- `stash.content.agent_read` has no `stash.operation` label, so sum all its
  points. It is a heuristic, and it counts the whole file on each read.
- `stash.content.estimated_tokens_deferred` is an upper bound. Report it only
  next to the reads of saved results in `with`.

## Procedure

1. **Scenario.** Write the turns and their tools, and check rules 2 and 3. Show
   the user the turns, the guard rules, what the sessions can write, and the
   cost and time. A pilot turn of each session gives an estimate; 6 turns with
   a code change cost about $4 to $8 with one large model. Get a yes.
2. **Set up.** Write a mount config with the servers of the scenario (steps 1
   to 4 of `stash-import-mcp-servers`), and put the same servers in the MCP
   configs. In the roots of each `with` session, `create` the mount, and run
   `stash status <mount>` until it shows `ready` or `failed`. Compare the tool
   names of each source with the direct tools of a pilot (step 6 of
   `stash-import-mcp-servers`). Take the list of a server that loads its tools
   late after it settles, not from the `init` event. If a source needs an
   option to get the tools of the harness, give the native server the same
   option. Report each tool that still differs. Write and test the guard, and
   attach each `with` workspace.
3. **Launch** with `launch.sh`.
4. **Pilot.** On the first turn of each session, check that: the agent used
   your binary; the `init` event lists only the servers of rule 4 (in `with`,
   no `mcp__<server>__*` tool: stop if one shows); the guard denied nothing that
   the task needs; and no path goes around the tools. `--strict-mcp-config`
   drops the MCP servers of plugins, not their hooks. Check that both sessions
   run the same hooks, and that the `without` roots stay empty.
5. **Watch** `turns.jsonl`, `guard.log`, and the memory (rule 7).
6. **Read.** Build the tables, check the metrics, and open the transcripts at
   the largest gain and the largest loss to find each cause.
7. **Report.**

## The report

Write for a reader who did not see the run. Start with one sentence: did Stash
help on this scenario, and by how much. Base it on cost and outcome. If task
tokens and cost move in opposite directions, say so, and name the cause. Then:

1. One table, `without` / `with` / change: task tokens, total input read,
   cost, time, model calls, MCP calls (direct / through Stash), reads of saved
   results, and outcome (same / better / worse).
2. Per turn: task tokens, total input read, model calls, cost, and time. Mark
   each turn with MCP calls. Show the turns that only build or edit apart.
3. Why: two or three causes, each in one sentence with numbers.
4. The metrics check: each match and each difference.
5. Limits: the runs, the model, the harness, what the sessions saw of each
   other, and what went wrong.
6. What to change next.

Do not round a gain up. If the repeats differ more than the two setups, say
that there is no clear difference. To share the report, write one HTML file
with no outside assets. Leave out ticket ids and the details of a security
finding.
