---
name: kd
description: Examine one key decision for Stash. Test it against the bar, find the real options, weigh each with its best case, and write a recommendation with its cost in a local draft. When the user decides, add or rewrite one entry in docs/design/decisions.md, or a tenet that the user approves in docs/design/product.md. Use for "should we do A or B", "which X should we use", "what are the tradeoffs of …", before a change to a surface in the AGENTS.md STOP table, or when develop finds a choice with more than one real answer. Do not use it for research with no decision (use `explore`) or to make the change (use `develop`).
---

# Key decisions

**Scope.** This skill examines **one** decision, and recommends an answer with
its cost. The user decides. `decision-critic`
([`.agents/agents/decision-critic.md`](../../agents/decision-critic.md)) audits
the draft in a new context.

| output | location | committed |
|---|---|---|
| the analysis: options, criteria, evidence, recommendation | `.agents/explorations/YYYY-MM-DD/kd-<slug>.md` | no, git ignores it |
| the decided entry | one entry in `docs/design/decisions.md`, or one tenet in `docs/design/product.md` | yes, after the user decides |

## Skill Invocation

`/kd <the decision>`, for example
`/kd should two names for one directory key one mount`.

## The bar

### Which file

| file | holds | who changes it |
|---|---|---|
| `docs/design/product.md` | **Product tenets**: what Stash is for, its scope, and what it will not do. A tenet is true for any implementation. | the user only. An agent proposes a tenet. It never edits one to match the code. |
| `docs/design/decisions.md` | **Development decisions**: architecture choices that constrain future code. | `kd`, after the user decides. A code change edits an entry only when its statement or its cost becomes false. |

The test: "If we rewrote Stash from zero in another language, is this still
true?" Yes: a product tenet. No: a development decision.

### The four tests

An entry stays only if **all four** are true:

1. **A real alternative.** A competent contributor, new to the code, could
   pick another option and think it correct. An obvious answer is not a
   decision.
2. **It constrains future changes.** It reaches past one function or one pull
   request: an on-disk format, a process boundary, a STOP-table surface, an
   invariant, or a rule that many crates obey.
3. **The code cannot say it.** The code, a test name, and a one-line comment
   at the owner cannot hold the reason. If one comment can hold it, put it
   there.
4. **Someone accepted a cost.** It names a limit, a risk, or a thing that a
   contributor must not do.

### Not a decision

Cut it, or move it to a code comment, a test, or the user docs:

- a step-by-step description of how a feature works;
- a list of behaviours with their test names;
- a UI or output-format detail (what `status` prints, a file-name rule),
  unless it is a STOP-table surface with a reason that is not obvious;
- a history: who decided, when, an issue or PR number, an eval run;
- a fact that one test already pins and that nobody would contest.

### The entry shape

```markdown
<a id="{stable-slug}"></a>
### {The decision, as a statement. Never a question.}

{1–2 sentences: what is true, and the mechanism or type that holds it.}
{1 sentence: the strongest alternative, and why it lost.}
**Cost:** {1–2 sentences: the limit, the risk, or the thing not to do.}
```

- The body of a decision or a tenet has **120 words or fewer**.
- **At most one test name**, and only if it pins the statement itself. Make
  sure that it exists: `git grep -n 'fn {name}'`. A made-up name is worse than
  none.
- **No dates, names, issue or PR numbers, eval results, status, "Updated"
  note, or "the user decided".**
- **No step-by-step mechanics and no lists of edge cases.** The code owns the
  behaviour. The entry owns the reason.
- **The slug** is a short kebab-case form of the statement. It is permanent.
  Code cites it as `docs/design/decisions.md#{slug}`.
- **Put the entry under the heading that owns its area.** Read three entries
  near it first.

## Process

1. **Find what already answers it.** If the decision has an issue, mark it as
   `issue` → "Owner comments" says, unless `pm` started you. Search
   `docs/design/decisions.md` and `docs/design/product.md` by topic, not by
   words. If an entry answers the question, this run answers that entry
   [again](#answering-an-entry-again). Read `AGENTS.md`, and search the notes:
   `grep -ril '<term>' .agents/explorations/ 2>/dev/null`.
2. **Frame the question.** First run [the four tests](#the-four-tests). If one
   fails, tell the user "not a key decision", and name the test. Say where the
   reason goes instead: a one-line code comment at the owner, a test name, or
   the user docs. Then stop. Otherwise, tell what must be decided and why it
   is difficult. If the question moves a STOP-table surface, name what breaks
   for each option. If an option contradicts a tenet in `product.md`, name the
   tenet. Only the user changes a tenet, so the draft asks for that change.
3. **Find the real options.** Find two to five. Each one is a thing that a
   person would build. Include the current state. Do not add an option that
   is made to lose.
4. **Weigh them.** Name the criteria that decide the question, and the option
   that wins each one. Give each rejected option its best case. Read the code
   or measure to support a claim. Tell which part a constraint forces and
   which part is a choice.
5. **Write the draft** in the [draft shape](#the-draft), with status
   `Proposed`.
6. **Send `decision-critic`** as a subagent, with the path of the draft only.
   Do not give it your opinion. Fix each `BLOCKER`, or tell the user why not.
7. **Report in the chat:** the recommendation in one line, its cost, the path
   of the draft, and the verdict of the critic. Then stop and wait.
8. **Write the entry only when the user says that the decision is made.** Set
   the draft to `Decided`. Write the entry in [the entry
   shape](#the-entry-shape). For a tenet, write in `product.md` only the text
   that the user approved. Run `deslop` pass 2 on it, and report its anchor.

## The draft

The draft holds the argument, at the length that the analysis needs.

```markdown
# {The question}

> Examined YYYY-MM-DD at <commit sha>

**Status:** Proposed | Decided YYYY-MM-DD
**Answers:** new | decisions.md#{anchor}

## Why this is difficult
## Options
## Criteria, and the option that wins each
## Evidence
## Recommendation, and its cost
```

## Answering an entry again

**Rewrite the entry so that it tells what is true now. Do not add a second
entry next to it.** A reader who must join an entry and its correction reads
the design incorrectly.

- **Keep the `<a id="…">` anchor**, also when the title changes. Code links to it.
- **Rewrite the title, the answer, and each cost that the change makes false.**
- **A removed entry:** point each link to its anchor at the entry that
  replaces it, or remove the link.
- **Add a new entry only for a new question.**

## Rules

- **One entry, one decision.**
- **An entry never links to the draft.** Git ignores drafts, so the link fails
  in other clones.
- **Give the answer, not the argument.** The argument stays in the draft.
- **Do not cite `file.rs:LINE`.** Name the symbol or the type.
- **The entry does not approve a STOP-table change.** The user approves it, and
  `develop` records the approval in the commit.
- The entry goes in its own pull request, or in the pull request of its change.
  `decisions.md` and `product.md` are not agent guidance.
