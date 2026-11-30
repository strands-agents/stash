# stash-config

Read the root `AGENTS.md` first. Config keys are on the STOP table.

This crate holds config parsing, templates, the one list of kinds (the
`sources!` macro in `sources`), and `schema` (the questions that
`stash configure` asks for a kind). `update` makes the plan of `stash update`
from the stored config to a new one, and reads no file, so the CLI and the
daemon make the same plan.

## When a config key changes

After the approval (STOP table) for a key that is added, renamed, removed, or
given a new type, the same pull request updates:

- `examples/configs/config.full.toml`, which shows each key and each kind.
  `the_full_example_has_each_kind` and `the_shipped_example_configs_parse` read
  it, so a missing kind or a stale key fails the unit suite;
- the docs and the schema (root `AGENTS.md` → "User documentation").

## Keys rejected by name

`hint` in `src/error.rs` rejects `[local]` by name, because each mount has the
local store (`a_config_with_a_local_table_gets_the_unknown_key_error`).

## Templates

- **A template is text until its last value.** No code reads it into the
  config's types: `check_create` checks only its TOML, its variables, and its
  mount point, and the last `bind` checks the rest. Until the mount starts, a
  re-bind replaces a value; then a different value is rejected. `bind` in the
  daemon applies this.
- A config has at most `MAX_TEMPLATED_VALUES` (10) distinct variables.
- Outside AgentCore Runtime, the mount point is required and cannot be
  templated. `mount_point_of` refuses a template, in the CLI (`check_create`)
  and in the daemon. Runtime ignores an authored mount point and derives the
  effective path from the session.
- AgentCore Runtime does not add implicit config bindings. If a config declares
  `${sessionId}`, `create --session-id` supplies it through the same bind as
  any other variable.
  ([why](../../docs/design/decisions.md#template-variables-are-bound-once))
