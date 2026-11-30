---
name: run-code-review
description: Run the pre-commit review gate on a Stash change. Send the feature-critic agent in a new context to review the diff, then triage each finding. Use this skill one time, immediately before the commit, or when the user asks you to "review this change" or to review the commits of a PR. Do not use it in the middle of a task while the work still changes. Do not use it to review a design document.
---

# Reviewing a change

**Scope.** This skill runs the gate, and `feature-critic`
([`.agents/agents/feature-critic.md`](../../agents/feature-critic.md)) does the
review, in a new context, so that it does not get the reasoning of the author.

## Skill Invocation

`/run-code-review` (the working tree against `origin/HEAD`), or
`/run-code-review <range>` (for example the commits of a PR, `abc123..def456`).

## Process

1. **Set the range.** The default is `origin/HEAD...HEAD`, plus the staged,
   unstaged, and untracked changes.
2. **Send `feature-critic`** as a subagent. Give it: the range; the problem
   that the change states; each behaviour that the change claims; the pin
   evidence for each new test (`develop` step 9); the `ready` issue or user
   decision that approves each STOP surface that moves; the end-to-end status
   (run, with its counts and skip count; waived by the user; or not run); and
   whether the change goes into a PR. Do **not** give it your opinion, or a
   list of items that "are already fine". Both are claims that it must check.
3. **Wait for the report.** If it lacks the `INTERFACES`, `PINS`, or `GATES`
   block, the critic did not finish. Tell it to complete them.
4. **Triage each finding.** Fix it, or tell why not. Fix each `BLOCKER`, or
   give it to the user. Never ignore a `BLOCKER`. Give a `rework` verdict to
   the user.
5. **Report in the chat:** the verdict, each finding with its number from the
   critic and what you did, and the gates that the critic ran.

## Rules

- **One review for each change, immediately before the commit.** A review of
  work in progress spends a new context on a diff that will change.
- **Do not make the verdict less strict.** An unapproved interface change, a
  removed test, or a test that passes with its defect put back forces
  `rework`.
- **A review does not ask a code change for a document change**, except in
  these cases. Each is `DESIGN`, fixed in this change:
  - the change makes a fact in the agent guidance false (a follow-up edit,
    `AGENTS.md` → "Commit and pull request flow");
  - the change makes `README.md` or an entry in `docs/design/decisions.md`
    false. Edit the entry only when its statement or its cost becomes false,
    and add no mechanics, test lists, or history (`kd` → "The bar").

  A diff that disagrees with a tenet in `docs/design/product.md` is a
  `BLOCKER` for the user. Never edit a tenet to match the code. If the fix
  needs a new or changed rule, it is a process change: tell the user, and do
  not make it here.
- **The critic checks the prose that the diff adds** against `deslop` pass 2:
  one owner for each fact, and the public-repository rule (no internal hosts,
  real account IDs, aliases, personal names, internal decision dates, or
  private links). A diff that pushes a file past its budget there is `DESIGN`.
- **On an open pull request, review each new commit** before you commit it.
  The range is the diff of that commit.
- **If the harness cannot start a subagent**, follow `AGENTS.md` →
  "Conventions" (a harness with no subagents).

## What this skill does not do

- It does not edit code. The `develop` skill fixes the findings.
- It does not commit, push, or open a PR.
