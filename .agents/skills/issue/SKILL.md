---
name: issue
description: File a Stash issue, or a tree of issues, in the one shape that each developer and the `pm` skill use. Find duplicates, choose the type and the labels, split a feature into sub-issues that are one pull request each, and link the blockers. Use for "file an issue", "open a bug", or "break this into issues". Do not use it to make the change (use `develop`) or to run the work (use `pm`).
---

# Filing issues

**Scope.** This skill files issues in `strands-agents/stash`. `AGENTS.md` →
"Issues" owns the rules. This skill owns
the procedure and the shape. `pm` reads the shape, so a change to it is a
change to `pm` too.

## Skill Invocation

`/issue <the problem>`, for example
`/issue stash status prints nothing for a failed mount`.

## The issue model

Each fact has one location. Do not copy it into the body: a copy goes stale.

| fact | location |
|---|---|
| the kind of work | the native issue type: `Feature`, `Bug`, or `Task` |
| the parts of a Feature | native sub-issues |
| the order of work | native "blocked by" links |
| the owners and the flags | the labels below |
| the approval | the `ready` label, which only a person adds |
| the priority | the `P0` or `P1` label, which a person adds. An issue with neither label comes after `P1`. |
| the owner of the work | the assignee and the newest owner comment |
| the pull request | `Closes #N` in its description |
| the boards | a view of the facts above. The Stash team board adds each issue. A person adds each large Feature to the public Strands Agents Roadmap. This skill sets no board field. |

**The types.** A **Task** is one logical change, one pull request, one worker.
A **Bug** is a Task for a defect, with the steps to reproduce. A **Feature**
is a result that needs two or more pull requests; its sub-issues hold all of
its work. A Feature with one sub-issue is a Task.

**The labels:**

| label | add it when |
|---|---|
| `area:<owner>` | the change touches that owner (table below). A Task or a Bug has one or two; three or more: split it. A Feature has the area of each sub-issue. |
| `ready` | a person approved the scope, and each STOP-table surface that the issue moves. Only a person adds it. |
| `P0`, `P1` | a person set the priority. `P0` is the highest. |
| `stop-surface` | the change moves a surface in the `AGENTS.md` STOP table |
| `decision` | the change needs a `kd` decision, which is its own Task |
| `process` | the change is agent guidance only (`AGENTS.md` → "Commit and pull request flow") |

