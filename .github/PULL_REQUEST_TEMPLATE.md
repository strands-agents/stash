Closes #
<!-- Above: the issue that this pull request does. With no issue, remove the line (AGENTS.md → "Issues"). -->

## Why

<!-- For a reader who knows the product but not the code: what a user or an
agent hits today, and what it costs them. Two to four sentences. No module,
type, or file names. -->

## What changes

<!-- What a user or an agent sees after this merges, in one to five bullets.
Name a command, a flag, or a file only when a user sees it. -->

## How to review

<!-- Where to start, the one to three places that need judgement, and what is
safe to skim. -->

<details>
<summary>Technical notes</summary>

<!-- Only what the diff does not show: each decision with more than one real
answer, and each follow-up edit. Do not list the files. -->

</details>

### Interfaces

<!-- Each surface in the AGENTS.md "STOP" table that this change moves, with
the approval and the version bump. If no surface moves, write "None". -->

## Tests

<!-- Write the command and the result for each gate. Give the test that pins
each claim. -->

- `make lint`:
- `make test-unit`:
- End-to-end: <!-- the pass count, the fail count, and the `skipping:` count.
  If the user waived it, write "End-to-end not run: skipped at the user's request." -->
- Not run, and why:

## Deferred

<!-- Each follow-up that this change does not do, and why. If there is no
follow-up, write "None". -->

## Checklist

- [ ] I read every line of this change, including lines that an AI tool wrote, and I can explain why each line is correct.
- [ ] The change is one logical change. Unrelated work is in a different pull request.
- [ ] Each new test fails when I remove the fix.
- [ ] I did not remove, rename, or `#[ignore]` a test to make a suite pass.
- [ ] A new or edited entry in `docs/design/decisions.md` passes the bar in the `kd` skill. New prose stays within its word budget, and names no internal host, account, or person.
- [ ] If the change makes `README.md`, `docs/design/decisions.md`, or a fact in the agent guidance false, I fixed it in this pull request. If it disagrees with a tenet in `docs/design/product.md`, I told a maintainer.

----

By submitting this pull request, I confirm that you can use, modify, copy, and redistribute this contribution, under the terms of your choice.
