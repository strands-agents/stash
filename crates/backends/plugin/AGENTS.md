# backends/plugin

Read the root `AGENTS.md` first.

## Invariants

- **The plugin protocol is on the STOP table**, because programs that Stash
  does not build speak it. A change to it also changes
  `integrations/plugin-sdk/python` in the same pull request
  (`the_example_plugin_of_the_python_sdk_lists_gets_searches_and_ingests`, so
  the unit suite needs `python3`).
- **A store that a plugin can serve needs no new kind.** Ask the user before you
  use `add-kind` for it.
- **A plugin that exits is unavailable, and the next call starts it again**
  (`a_plugin_that_exits_is_unavailable_and_the_next_call_starts_it_again`). A
  new process that declares other capabilities is refused until the mount
  starts again.
- **`write.trajectory = {}` needs a plugin that ingests.** Otherwise the source fails at
  its start (`write_back_to_a_plugin_that_does_not_ingest_fails_at_start`).
- The limits of one plugin are `MAX_STEPS` and `MAX_STEP_RECORDS` (`lib.rs`) and
  `MAX_ANSWER_BYTES` (`client.rs`).
