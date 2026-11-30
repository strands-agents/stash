---
name: pm
description: Run a Stash issue to draft pull requests with one coordinator and parallel workers. Read the issue tree from GitHub, find the sub-issues that are ready and unblocked, plan the waves, start one worker session for each sub-issue, run the fresh-context reviews, mark each issue that a worker owns, and report. Use for "/pm 114", "run this issue", "run the ready issues", or "coordinate the sub-issues of #114". Do not use it to file issues (use `issue`) or to make one change yourself (use `develop`).
---

# Running the issues

**Scope.** This session is the coordinator. It plans, starts workers, runs the
reviews, and tracks. It does not write code. A worker is a session that does
one Task in its own git worktree, and opens one draft pull request. GitHub
holds all of the state (the issue tree, the links, the labels, the assignees,
the owner comments, the pull requests), so `/pm <n>` continues from what GitHub
shows after any stop.
The `issue` skill owns the issue model and the owner comments.

## Skill Invocation

- `/pm <n>`: run issue `n`, a Feature or one Task.
- `/pm`: list the open issues with the `ready` label, `P0` first, then `P1`,
  then the others, and ask which to run.

## Process

1. **Read the tree** with the [commands](#commands). For each Task, get its
   state, labels, assignees, "blocked by" links, open pull requests, and
   `### Done when`. For an assigned Task, also get its newest owner comment.
2. **Sort each Task into one group:**

   | group | the Task |
   |---|---|
   | done | is closed |
   | in flight | has an open pull request that closes it, or its newest owner comment is `In progress:` |
   | resumable | has the `ready` label, is assigned to you, has no open pull request, and its newest owner comment is `Stopped:` |
   | runnable | is open, has the `ready` label, each blocker is closed, no other person is assigned, and it has no owner comment |
   | waiting | anything else. Name what it waits for. |

   Do not start or move a Task that waits. A Task with no `ready` label waits
   for a person. A Task assigned to another person belongs to that person. A
   Task with no open pull request whose newest owner comment is `In progress:`
   has a live owner, such as a `develop` session: step 9 asks the user about it.
3. **Plan the wave:** the resumable and the runnable Tasks. Two Tasks run at
   once only if they share no `area:` label and no file in `### Change`. In a
   conflict, run the higher priority: `P0`, then `P1`, then a Task with neither.
   Run at most three workers at a time, unless the user gives another number.
4. **Show the plan, and wait.** For each Task in the wave: the title, the
   branch, the worktree, and the kind of worker. For each waiting Task: what
   it waits for. Say that each worker opens one draft pull request: the user's
   go is the request for them (`AGENTS.md` → "Commit and pull request flow").
   A worker cannot ask the user, so for each Task that needs end-to-end
   (`run-tests` → "The tiers") ask now for the `AWS_PROFILE` and `AWS_REGION`,
   or a waiver.
5. **Start the wave.** For each Task:
   1. Make the worktree:
      `git fetch origin && git worktree add ../stash-<n> -b <type>/<n>-<slug> origin/main`.
      A resumable Task uses the worktree and branch that its newest
      `In progress:` comment names. If that worktree is gone, run
      `git worktree add <worktree> <branch>`.
   2. Read the assignees and the newest owner comment again. If another session
      marked the Task after step 2, skip it, and tell the user. Then assign it
      to you, and add the `In progress:` comment.
   3. Start the worker with the [brief](#worker-brief). With subagents, start
      all workers in one message. Without (Codex, Kiro), give the user each
      brief and its worktree, and ask for one session each. For a resumable
      Task, put its newest `Stopped:` comment in the brief.
6. **Run the reviews.** A worker that is a subagent cannot start one. When a
   worker stops for a review, start the critic in a new context: give
   `feature-critic` the worktree, the inputs of `run-code-review` step 2, and
   the issue number (the approval, `AGENTS.md` → "STOP"). Give
   `decision-critic` the path of the `kd` draft. Give no opinion. Send the
   report to the worker, which triages each finding.
7. **Track each report from a worker:**
   - **A draft pull request is open.** Make sure that its description starts
     with `Closes #<n>`, which links it to the Task.
   - **A `kd` draft waits for the user.** Give the user the recommendation, its
     cost, and the path. Add a `Stopped:` comment that names the draft and says
     that it waits for the decision. The Tasks that it blocks wait. When the
     user decides, send the decision to the worker, or put it in the next
     brief.
   - **The worker is blocked or failed.** Add a `Stopped:` comment with the
     cause and what is left. Keep the assignee. Tell the user.
8. **Stop at the end of the wave.** A blocked Task starts only when a person
   merges the pull request of each blocker. Do not wait: report and stop. The
   user runs `/pm <n>` again after the merges. When each sub-issue of a
   Feature is closed, tell the user that the Feature can close.
9. **Report in the chat:** a table of each Task, its group from step 2, its
   pull request, and what it waits for. Name each item that needs the user: a
   `ready` label to add, a decision, or a pull request to review. Name each
   Task with no open pull request whose newest owner comment is
   `In progress:`, with its date, and ask if its owner stopped. If yes, add a `Stopped:` comment, so
   that the next `/pm <n>` resumes it.

## Worker brief

A worker does not see this conversation. Fill in each `<…>`.

```text
You are a worker for issue #<n> in strands-agents/stash.
Work only in <worktree>, on the branch <branch>. Do not change another branch.

Read AGENTS.md, then the issue: gh issue view <n> --repo strands-agents/stash --comments
Its "Done when" list is your scope. Do nothing outside it, except what AGENTS.md
and develop require for the change: follow-up edits, user docs, and each caller,
test, and fixture that it breaks. If the list is wrong, stop and report why.
The coordinator sets the assignee and the owner comments: do not mark the issue.
End-to-end: <the AWS_PROFILE and the AWS_REGION from the user | waived by the user | not needed>.

<code, test, build, or CI Task> Use the develop skill, from step 1 to step 11.
<integrations Task> develop does not cover integrations/strands-memory-store.
Follow its README.md, and run its tests.
<process Task> Do the steps of AGENTS.md → "A guidance-only change".
<decision Task> Use the kd skill. Stop at kd step 7, and report the draft. When
the decision comes back, do kd step 8. Then do the steps of a guidance-only
change for the pull request, because only an .md file changes.

The review runs in a new context. If you can start a subagent, run it as
run-code-review says. If not, stop before the review, and report the inputs
that run-code-review step 2 names. The coordinator runs the critic and sends
you its report. Triage each finding, and continue.

If a gate stays red after one fix at its cause, or the fix is outside "Done
when", stop and report the gate output.

The user asked for one draft pull request for this issue. When the gates and
the review pass:
- Squash the branch into one commit. Its subject is the issue title. Add the
  footer "Refs: #<n>".
- Push the branch. Open the pull request against main as a draft. The first
  line of its description is "Closes #<n>".
- Do not mark it ready for review, and do not merge it.

Report: the worktree, the pull request URL, the result of each gate, the review
verdict and your triage, and each "Done when" item with its evidence. If you
stop early, report why and what is left.
```

## Commands

These commands use `gh` 2.103.3.

```sh
R=strands-agents/stash
# The issue, its links, its labels, and the pull requests that close it.
gh issue view <n> --repo $R --json number,title,state,issueType,labels,assignees,body,subIssues,blockedBy,closedByPullRequestsReferences
# The open issues with the ready label, with their labels for the priority.
gh issue list --repo $R --state open --label ready --limit 500 --json number,title,labels,assignees
# Assign the Task to you.
gh issue edit <n> --repo $R --add-assignee @me
# Add an owner comment, and read the newest one.
gh issue comment <n> --repo $R --body "In progress: branch <branch>, worktree <worktree>."
gh issue view <n> --repo $R --json comments \
  --jq '[.comments[].body | select(startswith("In progress:") or startswith("Stopped:"))] | last'
```

## Rules

- **The coordinator does not write code**, commit, merge, or mark a pull
  request ready. A person merges.
- **An agent never closes an issue.**
- **One worker for each Task, and one Task for each worker.** A worker that
  finds a second change reports it. Do not add it to the Task: tell the user,
  who can file it with `issue`.
- **GitHub is the only record of the state.** Do not keep a plan file: it goes
  stale when a person changes a label or an assignee.
