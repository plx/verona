# verona
Verona is an experimental Rust coding-agent harness.

See [binary packages](docs/releases.md) for installing a tagged release without a Rust toolchain.

[User guide, configuration and protocol documentation](docs/README.md)

## Layout

Verona is a Cargo workspace. Crates live under `crates/`:

The crate map includes the implemented components and the remaining module
stubs tracked by the master epic. `verona-core` is the engine and
`verona-cli` builds the `verona` binary. See `AGENTS.md` for the crate map, the
dependency-direction rule, and the working agreement for contributors and
agent sessions.

Supported environments and native Windows gaps are listed in the [platform matrix](docs/platforms.md).

## Development

Before adding shared behavior, follow the
[owner search](.agents/skills/verona-coherence/SKILL.md). Run
`just owners ModelId` from the checkout to find definitions, callers,
crate notes and tests. Append `all` for the full list. This uses Git
and Python 3 locally.

Rust comes from rustup. `rust-toolchain.toml` pins the exact compiler version,
with `rustfmt` and `clippy`, so local builds, the git hooks and CI all agree.
Dependabot opens PRs to bump it.

The git hooks need [hk](https://hk.jdx.dev) plus the linters it runs. CI uses
hk 2.16.0; install the same version locally:

```sh
cargo install hk --version 2.16.0 --locked   # or: brew install hk
cargo install just typos-cli --locked
go install github.com/rhysd/actionlint/cmd/actionlint@latest   # or: brew install actionlint
cargo fetch --locked  # cache dependencies for the offline checks
just hooks     # install the hk pre-commit and pre-push hooks
```

Common commands (run `just` for the full list):

| Command             | What it does                                           |
| ------------------- | ------------------------------------------------------ |
| `just build`        | Build every crate                                      |
| `just test`         | Run the test suite                                     |
| `just clippy`       | Lint default, full and partial builds, and the binary without test features, and test the resolved logging bans |
| `just fmt`          | Format all Rust code                                   |
| `just ci`           | Check formatting, Clippy, workspace tests, both logging checks and docs |
| `just logging-tests` | Test the facade, telemetry and CLI as isolated consumers |
| `just logging-profiles` | Check resolved Cargo settings and the CLI warning in dev, release and dist |
| `just ready`        | Format, apply workspace and cloud clippy fixes, then run `just ci` |
| `just audit`        | Check dependency licenses, RustSec advisories and bans |
| `just coherence`    | Enforce conventions and workspace layout offline       |
| `just coherence-base origin/main` | Compare baseline keys and cross-crate clones with a fetched commit |
| `just conventions-report` | Print every finding, including advisory rules, without enforcing the checks |
| `just lint`         | Run every hk check against all files                   |
| `just dupes-markers` | Check duplicate-code suppressions offline |
| `just dupes`        | Check suppressions and new cross-crate copies against the fetched base |
| `just dupes-report` | Review copies by file pair, including local code and integration tests |

Run `cargo fetch --locked` once to populate Cargo's cache on a fresh
checkout. The logging checks then run offline. They use Python 3.8 or newer, a
Unix pseudo-terminal, a temporary project and a loopback provider with
synthetic data. The first run builds each profile twice, with and without
`dev-disclosure`, and leaves the ordinary binary in place. To repeat
one profile, run `python3 -B .github/scripts/test-logging-profiles.py dist`
or substitute `dev` or `release`. The script checks the Cargo artifacts
and reads the JSON warning separately from the answer. It sets
`VERONA_LOG_PRIVATE=1` when running each binary and repeats the development
feature run with the variable unset. Only the development binary with
both the feature and the opt-in may show the synthetic path in that terminal.

The engine interleaving tests run offline with a virtual clock. They exercise a user message racing an interrupt while a tool completes cleanup. The following command replays a failing seed and checks every journal prefix.

```sh
VERONA_SIM_SEED=17 cargo test -p verona-core --test e2e interleavings::replay_engine_seed
```

### Check a change to an owner or convention

After `just owners`, run `just coherence` for a quick check of the Rust
sources, manifests, glossary, crate indexes and conventions baseline. It
uses the locked dependencies already in Cargo's cache. On a fresh checkout,
run `cargo fetch --locked` once while online. The check needs no remote
ref or Node.js and leaves the baseline alone. Use `just conventions-report`
to inspect individual findings, including the ones outside the hard checks.

Before pushing, fetch the comparison history with `git fetch origin main`
and run `just coherence-base origin/main`. It checks each baseline key and
then runs `just dupes` against the same commit. The latter needs Node.js,
npm and network access on first use. Also run `just ci`. Its workspace test
suite includes both integration tests from `just coherence`.

### Duplicate code

Run `git fetch origin main` and `just dupes origin/main`. The check uses
Git, Python 3.8 or later, Node.js 18 or later and npm with `npm exec`.
The first scan needs network access to fetch the pinned
[jscpd package](.github/scripts/dupes.py). CI uses the exact base commit
from the pull request or merge group. To repeat that comparison locally,
pass its SHA to `just dupes`. If a new base removed a copy still present
in your older checkout, the check can flag it as new. Rebase onto the
fetched base and check again.

The [detector settings](.jscpd.json) require an exact Rust match of at
least 50 tokens and five lines in different `crates/*/src` trees. This
includes unit tests under `src`. Move repeated logic to one owner. If
a copy needs to stay, explain why on the opening line and cite its issue.

```rust
// jscpd:ignore-start Each wire mirror needs an exhaustive conversion, #777
// ... conversion ...
// jscpd:ignore-end
```

`just dupes-markers` needs only Git and Python. It checks comments in
Rust files under `crates/*/src` and `crates/*/tests`, including untracked
files that Git does not ignore. Ranges must close in the same file and
cannot nest. Marker text inside a Rust string is ignored.

`just dupes-report` needs the same tools as `just dupes` and no base.
It groups current matches by file pair and line ranges, including copies
within a crate and matches involving integration tests. It skips generated
outputs and vendored code. The JSON is in `target/jscpd/jscpd-report.json`.
These results are advisory. Share identical setup, such as creating a
layered config project, in a test fixture. Keep independent test oracles
and expected values local. Check whether two protocol mirrors have to
evolve independently before sharing a definition.

### Git hooks

Hooks are managed by [hk](https://hk.jdx.dev) and configured in `hk.pkl`.

- **pre-commit** fixes staged files in place (rustfmt, clippy autofixes,
  trailing whitespace, final newlines, line endings) and fails on anything it
  cannot fix: remaining clippy warnings, typos, merge-conflict markers, large
  files, and `actionlint` errors in workflows.
- **check** adds the targeted coherence tests for Rust, manifests, crate
  notes, the glossary and the check configuration. It also runs the
  logging checks described below. These steps stay out of pre-commit
  and fix.
- **pre-push** runs the relevant formatting and Clippy checks. It runs the
  full workspace tests once when hk selects a Rust input. Other pushes
  run the two coherence tests, including deletions that hk can omit from
  the file list. Rust inputs and logging fixtures select the isolated
  tests. Changes to manifests, the toolchain, logging and CLI sources
  or the profile checks select the binary tests.

CI runs coherence in the Linux and macOS workspace tests and gives
each logging check its own job. The hk job skips those duplicates.
Tag builds repeat the profile checks before packaging. Separate jobs cover formatting, Clippy,
the micro-VM, docs, MSRV, dependencies and `compile_fail` error codes.
The test jobs also run the ACP and Monty fixtures, OS sandbox and clangd.
Linux adds Docker and the optional cloud transports. The `compile_fail` job runs the doctests on a
pinned nightly, because only nightly rustdoc checks the error code that a
`compile_fail` example names. On pull requests and merge-queue groups, a
duplicate-code job fails when the change adds a copy of code that another crate
already has; `just dupes` runs the same check locally. CI and parser fuzzing
also run on the `merge_group` event, so a merge queue on `main` can test each
pull request on top of the ones queued ahead of it. See the [dependency audit](docs/dependency-audit.md) for tool setup, policy and license review notes.

## License

You may use Verona under either the [MIT License](LICENSE-MIT) or the
[Apache License, Version 2.0](LICENSE-APACHE), at your option. Separately
identified third-party material retains its original license.

Unless you explicitly state otherwise, contributions you intentionally submit
for inclusion in Verona are licensed under both terms, with no additional
conditions.
