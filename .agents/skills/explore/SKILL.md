---
name: explore
description: Examine one Stash topic in depth. Use parallel read-only subagents, one for each facet, and write the findings to local exploration notes. Use this skill before a change that is not small, or when the user asks "how does X work end to end", "where does Y happen", or "what would break if we changed Z". Do not use it to make the change (use `develop`) or to review a diff (use `run-code-review`).
---

# Exploring Stash

**Scope.** This skill does research only: it follows the code paths, and
writes what is true, with evidence. An exploration gives data for a decision.
The user makes the decision.

The output goes to `.agents/explorations/YYYY-MM-DD/<topic-slug>/`, which git
ignores. **No committed file links to an exploration note**, because the link
fails in other clones.

## Skill Invocation

`/explore <topic>`, for example `/explore what holds daemon.lock and for how long`.

## Process

1. **Find what already gives the answer.** Read `AGENTS.md` first. It can be
   old, so treat each claim in it, and in an old note, as a lead to check in
   the code. Search the notes:
   `grep -ril '<term>' .agents/explorations/ 2>/dev/null`.
2. **Select 3–6 facets** that you can examine independently. Fewer are too
   shallow; more give each one too little attention. Include the code path;
   the data and state that it changes; the concurrency and failure paths; the
   tests that pin it; and at least one **connections** facet (CLI ↔ control
   socket ↔ daemon ↔ projection ↔ backends ↔ sync). Show each facet in one
   line, ask the user if you can start, and wait.
3. **Start one read-only subagent for each facet**, all in one message, so
   that they run in parallel. Put the template below in each prompt, because
   a subagent does not see this conversation.
4. **Combine the reports.** Name the themes in more than one facet. Where two
   reports disagree, read the code to find which is correct. Sort the
   findings by importance to the goal of the user.
5. **Write the notes:** one `<facet>.exp.md` for each facet, then
   `overview.exp.md`.
6. **Report in the chat:** the path to `overview.exp.md`, the three most
   important findings, and the open questions. Then stop.

### Subagent prompt template

```
You examine the Stash Rust workspace at <absolute repo path>.
Topic: <topic>. Facet: "<facet>".

Read AGENTS.md first. It can be old. Treat each claim in it as a lead: check
it in the code, and report each place where the two disagree.

## Questions to answer
<2–3 specific questions>

## How
- Follow each call chain to its end. Read the implementations, not only the signatures.
- Read the tests for this path. A test name is a claim: read its body. Tell
  which behaviours no test pins.
- Record the locks held, the tasks started, the errors ignored, and the inputs trusted.

## Report
1. Summary (2–3 sentences)
2. Findings, each with a file:line and the code that shows it
3. A mermaid diagram of the flow or structure
4. Observations: patterns, risks, surprises

Tag each finding `read` (you read the line) or `inferred`. Write in ASD-STE100
Simplified Technical English: one idea per sentence, common words, active
voice. Do not write or edit a file.
```

## Note shapes

`overview.exp.md`:

```markdown
# {Topic} — exploration overview

> Explored YYYY-MM-DD at <commit sha>

## TL;DR
3–5 bullets.

## Facets
| Facet | Key finding | Note |
|---|---|---|

## Cross-cutting themes
## Risks and opportunities
## Open questions
```

`<facet>.exp.md`: a Summary, Findings with `path:line` and snippets, one flow
diagram, and Observations.

## Rules

- **Each claim has evidence:** a `path:line`, a snippet, or a command and its
  output. Mark a fact that you concluded, and did not read, as inferred.
- **Record the commit sha**, so that a reader knows which tree the note was
  true for.
- **The code and its tests are the authority.** If `AGENTS.md` and the code
  disagree, report it. Do not edit either to make them agree.
- **Mermaid: put each edge label in quotes** (`A -->|"create(name)"| B`). The
  parser fails on a bare label that contains `(` or `|`.
- Name each file for its facet, in kebab case: `drain-and-teardown.exp.md`,
  not `part-1.exp.md`.
