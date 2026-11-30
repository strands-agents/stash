# stash-backend

Read the root `AGENTS.md` first. To add a kind, use the `add-kind` skill.

This crate holds `Source`, its capability traits, `Mounted`, and `AnySource`.
It is the one owner of:

- the config struct of a kind (`source_config!`);
- the HTTP status map (`BackendError::from_status`);
- where a credential may go (`may_carry_credential`);
- the environment of each child process (`stdio`);
- what the agent sees of a result or a listing (`shown`);
- file names and templates (`render`).

## Invariants

- **A credential goes only over https, or plain http to the loopback**
  (`may_carry_credential`,
  `a_scheme_other_than_https_carries_no_credential_and_http_only_to_the_loopback`).
  Do not add a second check.
- **`Mounted` retries a read and an ingest, never a tool call.** A tool call can
  change data, so a retry could run it twice
  (`a_tool_call_is_not_retried_after_a_transient_failure`).
- **A `request` span is one request that left the process.** A request that could
  not be signed ends its span as unsent
  (`a_request_that_could_not_be_signed_never_left_and_ends_its_span_as_unsent`).
- **A child process gets only the variables that it inherits, and its own
  `env`** (`stdio`), so a credential of the daemon does not leak to it
  (`a_local_server_gets_only_the_inherited_variables_and_its_own_env`).
- **The CLI prints `shown` and the daemon counts it**, so a change to `shown`
  changes both.
- Unit tests use `stub::StubEndpoint` as the backend.
