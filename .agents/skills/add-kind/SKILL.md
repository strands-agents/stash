---
name: add-kind
description: Add a kind of source to Stash, or a connector of an AgentCore Gateway target, from its config table to the `sources!` list. Use when a user asks to mount a new store or a new Gateway tool. Not for a change to a kind that exists (`develop`).
---

# Adding a kind of source

**Scope.** A *kind* is one type of store that a source reads, for example
`agentcore-memory` or `gateway.web-search`. This skill gives the parts of a new
kind and where each goes. Use `develop` for the order of work, the gates, and
the review, with this skill as the scope.

## Skill Invocation

`/add-kind <the store>`, for example `/add-kind S3 buckets, listed and read`.

## Before you start

**Get the approval first** (`develop` step 3): a kind adds config keys, which
are on the STOP table. A `ready` issue whose `### Interfaces` names these is
the approval, or else the user's answer to them:

1. the kind: `kind = "s3"` in a `[sources.<name>]` table, or `kind =
   "gateway.jira"` for a Gateway connector;
2. its keys, and which are required;
3. its capabilities: list, get, search, ingest (write-back), and invoke (tool
   calls).

A Gateway connector is a module of `crates/backends/gateway`. For another
store, ask the user where it goes. Propose a new crate under
`crates/backends/` only with the reason that an existing crate cannot hold it.

## The parts of a kind

### 1. The config type

Declare the kind's whole table with `source_config!`. It adds the keys of
every source (`description`, `refresh_interval_seconds`,
`expiry_interval_seconds`) and `deny_unknown_fields`, so serde refuses an
unknown key at its line
(`a_kind_config_has_the_keys_of_every_source_and_refuses_an_unknown_one_at_its_line`).
Do not use `#[serde(flatten)]`: it loses the line of an error, and
`deny_unknown_fields` does not work through it.

```rust
stash_backend::source_config! {
    /// An S3 bucket, and the objects below one prefix.
    pub struct S3Config {
        /// The bucket to show.
        #[schemars(title = "Bucket")]
        pub bucket: NonBlank,
        /// Show only the keys below this prefix. With none, the whole bucket shows.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(title = "Prefix", extend("x-advanced" = true))]
        pub prefix: Option<NonBlank>,
    }
}
```

- **A family adds its keys.** `struct X: gateway { … }` adds the keys of a
  Gateway target and implements `GatewayKeys`. `struct X: memory { … }` adds
  `write` and `prefetch` and implements `MemoryKeys`; a memory kind uses it.
- **Each optional key skips `None` when it serializes**, as in `McpConfig`.
  `stash configure` writes the table back through JSON, and a `null` fails.
- **The schema gives the questions** of `stash configure` (`schema::fields`).
  The doc comment is the help text, and `title` is the label. `x-advanced`
  puts a key behind "Customize this source". `x-suggested` names the variant
  that the form selects first, as the `auth` of the memory and Gateway kinds
  does.
- **Use a type that checks its value when serde reads it**: `NonBlank`,
  `Target`, `AwsCredentials`, or a type of the kind such as `MemoryArn`. Then
  the error names the line, and `stash configure` names the key path
  (`KeyError::path`).
- Put a check of more than one key in `Source::validate_config`, as
  `AgentCoreMemory` does for the namespaces.

### 2. The records and their templates

A record is one object of the store. `list`, `get`, and `search` return
`Box<dyn FileProjection>`, so one source can return records of more than one
type (`one_source_lists_records_of_two_types_each_with_its_own_templates`).

```rust
/// One object of the bucket.
#[derive(Serialize)]
pub struct S3Object { key: String, text: String }

static S3_OBJECT: Templates = Templates::new(
    include_str!("../templates/s3/object.md.j2"),
    Templates::PREVIEW_FROM_BODY,
);

impl FileProjection for S3Object {
    fn templates(&self) -> &'static Templates { &S3_OBJECT }
    fn id(&self) -> &str { &self.key }
    fn file_name(&self) -> Result<FileName> { dated_name(None, &self.key) }
}
```

- The templates read the serialized fields, plus `id`, `created_at`, and
  `updated_at` (from the `FileProjection` methods) and `fetched_at`.
- `templates` returns a `static`, parsed when the first record of the type
  becomes a file. A syntax error, or a field that the record lacks, fails each
  render and names the template
  (`a_template_with_a_syntax_error_fails_each_render_and_names_the_template`).
