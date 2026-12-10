---
name: develop
description: Make a code change in the Stash Rust workspace, from the problem to a commit and a pull request, in the order the repository expects. Use to fix a bug, add a feature, or refactor. Not for running tests alone (`run-tests`) or reviewing a diff (`run-code-review`).
---

# Developing in Stash

**Scope.** The order of work for one change, and the house rules for a diff.
`AGENTS.md` owns the invariants and the frozen interfaces, `run-tests` the
gates, and `feature-critic` the review. Usage: `/develop <the change>`.

## Process

1. **State the problem:** what is wrong today, and what it costs. No problem
   means that nobody asked for the change. If the request is not clear, ask.
   For an issue, read `gh issue view <n> --comments`: `### Done when` is the
   scope. Unless `pm` started you, mark it (`issue` → "Owner comments").
2. **Find the owner** in `AGENTS.md` → "Crates", and read each
   `crates/<crate>/AGENTS.md` that it names. Put the change there. Search for
   code that already does the job ([Reuse what exists](#reuse-what-exists)).
3. **Check the freeze** (`AGENTS.md` → "STOP"). If the change moves a surface,
   stop, name what breaks, and ask the user. A `ready` issue whose
   `### Interfaces` names the surface is the approval. For a design choice,
   read `docs/design/product.md` and `docs/design/decisions.md`. Use `kd` only
   if the choice passes `kd` → "The bar". If not, its reason goes in a
   one-line comment at the owner.
4. **Check each invariant near the change** (`AGENTS.md` → "Invariants not to
   break", "Durable and process-control roots").
5. **Pin the change first.** For a defect, write a test that fails before the
   fix. For a feature, name the test that pins each claimed behaviour. Also
   pin risky logic that no claim names: a branch on untrusted input, a parser,
   a durable write. One test each.
6. **Write the change** to the [rules](#rules).
7. **Run `deslop`**, so that the gates and the review see the code that ships.
8. **Run the gates** (`run-tests`): `make lint`, `make test-unit`, and
   end-to-end when `run-tests` says so. Fix each failure at its cause.
9. **Prove that each new test pins something.** Revert the fix, run the test
   by name (`run-tests` → "When a test fails"), see it fail, restore the fix.
   For `stash-tests`, run `cargo build -p stash-cli` after each step:
   `cargo test -p stash-tests` does not rebuild the `stash` binary. A test
   that pins old behaviour before a merge has no fix: break the behaviour.
10. **Review once** with `run-code-review`. Give it the gate results, the pin
    evidence (the test, the revert, the failure), and the end-to-end status
    (counts and skips, the user's waiver, or "not run"). Fix each finding, or
    tell why not. Run again each gate that a fix touches, end-to-end too if it
    ran. Do not review again.
11. **Write the [commit message](#commit-message) and the [pull
    request](#pull-request)**, each with the end-to-end line from
    `run-tests`, and apply `deslop` pass 2. Commit, push, or open a PR only
    when the user asks.

## Rules

Write each comment, doc, test failure message, commit message, and PR
description as `AGENTS.md` → "Writing" says.

### The smallest complete change

Solve the full problem with the least new code. First list each location that
the change must reach (callers, tests, fixtures, config, exports), and what it
can break for a user (data that it can destroy or show, callers that stop
working). Use the first option that works:

1. **Is it necessary?** Add no unasked feature, option, or flexibility. Name
   each one that you did not add, in one line.
2. **Does the workspace have it?** A helper, an owner, a pattern, or the same
   logic inline ([Reuse what exists](#reuse-what-exists)).
3. **Does `std` or a dependency in `Cargo.lock` do it?** Add no dependency
   for a few lines.
4. **Otherwise,** write the minimum code that works.

- Complete each caller, test, and fixture that the change breaks.
- No wrapper, trait, generic, option, or code "for later" with one user. A
  deletion beats an addition.
- A line that a reader must decode is not short. The
  [lints](#the-lints-decide-write-the-safe-form-first) come first.
- For a defect, find each caller, and fix the root cause once, in shared code.
- Moved or merged code keeps its error handling and validation.
- Keep the existing layers, interfaces, and conventions, and the type that a
  value's source gives.
- Split a function by job, also when the 100-line lint forces a split.
- Between two options of one size, use the one that is correct at the edges.
- A known limit gets `// shortcut: <the limit>; <when to upgrade>`.

Never remove, to make a change smaller: errors for untrusted input, error
handling that prevents data loss, the invariants, a test that pins a claim, or
anything that the user asked for.

### Reuse what exists

Search the owner, then the workspace, for the calls, types, error texts, and
literals that the new code needs
(`grep -rn '<call, type, or literal>' crates/ --include='*.rs'`). Call a helper
that does the full job. Move the same logic inline in one or more places into
one function in the owner only when all five conditions hold:

1. **They change together:** a fix in one copy must go into the other.
2. **One owner** fits it. Add no crate dependency only to share.
3. **No mode switch:** no `bool` or enum parameter selects a path.
4. **The same behaviour:** each caller keeps its errors and validation, and
   its tests pass unedited. If an assertion must change, undo the merge.
5. **No frozen surface or invariant moves** to a new owner.

Combine only with code that the new code would repeat. Tell the user about two
old copies that the change does not touch; do not merge them. Pin an old copy
with no test first. For a close match that you keep, name the failed condition
in the PR description.

### Expected load

- Many harness sessions write to one mount at once. Each hook sends its turn
  over the control socket, and the registry handles one request at a time
  (`crates/stash-daemon/AGENTS.md`).
- The harness waits for each hook. With no daemon, a hook exits at once
  (`a_hook_with_the_daemon_stopped_exits_1_and_starts_no_daemon`).
- The daemon, the CLI, and each hook share state only through the data root
  and the control socket (`StashHome`).
- The agent waits for `stash search`, and a memory can hold many records.

Look for: a check-then-write race between processes; the same work in each
session; a list or map that only grows; one backend request for each item;
O(n²) work on a listing.

### The lints decide; write the safe form first

`[workspace.lints]` in the root `Cargo.toml` denies code that can panic.
`clippy.toml` exempts tests (`allow-{unwrap,expect,panic,indexing-slicing}-in-tests`).
Only `stash-tests` lacks `[lints] workspace = true`.

| denied | write instead |
|---|---|
| `.unwrap()`, `.expect()` | `?`, `ok_or_else`, `let … else`, a typed error |
| `v[i]`, `&s[a..b]` | `.get(i)`, `split_once`, `split_at(s.floor_char_boundary(n))` |
| `println!` / `print!` | `outln!` / `out!` (`stash-cli/src/output.rs`) in the CLI; `tracing::info!` elsewhere |
| `eprintln!` | `tracing::error!`, `tracing::warn!` |
| `dbg!`, `todo!`, `unimplemented!` | complete the code, or a typed error |
| `#[allow(..)]` | fix the code; else `#[expect(lint, reason = "…")]` |
| a function over 100 lines | move a step into a named function |
| a lock guard in the head of a `match` / `if let` / `for` | bind the value, drop the guard, then branch |
| `unsafe` | an exception has `#[expect(unsafe_code, reason)]` and a `// SAFETY:` comment |

Put a value that cannot fail (`NonZeroUsize::new(25)`) in a `const`. **Add an
`#[expect]` only when a redesign is worse**, and say why in the commit.

### Untrusted input gives an error, not a panic

Config files, memory records, harness JSON, and socket messages are untrusted:
return an error for each malformed shape. Keep no `std::sync::Mutex` guard
across an `.await`. Recover a poisoned lock with `PoisonError::into_inner`.

### Tests

- A test name is a sentence that states the guarantee:
  `stopping_waits_for_the_process_lock_even_after_the_socket_is_gone`.
- Pin the property, not the line. Choose the subject by what the claim names.
- Use the existing doubles: `stash_backend::stub::StubEndpoint` (unit),
  `stash_tests::mock_gateway::MockGateway` and the `mock-mcp-stdio` binary
  (end to end, no AWS), and `CARGO_BIN_EXE_stash` (hook tests in
  `crates/stash-cli/tests/hook.rs`).
- A hang test asserts a time limit (`tokio::time::timeout`).
- Do not delete, rename, or `#[ignore]` a test to make a suite pass.
- An end-to-end test with no environment logs `skipping: <reason>` and returns.

### Comments

- A comment tells what an item is, or why a line is as it is. The reasons for
  the change go in the commit message. No history ("used to", "now",
  "previously", "this replaces").
- A `///` is one short paragraph. A rule that must stay true belongs in
  `AGENTS.md`: tell the user, and do not add it here. A guidance fact that the
  change makes false is a follow-up edit.
- Do not cite `file.rs:LINE`. Name the symbol or the test.

### Dependencies

- A new dependency has a call site in the same change (`cargo machete`).
- AWS SDK crates use `default-features = false, features =
  ["default-https-client", "rt-tokio"]`, as `backends/agentcore-memory/Cargo.toml`
  does: the defaults add a second TLS stack. HTTP clients use `rustls-tls`.
- Change `Cargo.lock` only for the dependencies added or removed. Do not
  loosen a version requirement to make a build pass.

### Scope

One logical change. Do not reformat or refactor unrelated code; a merge that
[Reuse what exists](#reuse-what-exists) allows is related. Tell the user about
unrelated dead code; do not delete it. End each report with what you did not
do or examine, and each risk that the user must know.

## Commit message

[Conventional Commits 1.0.0](https://www.conventionalcommits.org/en/v1.0.0/#summary):
`<type>[optional scope][!]: <description>`. The type is `feat`, `fix`, `docs`,
`test`, `refactor`, `perf`, `build`, `ci`, or `chore`. The optional scope is
the crate or area without `stash-` (`fix(daemon):`). The description is
imperative, lowercase, with no final period. A STOP-table change is breaking:
only after the user approves, put `!` before the colon and add a
`BREAKING CHANGE:` footer. The body has these three headings, and no fourth:

```markdown
<type>[optional scope][!]: <description>

## Problem
What is wrong today, and what it costs.

## Solution
What the change does about it, and every interface that moved. A rejected
alternative only when a reader would otherwise ask why.

## Tests
What was run and what it proved, naming the test that pins each claim. What was
not run, and what is still broken.

BREAKING CHANGE: <what breaks, only for a breaking change>
Refs: #<the issue, if there is one>
```

**A claim about behaviour names its test, or it is not a claim.** A later
revision needs only a subject line that names the feedback that it addresses.

## Pull request

Fill in `.github/PULL_REQUEST_TEMPLATE.md`, in 30 to 60 lines. **Write the
top for a reviewer who knows the product, not the code.**

- `## Why`: two to four sentences about what a user or an agent hits today, and
  its cost. No module, type, or file names: "an agent can run a side
  effect twice", not "`invoke` retries on timeout".
- `## What changes`: one to five bullets on what a user or an agent sees.
- `## How to review`: where to start, and what needs judgement.
- The folded **Technical notes**: each decision that the diff does not show,
  and each follow-up edit. List no files or tests.
- Keep `### Interfaces` visible. `## Tests` writes the end-to-end line as
  `run-tests` says. `## Deferred` names each follow-up issue.

**The checklist:** tick each item that you checked and that is true. Leave
every other box empty, with the reason
(`- [ ] Each new test fails when I remove the fix. N/A: no new test.`). An item
whose condition does not occur is true. **Never tick the first item**: only
the human who submits can.

## What this skill does not do

Decide an interface change (the user does), or review its own diff
(`feature-critic` does, in a fresh context).
