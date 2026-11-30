# User documentation

Rules for the pages under `docs/user/`. The root `AGENTS.md` → "User
documentation" says when a code change must update a page. This file says how
to write one. `docs/user/README.md` lists the pages for a human reader.

## Two kinds of page

| kind | pages | job |
|---|---|---|
| **Reference** | `commands.md`, `configuration.md`, `plugins.md` | The one owner of each command, flag, exit code, config key, default, and protocol field. Tables and short notes, no story. |
| **Site page** | every other page in `docs/site-manifest.json` | Teach a reader one task or one idea, with a working example. It explains, and links to the reference for each flag and key. |

A site page has no word ceiling (`deslop` → pass 2). It may explain at length,
but it never restates a reference table: it links to the anchor, for example
`[`stash update`](../commands.md#stash-update)`.

## The site

- `docs/site-manifest.json` publishes each page to the Strands docs site. Add,
  move, rename, or remove a page and its manifest entry in the same change.
- The `title` of an entry is the text of the page's `# ` line. The
  `description` is one sentence for search results. `nav.group` and
  `nav.order` place the page.
- Links are relative `.md` paths with an anchor, and each one resolves. Do not
  rename a heading that another page links to; grep `docs/` for `#<anchor>`
  first.
- This file and `docs/user/README.md` are not in the manifest, so the site does
  not publish them.

## The shape of a site page

Each page opens with one paragraph: what the reader gets, and when to use it.
Then follow the pattern of the closest page in its group:

| page | sections |
|---|---|
| a capability | the problem, `## How Stash does it`, `## Try it`, `## Next steps` |
| a source | `## What the agent sees`, `## Configure it`, the source's own sections, `## Related` |
| a harness (Claude Code, Codex, Kiro) | `## Before you start`, `## Attach`, the harness's own steps, `## Check it`, `## Next steps` |
| a walkthrough (Strands, Runtime, write a plugin) | `## Before you start`, numbered steps (`## 1. …`), `## Next steps` |
| a guide | the task in steps, then `## Next steps` or `## Related` |

## Voice

Site pages use the plain-English voice of `README.md`, not Simplified Technical
English. Write to the reader as "you", in the present tense. A contraction is
fine. Explain a Stash term the first time a page uses it, because a reader can
land on any page from search.

## Examples

Use the one running example, so the pages read as one story:

- the mount `ops`, at `/tmp/ops-context`, created from `stash.toml`;
- the sources `incidents` (AgentCore Memory), `runbooks` (a knowledge base), and
  `ticketing` (an MCP server at `https://tickets.example.com/mcp`);
- the incident `INC-4412`;
- placeholders `REPLACE-ME`, the account `123456789012`, and `example.com`
  hosts.

Each command and config block must work as written. Check each flag and key
against `crates/stash-cli/src/args.rs` and the config types, as the reference
pages do.

## What a site page never holds

- Internal mechanics that a user does not act on: actors, cursors, journals.
  The design is in `docs/design/`.
- History: "since the last release", "it used to", or a rename. Say what is true now. One
  exception: an upgrade step that a user must take.
- Anything that the public-repository rule forbids (`deslop` → pass 2).