| label | owner in `AGENTS.md` → "Crates" |
|---|---|
| `area:cli` | stash-cli |
| `area:daemon` | stash-daemon |
| `area:config` | stash-config |
| `area:sync` | stash-sync |
| `area:core` | stash-core, stash-path |
| `area:backend` | stash-backend, backends/* |
| `area:persistence` | stash-persistence |
| `area:telemetry` | stash-telemetry |
| `area:tests` | stash-tests |
| `area:integrations` | `integrations/` |
| `area:build` | `.github/workflows/`, `Makefile`, `scripts/`, the release |

The GitHub default labels (`bug`, `enhancement`, …) are not part of this
model. The issue type does their job.

**The state of an issue:**

| state | what shows it | who sets it |
|---|---|---|
| filed, and not approved | open, with no `ready` label | this skill |
| approved | the `ready` label | a person only |
| in progress | an assignee, and the newest owner comment is `In progress:` | `pm`, or the developer |
| in review | an open draft pull request with `Closes #N` | `pm`, or the developer |
| done | closed | a person |

This skill adds no `ready`, `P0`, or `P1` label. It proposes a priority in
the draft.

**Owner comments.** The session that owns a Task in progress says so, so
that a second session does not start it:

- **`In progress:`** when the session starts. It names the branch and the
  worktree.
- **`Stopped:`** when the session stops before the pull request. It says what
  is left.

The newest owner comment tells who owns the Task. Read it again immediately
before you mark the Task. If it is `In progress:`, another session owns it:
stop, and ask the user. Each session outside `pm`, for each kind of Task,
assigns the Task to itself and adds the `In progress:` comment. `pm` →
"Commands" has the commands.

## Process

1. **Find what exists:**
   `gh issue list --repo strands-agents/stash --state all --search '<terms>'`. If
   an issue covers the problem, comment on it. Do not file a duplicate.
2. **State the problem**, as `develop` step 1 does. If you cannot name one,
   ask the user.
3. **Find the owners and the flags.** "Crates" gives the `area:` labels, and
   the STOP table gives `stop-surface`. Search `docs/design/product.md` and
   `docs/design/decisions.md` for what answers the design. If nothing does,
   and the design passes `kd` → "The bar", add a decision Task.
4. **Choose the type, and split a Feature** with the
   [rules](#splitting-a-feature).
5. **Write each title and body** in the [shape](#title), as `AGENTS.md` →
   "Writing" says.
6. **Show the draft to the user, and wait:** the tree, each title, the labels,
   the blockers, and the proposed priority. Each reader of the repository sees
   a filed issue.
7. **File the issues** with the [commands](#commands), from the parent to the
   leaves. Then add the "blocked by" links.
8. **Report in the chat:** the URL of each issue, as a tree. Name each issue
   that waits for a person to add `ready`, with its proposed priority.

## Splitting a Feature

- **One Task is one pull request.** Its title is the commit subject. A Task
  that needs two subjects is two Tasks.
- **A worker can start from the Task alone.** `### Change` names the owner, and
  the symbols, files, and tests to start from.
- **Docs and tests go with the code that makes them false** (`AGENTS.md` →
  "User documentation"). Do not file "update the docs" as a Task.
- **A decision is the first Task.** It has the `decision` label, its worker
  runs `kd`, and it blocks each Task that needs its answer.
- **A process change is its own Task**, with the `process` label.
- **Link each real order with "blocked by"**, not a preference. Two Tasks with
  no link can run at once.
- **Two Tasks that change the same file are in order.** Link them, so that two
  workers do not make conflicting edits.

## Title

A Feature names its result in plain words. A Task or a Bug has a Conventional
Commits subject, as `develop` → "Commit message" gives:
`<type>[(scope)][!]: <description>`. Use `!` when the issue moves a STOP-table
surface. For example `fix(daemon): mark a mount failed when its source cannot
start`, or `docs(design): decide the shape of the CLI command tree` for a
decision Task.

## Body

A Feature:

```markdown
### Problem
What is wrong today, and what it costs.

### Outcome
What is true when each sub-issue is done. A reader can check each line.

### Interfaces
Each STOP-table surface that the Feature moves, and what breaks. Or "None".

### Out of scope
What the Feature does not do, and why. Or "None".
```

A Task or a Bug:

```markdown
### Problem
What is wrong today, and what it costs. A Bug: what happens, and what you expected.

### Reproduce
Bug only. The commands from a clean `HOME` (`AGENTS.md` → "Building and
testing"), `stash --version`, the platform, and the harness.

### Change
What to change, in which owner. The symbols, files, and tests to start from.

### Done when
- [ ] A check that a reviewer can do: a test name, a command and its output,
      or a doc that says a fact.

### Interfaces
Each STOP-table surface that the Task moves, and what breaks. Or "None".
```

The headings are level three, as in the forms in `.github/ISSUE_TEMPLATE/`, so
both make one shape. **`### Done when` is the scope.** The worker does each
item and nothing more, except what `AGENTS.md` and `develop` require for each
change: follow-up edits, user docs, and each caller, test, and fixture that
the change breaks. `pm` and the reviewer check each item.

## Commands

These commands use `gh` 2.103.3. Write each body to a file first, so that the
shell does not change it.

```sh
R=strands-agents/stash
# A Feature, or a Task with no parent.
gh issue create --repo $R --type Feature --title '<title>' --body-file feature.md \
  --label area:cli --label stop-surface
# A sub-issue. --parent takes the number of the Feature.
gh issue create --repo $R --type Task --parent <feature> --title '<title>' \
  --body-file task.md --label area:cli
# The order of work: <task> cannot start until <blocker> is closed.
gh issue edit <task> --repo $R --add-blocked-by <blocker>
```
