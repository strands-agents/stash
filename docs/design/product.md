# Product tenets

These tenets say what Stash is for and where it stops. Each one is true for any
implementation of Stash. Each decision in [decisions.md](decisions.md) must agree
with them.

> **A maintainer owns this file.** If code and a tenet disagree, that is a
> defect, and a maintainer decides which one changes. A contributor or an agent
> never edits a tenet to match the code.

<a id="the-goal-is-better-context-for-less"></a>
### The goal is better context for an agent, at a lower cost

Stash gives an agent the context that it needs with fewer tokens, fewer remote
calls, and less cost than an agent that calls each source itself. A feature that
adds tokens or remote calls must show that the agent gets more from it than it
costs, for each turn, each session, and each mount start. A feature that does
not improve this goal is not added. Each search goes to the source, also a
repeated one, because Stash keeps no copy of search results.

<a id="agents-already-know-files"></a>
### Agents work through file semantics, because agents are good at files

An agent already knows `ls`, `cat`, `grep`, and paths. Stash shows context as
files, so the agent needs no new tool schema to read it. A set of MCP tools for
each source lost, because each tool costs context. A mount is a bounded working
set, not a full copy. An agent writes a note only through `stash note save` (or
the `save_note` tool of `stash mcp`), which checks each note before it exists.
**Cost:** each source needs a projection to a tree. A query that does not fit a
path goes through `search`. A path that the agent saw can stop existing.

<a id="a-projection-not-a-data-store"></a>
### Stash projects existing sources as files, and everything under `/local` is local to the host

A mount is a view of existing sources. Each source keeps its records, their
retention, and the record of truth. Cached records are disposable. Under
`/local`, Stash keeps the notes of the mount. The file is the note: Stash keeps
no other copy. A copy of a note goes to a source only when that source opts in.
A second kind of record under `/local` needs a new Product decision. Stash also keeps its working state: the search log, unsent
writes, and recent turns of attached sessions.
**Cost:** a note that no source keeps has one copy. Until a write lands, the
queue is its only copy.

<a id="stash-projects-the-access-it-has"></a>
<a id="access-control-belongs-to-the-backing-stores"></a>
### Stash projects the access that it has, and it is not a governance layer

A mount shows what its credentials can read, and its notes. Fine-grained access
control and shared context belong to the sources. The config narrows
what a mount fetches; it is not a security boundary. Stash writes the files of
a mount read-only on the host, and a copy of a note gets the access control of
its source. A second access model
lost, because it makes the boundary harder to reason about.
**Cost:** the operator gives a mount only the credentials that its agents may
use, and keeps the mount point from other users. Each agent that reads the
mount point sees it all.

<a id="one-interface-for-every-harness"></a>
### One interface for each harness, as far as possible

Each harness reads the same tree with the same file operations, and each source
appears through the same interface. A harness-specific feature is added only
where no common mechanism exists, such as where a harness keeps its hooks. A
separate integration for each harness or source lost, because each one adds a
surface to keep in step.
**Cost:** a feature that only one harness can use is an exception.

<a id="platform-agnostic-where-possible"></a>
### Stash is platform agnostic, as far as possible

Stash aims to run on each platform that agents run on, with the same behaviour
for a mount. New platform-specific code goes behind the path layer.
**Cost:** a feature that only one platform supports needs a fallback, or it does
not go in.

<a id="the-main-agent-writes-each-note"></a>
### Stash calls no model: the main agent writes each note

Stash decides when a note is due. It asks the main agent to write the note, in
the agent's own session, and then it checks and keeps the note. A model call
from Stash, a sub-agent, or a headless run lost. Each one needs its own model
credentials, has a different shape in each harness, or runs where the user
cannot see it.
**Cost:** each note costs one step of the main model, and the agent can skip a
request. Note requests stay opt-in (`[extraction]`) until a measurement shows
that the notes are worth that cost.

<a id="stash-changes-only-what-it-wrote"></a>
### Stash changes only what it wrote

Stash changes or removes a file, or text in a harness file, only while it is
still the bytes that Stash wrote. A file or an edit that someone else made is
theirs, and Stash leaves it. Stash also never discards a write that it has not
sent, unless a person tells it to. `delete --remove-data` is the one command
that removes what Stash did not write, and it says so first.
**Cost:** Stash keeps a record of each file and block that it wrote, and checks
it before each change.

<a id="a-failure-never-stops-the-agent"></a>
### A failure of Stash never stops the agent

A hook, a log, or a source that fails does not stop or block the turn of the
agent. The agent goes on without what Stash could not give, and the log says
why. A failure that stops the agent lost, because Stash serves the agent, and
the agent's work matters more than the context or the record that was lost.
**Cost:** a lost turn or a lost log line shows only in the log.
