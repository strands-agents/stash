# Releasing

Each package of the repository has a release workflow that a maintainer runs by
hand, on `main`. The workflows have the shape of the release workflows of the
other Strands repositories (`strands-agents/shell`, `strands-agents/box`, and
`strands-agents/harness-sdk`):

```text
scan → test → build → draft notes → approve → tag and release → upload → verify
```

| Workflow | Package | Tag |
|---|---|---|
| `release.yml` | the `stash` binaries, `@strands-agents/stash` on npm, and the `strands-stash` wheels | `v<version>` |
| `release-strands-stash-plugin-python.yml` | `strands-stash-plugin` on PyPI | `strands-stash-plugin-python-v<version>` |
| `release-strands-stash-memory-manager-python.yml` | `strands-stash-memory-manager` on PyPI | `strands-stash-memory-manager-python-v<version>` |
| `release-strands-stash-memory-manager-typescript.yml` | `@strands-agents/stash-memory-manager` on npm | `strands-stash-memory-manager-typescript-v<version>` |

No workflow runs on a pushed tag. The workflow creates the tag after the tests
and the approval, so a tag that a person pushes cannot upload a package.

## Cut a release

1. Run the workflow from the Actions tab, on `main`, with `dry_run` on. Give
   `version`, such as `0.2.0`, and leave `sha` empty for the head of `main`:

   ```sh
   gh workflow run release.yml --ref main -f version=0.2.0
   ```