- `id` is the same for the same object in each call, and the file keeps it. So
  a body template must not read a field of one search, such as a rank
  (`a_passage_body_does_not_change_with_its_rank`). `gateway.aws-context` is
  the exception: its file is the answer to one query on one day, and a repeat
  replaces it.
- A filter that only the kind's templates need goes in
  `Templates::with_filters`. It moves to the shared list of `render` when a
  second kind needs it
  ([why](../../../docs/design/decisions.md#a-kind-turns-a-response-into-data)).
- `file_name` is the kind's choice, with any extension. `dated_name` makes
  `<date>__<slug>.md`, as each record kind except `gateway.aws-context` uses.
  That kind keeps one folder for each day: `day_folder_name` gives `<date>/`
  and `<slug>.<ext>`.
- Give lowercase names. Two names that differ only by case collide on a disk
  that ignores case, so the index takes them as one
  (`a_path_that_differs_from_a_taken_one_only_by_case_is_taken_until_that_file_leaves`).
  A second record with the same name in one folder gets `__` and 16 hex
  characters of the sha256 of its id before the extension (`render::entry`).
- `dir` is the folder below the source root, a `BackendDirPath`. Parse it when
  you make the record, and return `Malformed` for one that is not a path
  (`a_namespace_that_cannot_be_a_folder_is_malformed_and_named`).
- Keep the templates in the crate's `templates/` folder; a Gateway connector
  uses its own, such as `templates/web-search/`.
  `Templates::PREVIEW_FROM_BODY` is the first lines of the body.

### 3. The `Source` impl and the capabilities

```rust
impl Source for S3 {
    type Config = S3Config;
    const CAPABILITIES: CapabilitySet<Self> = CapabilitySet::new().list().get();

    async fn init(config: S3Config, clients: &SharedClients) -> Result<Self> { … }
}

impl Lists for S3 {
    async fn list(&self, request: &ListRequest) -> Result<Page<Box<dyn FileProjection>>> {
        Ok(self.page_of_objects(request).await?.boxed())
    }
}
impl Gets for S3 { … }
```

- `Page::boxed` and `Scored::boxed` box the records of one type.
- `init` gets the clients that the sources of a mount share from
  `SharedClients` (`aws`, `rest`, `mcp`). **It calls the store only for what
  the source must know before it serves**, such as the tools of an MCP server
  (`McpTarget::discover`). Then a mount starts while the store is down.
- Declare each capability trait that the kind implements in `CAPABILITIES`.
  The compiler refuses `.list()` without `impl Lists`, but not `impl Lists`
  without `.list()`, and then `Mounted` never calls `list`. Compare the line
  with the impls.
- **Do not retry.** `Mounted` retries what `BackendErrorKind::is_transient`
  accepts (`a_terminal_failure_is_not_retried`). Map each store error to its
  `BackendErrorKind`; for an HTTP status, use `BackendError::from_status`.
- A retry sends the same item again, so `Ingests::ingest` sends the
  `token_for` of the item and of where it writes (the memory and the actor),
  and the store keeps one copy.
- `Ingests::destination` gives the config keys that pick the store, plus the
  actor or the namespace. `None` says that the source does not write that
  `WriteBack`; the registry asks it before the source starts. Across
  `stash update`, a destination that changes sends the queued writes of a kind
  to the new place, and puts its failed writes in `dequeued/`.
- A kind that calls tools implements `Invokes`, as `Mcp` does:
  `Invokes::tools` gives each descriptor and `Invokes::invoke` one answer as
  an `InvokeResult`. A kind with no layout of its own gives `project` of the
  answer, the `_tools_results/` folder. `Mounted` names the `_tools` files,
  makes the folder of each call (also a failed one), and ends a call at
  `MAX_CALL_DURATION`. To give an answer files of its own, the kind gives its
  own `ProjectedRecord`s: a `FileProjection`, as a search gives, a
  `Presentation`, and a `RecordRole`
  (`a_kinds_own_layout_takes_the_place_of_the_results_folder_and_keeps_the_summary`).
  The presentation only chooses how the output of the call shows the file:
  `Inline` prints it whole, `Preview` prints its path and preview, and
  `Reference` counts it in its top folder
  (`each_file_of_a_laid_out_call_prints_as_its_presentation_says_in_any_order`).
  The mount places them as records: a record that it holds keeps its file, and
  a kind with `get` refreshes them
  (`a_laid_out_record_of_a_placed_record_takes_its_file_and_refreshes_as_a_record`).
  A record can also be a one-time snapshot (`FileProjection::lifecycle`
  returns `RecordLifecycle::Snapshot`): no
  refresh fetches it again
  (`a_laid_out_snapshot_is_placed_and_no_refresh_fetches_it`).
- **A memory kind returns `MemoryEntry`**, with its shared templates. Put what
  else the store keeps in `metadata`. Mark a kind `memory` in `sources!` only
  when it is the user's own memory: `attach` searches each such kind with the
  workspace text (`warms_from_workspace`).
- `source_description` gives the kind's facts for `_sources/<name>.md`, such
  as the ARN. `SourcePage::render` adds the name, the description, the kind,
  and the path.
- `hydration_plan` gives what the mount loads at start; the default loads
  nothing. Each listing or search in it is a remote call at each start. Add one
  only when the agent gets more than it costs
  ([why](../../../docs/design/product.md#the-goal-is-better-context-for-less);
  `crates/stash-daemon/AGENTS.md` → "Hydration").

### 4. The tests

Test each declared capability against `stash_backend::stub::StubEndpoint`,
which serves a store's responses over HTTP or MCP, as the tests of
`backends/gateway` do. Test the templates of each record type with
`stash_backend::testing::render`, which makes the file that `Mounted` makes.

### 5. The registration

Add one line to `sources!` in `crates/stash-config/src/sources.rs`. Mark a
Gateway connector `gateway`, so that `check` refuses an endpoint that does not
resolve (`each_gateway_kind_refuses_an_endpoint_with_no_region`). Mark a
memory kind `memory`, so the list does not compile unless its config has the
`MemoryKeys`:

```rust
sources! {
    memory "agentcore-memory" => AgentCoreMemory,
    "s3" => S3,
    gateway "gateway.web-search" => WebSearch,
    …
}
```

The macro makes the config enum, the schema of a `[sources.<name>]` table, and
`visit`, through which the daemon creates each source. A new crate also needs,
as `crates/backends/agentcore-memory/Cargo.toml` has:

- a workspace member in `Cargo.toml`, and a dependency of `stash-config`;
- `[lints] workspace = true`;
- `serde = { workspace = true }`, because `source_config!` derives by the path
  `::serde`. If no other code names `serde`, add it to
  `[package.metadata.cargo-machete] ignored`, as
  `crates/backends/mcp/Cargo.toml` does;
- the dev-dependency `stash-backend = { workspace = true, features =
  ["testing"] }`.

### 6. The docs and the examples

- Add a row to the "Sources" table in `README.md`, and a source of the kind to
  `examples/configs/config.full.toml`, which shows each kind and key
  (`the_full_example_has_each_kind`; `crates/stash-config/AGENTS.md` → "When a
  config key changes").
- In `docs/user/configuration.md`, add the kind to the table under "Sources",
  and a section with an example table and a table of its keys.
- Add the config type to `AGENTS.md` → "User documentation", as a follow-up
  edit.

## A Gateway connector

A connector calls one tool of a Gateway target for each search, over the
Model Context Protocol (MCP), with the helpers of
`crates/backends/gateway/src/target.rs`:

| helper | use |
|---|---|
| `source_config! { struct X: gateway { … } }` | the endpoint keys, `target`, `protocol_version` (`GatewayKeys`), and the connector's keys |
| `McpTarget::init` | the target and the tool of each search, named without the `<target>___` prefix. A target that cannot list its tools, or lacks that tool, fails to start (`a_target_without_the_tool_of_its_search_fails_to_start_and_calls_nothing`) |
| `McpTarget::search` | call that tool; a `wait` lets its answer come after the client's timeout |
| `decode::<T>` | the tool's result as `T` |
| `text_only` | the query text; `Unsupported` for a folder or a filter |
| `McpTarget::source_description` | the `source_description` text |
| `McpTarget::tools`, `invoke` | the other tools of the target (`each_discovered_tool_is_named_without_its_target_prefix`), for `Invokes` |

- **Call `text_only` first in `search`**: a tool takes only text. Test it as
  `a_search_with_a_folder_or_a_filter_is_unsupported` in `web_search.rs` does,
  with `target::tests::refuses_a_folder_and_a_filter`.
- Give each result the `stash_backend::content_id` of its content, so the same
  content has the same id in each search.
- A result with no date of its own is dated by the search, as
  `WebResult::found_at` is.
