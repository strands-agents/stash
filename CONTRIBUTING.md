# Contributing to Stash

Thank you for your interest in contributing to Stash. Read this guide before
you open an issue or a pull request. [AGENTS.md](AGENTS.md) holds the full
repository rules.

## Setting up

Stash is a Cargo workspace. Install Rust with [rustup](https://rustup.rs/).
`rust-toolchain.toml` pins the compiler version, and rustup installs it on the
first build. Then build from the repository root:

```sh
make build    # lint, build the debug binary, and link it from ~/.cargo/bin/stash
```

The lint step needs two more tools. Install them once:

```sh
cargo install --locked cargo-machete cargo-deny
```

## Before you open a pull request

Run the gates from the repository root. Use the `make` targets, not bare
`cargo` commands, because the targets have the flags that CI uses.

```sh
make lint         # rustfmt, clippy, unused dependencies, and advisories
make test-unit    # the unit suite
make test-e2e     # the end-to-end suite
```

- **A test that cannot run on your host skips instead of failing.** Look for
  `skipping:` in the output, because a skipped test proves nothing.
- **The full end-to-end suite needs AWS.** `make test-e2e-aws` creates and
  deletes a real AgentCore Memory in the account of your shell. Use a test or
  development account, never production. The comment above the target in the
  `Makefile` lists the variables that it needs.
- **A change to the npm packages needs Node 18 or later.** Run
  `node scripts/generate-npm-packages.mjs <version> <archives-dir>` with the
  `stash-<target>.tar.gz` archives of a release, then `npm pack` each package.

## Design

Read these before a change that is not small:

- [docs/design/product.md](docs/design/product.md): what Stash promises users,
  and where it stops. A change that disagrees with a tenet needs a maintainer
  decision first.
- [docs/design/decisions.md](docs/design/decisions.md): the architecture choices
  that constrain new code, and what each one costs.

Not every choice is a decision. An entry goes in `decisions.md` only if a real
alternative exists, it constrains later changes, the code cannot say it, and
someone accepted a cost. Otherwise its reason goes in a one-line comment at the
code that owns it. The [`kd` skill](.agents/skills/kd/SKILL.md) holds the full
bar, and the `deslop` skill holds the word budget of each kind of document.

## Using AI tools

We accept code that AI tools write. Read the
[AI usage policy](docs/ai-usage-policy.md) before you contribute.

- **You own every line.** Read and understand the whole change before you open
  the pull request. Be ready to explain why each line is correct.
- **Write the description in your own words.**
- **Start small.** Open an issue that explains the problem, then send one
  focused pull request.

## Pull requests

- Open the pull request against `main`. Make one logical change in each pull
  request.
- Write the title as a conventional commit with a lowercase subject, for
  example `fix(cli): refuse a mount name with a slash`.
- Fill in [the pull request template](.github/PULL_REQUEST_TEMPLATE.md),
  including the result of each gate.
- If the change makes `README.md` or a doc under `docs/` false, fix the doc in
  the same pull request.

## Reporting a problem

Open an issue on this repository with the bug or feature form. For a security
problem, do not open a public issue. Read [SECURITY.md](SECURITY.md) and report
it the way that file says.

## Code of conduct

This project follows the [Amazon Open Source Code of Conduct](CODE_OF_CONDUCT.md).

## Maintainers

[docs/design/releasing.md](docs/design/releasing.md) describes how to cut a release.

## Security issue notifications
If you discover a potential security issue in this project we ask that you notify AWS/Amazon Security via our [vulnerability reporting page](http://aws.amazon.com/security/vulnerability-reporting/). Please do **not** create a public github issue.

## Licensing

See the [LICENSE](LICENSE) file for our project's licensing. We will ask you to confirm the licensing of your contribution.