2. When the run passes, read the release proposal in its summary. Download the
   artifacts, and install them as a user does (see [Dry run](#dry-run)).
3. Run the workflow again with `dry_run` off, and with `sha` set to the commit
   of the dry run, so the release is the commit that you checked:

   ```sh
   gh workflow run release.yml --ref main -f version=0.2.0 -f sha=<commit> -f dry_run=false
   ```

4. A second maintainer approves the `release-gate` deployment of the run. Then
   the workflow tags the commit, creates the GitHub release, uploads the
   packages, and waits until the registry shows the version.

The version is three numbers with no `v` and no suffix. It is one step up from
the newest tag of the package: from `0.1.9`, one of `0.1.10`, `0.2.0`, and
`1.0.0`.

The manifests on `main` hold the placeholder `0.0.0`: `[workspace.package]` of
`Cargo.toml` and the workspace crates of `Cargo.lock`, the `pyproject.toml` of
each Python package, and `package.json` and `package-lock.json` of the
TypeScript package. The `stamp-version` action writes the version of the run
into them after each checkout. So a release needs no commit that sets the
version, and a local build reports `stash 0.0.0`.

## When a step fails

- **Before the approval:** fix the cause on `main`, and run the dry run again.
  Nothing was tagged or uploaded.
- **After the tag:** run the failed jobs of the same run again. The tag job and
  the release job skip what a run before them did, and stop when a tag of the
  same name is on another commit. Each npm upload skips a package that npm has
  at that version with the same contents. PyPI takes a file again when its
  contents are the same. It adds a missing file to a release for 14 days only.
- **After an upload:** npm and PyPI never replace a version. Release the next
  version.

The tests read the newest `cargo deny` advisories on each run, so a dependency
can fail a release even when `main` was green.

## What `release.yml` does

1. `scan-commits` checks the version, finds the newest `v*` tag, and pins the
   commit. Each later job checks out that commit.
2. It runs the CI suite and the end-to-end suite, with the AgentCore Runtime
   suite, at the pinned commit. `ci.yml` and `e2e.yml` take it as `ref`.
3. It builds one binary for each platform. The Linux binaries need glibc 2.17
   or later. On each platform, `scripts/install.sh` installs the new archive
   from a local server, and the installed `stash --version` must give the
   version of the run.
4. It packages `stash-<target>.tar.gz` with the binary, `LICENSE`, `NOTICE`,
   `THIRD_PARTY_LICENSES`, `README.md`, `docs/user/`, and `examples/configs/`,
   and a `.sha256` file for each archive. `cargo about` writes
   `THIRD_PARTY_LICENSES` for the crates in the binary of that platform.
5. It packs the npm packages from the archives: `@strands-agents/stash`, and
   one package for each platform with its binary and the legal files.
   `scripts/generate-npm-packages.mjs` writes the version into each package. On
   each platform, an install into a project and a global install must run
   `stash --version` at that version. The `npm-packages` artifact of the run
   holds the tarballs.
6. It builds the wheels of `strands-stash` for PyPI with maturin
   (`pyproject.toml`): one wheel for each platform, with the binary and the
   legal files of the archive. The Linux
   wheels keep the glibc 2.17 floor. On each platform, `pip` installs the wheel
   into a venv, and `stash --version` must give the version of the run. The
   `python-wheel-<target>` artifacts of the run hold the wheels.
7. `draft-notes` groups the commit subjects since the previous tag by
   Conventional Commit type (`.github/scripts/group-release-notes.py`), and
   shows them with the release proposal.
8. `approve-release` waits for a reviewer of `release-gate`. A dry run stops
   before this job.
9. `create-gh-release` attests the build provenance of each archive and of
   `scripts/install.sh`, pushes the tag, and creates the release, marked as the
   latest one. The install script and `examples/configs/*.toml` are release
   assets too.
10. In `strands-agents/stash`, `npm-publish` uploads each platform package, and
    then `@strands-agents/stash`. `verify-published` waits until npm shows each
    of them. `pypi-publish` uploads the wheels, and `verify-pypi` waits until
    PyPI shows the version.

The asset names have no version. Thus `releases/latest/download/<asset>` is a
stable URL for the install steps in `README.md`. The release of an integration
package is never marked as the latest one, so this URL always gives the files
of a `stash` release. The Quick Start downloads the example config from the
release, not from `main`, because a config key on `main` can be newer than the
released binary, and the binary rejects an unknown key.

The script maps `uname` to the target. It downloads with `curl`, with no
GitHub credentials, so it works only while the repository is public. It checks the
`.sha256` file, runs the new binary once, and renames it into
`~/.local/bin/stash`. It renames and does not copy, so an upgrade works while a daemon runs the old
binary. A new platform in the build matrix also needs a line in its `case`.

## The integration packages

Each integration workflow tests the package at the pinned commit, builds it
with the version of the run, checks its files and metadata, and installs it in
a new environment. Its scan needs a commit that changes the folder of the
package since its previous tag, and its notes list only those commits. After the approval, it tags the commit, creates a release that is
not the latest one, uploads the package, and waits until the registry shows
the version. A pull request that changes the package runs the tests and the
build at the placeholder version.

## Settings that the workflows need

- **`release-gate` environment:** the maintainers as required reviewers,
  "Prevent self-review" on, and `main` as the only deployment branch.
- **`npm` and `pypi` environments:** `main` as a deployment branch, because
  the upload jobs run in a run on `main`. Without it, the upload job fails.
- **Tag ruleset:** it must let the workflow create a tag, and block a delete or
  an update of a release tag, as in `strands-agents/shell`.
- **Baseline tags:** `scan-commits` needs a tag of the package to step up from.
  In a repository with none, push one on the first commit, such as `v0.0.0`
  or `strands-stash-plugin-python-v0.0.0`.

## Trusted publishers

The upload jobs hold no npm or PyPI token. Each registry trusts the OIDC token
of the workflow (trusted publishing). Each trusted publisher must name the
repository `strands-agents/stash`, the workflow file, and the environment
`npm` or `pypi`. Without the environment, the registry accepts a token from
any job of that workflow file.

npm adds a trusted publisher only to a package that exists. Thus a member of
the `@strands-agents` npm organization uploads the first version of each npm
package by hand, from the artifact of a dry run. The platform packages go
before `@strands-agents/stash`. Then run the real release of that version: its
npm upload skips a version that npm has with the same contents, so the run tags
and releases the version and passes. Trusted publishing needs npm 11.5.1 or
later, so each npm upload job installs npm 11 first.

Each PyPI project holds a `0.0.0` placeholder with no code. After the first
real upload of a project, yank its `0.0.0` on PyPI. Otherwise, pip installs the
placeholder where no real file fits. For example, on a platform that no
`strands-stash` wheel supports, the user gets no `stash` command.

## Dry run

A run with `dry_run` on runs every job before `approve-release`: the version
checks, the tests, the builds, the install checks, and the notes. It tags,
releases, and uploads nothing. Download its artifacts with
`gh run download <run-id>`, and install them outside the repository:

- `npm install -g --prefix "$(mktemp -d)"` with the `@strands-agents/stash`
  tarball and the tarball of your platform, then `stash --version` and
  `stash --help`;
- `tar -tzf stash-<target>.tar.gz`, which must list `LICENSE`, `NOTICE`, and
  `THIRD_PARTY_LICENSES`;
- the quickstart, end to end, on macOS and on Linux.
