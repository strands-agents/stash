# stash-core

Read the root `AGENTS.md` first. A defect here removes or changes the files of
the user, so read this file before each change to `disk`, `write`, `search`, or
`hydrate`.

## Modules

The functions keep no state: the serving task of the mount owns its `Index`.

- `sources` makes each call to a source.
- `index` keeps which file holds which record, what fits the byte budget, when
  a record is fetched again, and when a file expires.
- `hydrate`, `search`, `write`, and `read_detection` are the operations of a
  mount. `read_detection` finds which files of the mount each tool call of the
  agent read (`ReadDetector` and its strategies).
- `disk` writes each `Change` into the mount directory that `disk::claim` took.
- `paths::canonical` resolves a path that need not exist yet.

The hydration rules are in `crates/stash-daemon/AGENTS.md` ("Hydration").

## Invariants

- **Stash changes only the bytes that its manifest lists.** The manifest is
  `mounts/<name>/projection.json`, and the owner marker `.strands-stash` names
  the mount. A file that someone changed is not replaced or removed, and it
  leaves the manifest
  (`a_file_that_someone_changed_is_not_replaced_or_removed_and_leaves_the_manifest`).
  The one exception is `delete --remove-data`: `remove` removes the whole
  mount point, with each file that someone else made in it
  (`a_removal_takes_each_file_that_someone_else_made_and_follows_no_link_out_of_the_directory`).
  `claim` refuses a directory that is not empty and has no owner, and a
  directory that another mount owns
  (`a_directory_of_another_mount_is_refused_and_keeps_its_files`)
  ([why](../../docs/design/decisions.md#projection-ownership-is-durable)).
- **`None` in the lock of the `Index` is a mount that stopped.** Each write
  takes the lock and returns `STOPPED` for `None`, so no write reaches a mount
  after its stop. The daemon takes the `Index` at a stop
  (`crates/stash-daemon/AGENTS.md`).
- **The `Index` does no IO.** A write puts its files on disk, then changes the
  `Index`, so the `Index` holds only files that exist. Each function returns
  after its files are on disk.
- **A search writes its hits before it returns their paths.** A hit that someone
  removed is written again
  (`a_search_writes_again_a_removed_file_that_it_finds_and_reports_its_path`).
- **A restart keeps what the manifest still holds** (`hydrate::fetch`,
  `disk::restore`). A source with kept records is not fetched; only a source
  with a refresh interval fetches again. A record that expired during the stop
  is not kept. An owned file that someone removed leaves the manifest and does
  not come back. So a record removed at the backend during the stop stays until a
  refresh, and a new backend record does not show by listing. No test pins
  this.
- **The byte budget bounds the mount**
  ([why](../../docs/design/decisions.md#the-cache-budget-bounds-the-mount)).
