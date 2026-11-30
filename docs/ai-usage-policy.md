# AI usage policy

This policy tells contributors how to use AI tools when they work on Stash. It
applies to code, docs, issues, pull requests, and reviews in this repository.

We accept work that AI tools help to write. A human is responsible for it, and
it must meet the same quality bar as work that a human writes alone.

## Tenets

- **Disclosure.** Make it clear when an AI tool writes or responds. Say so in
  the text, or use the metadata of the platform, for example a GitHub label. An
  AI tool can review your writing. It must not speak for you.
- **Responsibility.** You are responsible for each line that an AI tool writes,
  and for each action that it takes. Do not approve generated code that you did
  not read. Be ready to explain why each line is correct. Give an agent only the
  permissions that its task needs, with deterministic limits on what it can run.
- **Communication.** People talk to people first. An AI tool can add to a
  discussion, but keep its part small and opt-in: few comments on a pull
  request, and long output in a collapsed section.
- **Quality.** AI-written work meets the same bar as other work, and reviewers
  reject work that does not. Keep each change small and easy to review.
- **Cost.** AI tools have a cost. If a script or a deterministic tool can do a
  task, use it instead of an AI tool.

## In this repository

- [AGENTS.md](../AGENTS.md) holds the rules that an AI agent follows in this
  repository. A human contributor follows the same gates and conventions.
- The [pull request template](../.github/PULL_REQUEST_TEMPLATE.md) asks you to
  confirm that you read every line of the change, including the lines that an
  AI tool wrote.
- Write the pull request description in your own words.
- If you are a new contributor, start small. Open an issue that explains the
  problem, then send one focused pull request.

## References

This policy uses ideas from these published policies:

- [Rust Foundation internal AI usage policy](https://rustfoundation.org/policy/internal-ai-usage-policy/)
- [Agent Governance Toolkit: autonomous contributions](https://github.com/microsoft/agent-governance-toolkit/blob/main/docs/policies/autonomous-contributions.md)
