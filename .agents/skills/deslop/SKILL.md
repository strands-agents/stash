---
name: deslop
description: Remove AI slop from a Stash change before the review. Examine each comment, doc comment, and line of prose that the diff adds, and each abstraction or defensive check that it adds. Remove what is not necessary, and keep the behaviour the same. Use in the develop skill before the gates, or when the user says "deslop", "remove the slop", "too many comments", or "this reads like AI". Do not use it on code that the diff does not change, or to change behaviour (use `develop`).
---

# Removing slop from a change

**Scope.** This skill removes the comments, prose, and code that an agent adds
out of habit. It does not change behaviour. `develop` owns the comment rules
and [the smallest complete change](../develop/SKILL.md#the-smallest-complete-change).
This skill applies them to a finished diff, and owns the prose budgets.

## Skill Invocation

`/deslop` (the working tree against `origin/HEAD`), or `/deslop <range>`.

## Process

1. **Set the range.** The default is `origin/HEAD...HEAD`, plus the staged,
   unstaged, and untracked changes. Examine only the lines that the range
   adds.
2. **Lock the behaviour.** Run `make test-unit` (`run-tests`), and record the
   result. If it is red, stop: slop removal on a red tree hides the cause.
   Skip this step for a Markdown-only change.
3. **Read each changed file in full.** A comment is slop or not by comparison
   with the file around it.
4. **Do the passes below in order, one at a time.**
5. **Outside `develop`, run `make lint` and `make test-unit` again** after
   passes 3–5 change code. If a gate becomes red, revert that pass. Do not fix
   forward. Inside `develop`, its step 8 runs the gates.
6. **Report in the chat:** each removal, one line each
   (`path:line — what; why`), and the gate results.

## The passes

### 1. Comments: each added comment is slop until it passes three tests

Keep an added comment only if it passes **all** three:

1. **Durable.** It is correct for a reader with no diff, in six months. It
   fails if it tells the change: what moved, the old name, "now", "no
   longer", "used to", "instead of", or a review reference.
2. **Not redundant.** It fails if it repeats the name, the type, or the next
   line.
3. **Load-bearing.** Without it, a competent reader gets a wrong idea. It
   tells a *why* that the code does not show: an invariant, a limit of an
   external system, a deliberate deviation, or a cost. A `///` on a public
   item can also tell what the item is (`develop` → "Comments"). "Useful
   context" fails.

If the reason to keep a comment is longer than the comment, or you are not
sure, remove it. Always remove:

- section dividers and block labels (`// --- Helpers ---`, `// Tests`);
- a `///` on a private item that repeats its name or signature;
- a `//!` that repeats the file name;
- `// SAFETY:` or `reason = "…"` text that does not give the real reason;
- a `TODO` or `FIXME` that nobody asked for (a known limit uses the
  `shortcut:` shape from `develop`);
- words that tell the reader how to feel: "simply", "just", "note that",
  "importantly", "robust", "elegant".

### 2. Prose: commit message, PR description, docs, guidance, and test failure messages

The prose follows `AGENTS.md` → "Writing". Also:

- **One owner for each fact.** Write a fact once, and link to its owner from
  elsewhere. Remove a copy of a rule that `AGENTS.md`, a skill, or the code
  owns.
- **Budgets.** A file stays under its budget in words (`wc -w`). A reviewer
  enforces it:

  | file | budget |
  |---|---|
  | `README.md` | 900 |
  | `AGENTS.md` | 2,500 |
  | `crates/*/AGENTS.md` | 1,200 |
  | a skill or an agent file | 2,000 |
  | a page of the Strands docs site (`docs/site-manifest.json`), except `commands.md` and `configuration.md` | none: a guide may explain at length, but each fact keeps one owner |
  | an entry in `docs/design/decisions.md` / a tenet in `docs/design/product.md` | 120 (`kd` → "The bar") |

- **Public repository.** No internal host names, account IDs other than
  `123456789012`, aliases, personal names, dates of internal decisions, or
  links to private notes.
- Remove an opening that announces the content ("This change…", "Here
  is…"). Start with the fact.
- Remove contrast frames ("not X, but Y", "X, not just Y"). Write Y. Keep the
  frame when X is a real alternative that the text must name, as in a
  `decisions.md` entry or a rule in `AGENTS.md`.
- Replace a group of three with the one item that does the work.
- Remove words with no data ("significant", "various", "comprehensive",
  "seamless", "leverage", "ensure", "robust", "in order to") and adverbs with
  no fact ("simply", "really", "properly", "correctly", "honestly").
- Replace an em dash in a sentence with a period or a colon.
- Give each claim a test, a number, or a path, or remove it.

### 3. Abstractions with one user

Inline a function, trait, newtype, generic parameter, or builder that the diff
adds and that has one caller, if the inline code is shorter and as easy to
read. Do not inline across a crate boundary or an owner from `AGENTS.md` →
"Crates". Do not inline a function that keeps its caller under the line limit
(`develop` → the lint table), or one that a split by job made.

### 4. Defensive code for a case that cannot occur

Remove a check that the type system or an earlier check already makes true:
an `is_empty()` guard before a loop, a second validation of a parsed value,
or an `Option` for a value that is always present. **Keep each check on
untrusted input** (`develop` → "Untrusted input gives an error, not a panic").
If you are not sure that the case cannot occur, keep the check.

### 5. Rust habits

- a `.clone()` that the borrow checker does not need;
- `Box<dyn Error>`, `anyhow`, or a `String` error where the crate has a typed
  error;
- a `_ => unreachable!()` or catch-all arm that hides a new variant: name the
  variants;
- an explicit type that inference gives, when it does not help the reader;
- `tracing::` events that the diff added only to debug.

## Rules

- **Do not change behaviour.** If a removal changes what the code does, it is
  not slop. Revert it, and tell the user.
- **Examine only what the diff adds.** Tell the user about older slop. Do not
  remove it (`develop` → "Scope").
- **Do not remove a test, or a line that a test asserts.**
