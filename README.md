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

[Bazel](docs/build.md) builds, tests and lints the repository. It pins the
exact Rust compiler, with rustfmt and Clippy, so local builds, the git hooks
and CI all agree. `rust-toolchain.toml` names the same version for
rust-analyzer and Cargo. Dependabot opens PRs to bump it. Change the version
in `MODULE.bazel` in the same PR.

Install [Rust](https://rustup.rs) and [just](https://just.systems), then the
other tools and the git hooks:

```sh
cargo install just --locked   # or: brew install just
just bootstrap                # tools, then the pre-commit and pre-push hooks
```

`just bootstrap` installs Bazelisk, [hk](https://hk.jdx.dev), typos,
cargo-deny and actionlint unless they are already there. CI uses hk 2.16.0.
Bazel downloads compilers, Python and test fixtures itself on the first build.

Common commands (run `just` for the full list):

| Command             | What it does                                           |
| ------------------- | ------------------------------------------------------ |
| `just build`        | Build every target                                     |
| `just test`         | Test every target, without repeating unchanged tests   |
| `just test-one verona-core:unit_tests children::` | Run the tests of one target whose path contains the text |
| `just lint`         | Check formatting and Clippy on every target            |
| `just fmt`          | Format all Rust code                                   |
| `just clippy-fix`   | Apply Clippy's automatic fixes with Cargo              |
| `just ci`           | Build, test, lint and document every target, then run every hk check |
| `just run doctor`   | Run Verona from the checkout                           |
| `just doc verona-core` | Build one crate's documentation and print where it is |
| `just deps`         | Record a dependency change in Bazel's lockfile         |
| `just py-lock`      | Record a change to `pyproject.toml` in `uv.lock`       |
| `just audit`        | Check dependency licenses, RustSec advisories and bans |
| `just cargo-checks` | Check what only Cargo can show, such as unused dependencies |
| `just msrv`         | Type-check on the oldest supported Rust                |
| `just compile-fail` | Check the error codes of `compile_fail` examples on nightly |
| `just test-docker`, `just test-kvm` | Test the file and shell tools in a Docker guest or a micro-VM |
| `just coherence`    | Check conventions, workspace layout and duplicate-code suppressions |
| `just coherence-base origin/main` | Compare baseline keys and cross-crate clones with a fetched commit |
| `just conventions-report` | Print every finding, including advisory rules, without enforcing the checks |
| `just hooks`        | Run every hk check against all files, or every fixer with `just hooks fix` |
| `just dupes`        | Check suppressions and new cross-crate copies against the fetched base |
| `just dupes-report` | Review copies by file pair, including local code and integration tests |

`just ci` includes the tests that need another program: the pinned ACP client,
the Agent Skills validator, the Monty and sandbox workers and clangd. Bazel
downloads or builds each one. The Docker and micro-VM guests, the other Rust
versions, the audit, the Cargo checks and the two comparisons with a base
have their own commands above.

`//bazel/tests:logging_profiles_test` checks what the CLI's log discloses. It
uses a Unix pseudo-terminal, a temporary project and a loopback provider with
synthetic data. It runs three builds: with debug assertions and the
`dev-disclosure` feature, and without each of them. It reads the JSON warning
separately from the answer. It sets `VERONA_LOG_PRIVATE=1` when running each
binary and repeats the first run with the variable unset. Only the binary with
both, and the opt-in, may show the synthetic path in that terminal. Tag builds
check the optimized binaries of Cargo's own profiles before packaging. To run one, use `cargo fetch --locked` once, then
`python3 -B .github/scripts/test-logging-profiles.py dist` or substitute
`dev` or `release`. It leaves the ordinary binary in place.

The engine interleaving tests run offline with a virtual clock. They exercise a user message racing an interrupt while a tool completes cleanup. The following command replays a failing seed and checks every journal prefix.

```sh
bazel test //crates/verona-core:e2e_test --test_env=VERONA_SIM_SEED=17 \
  --test_arg=interleavings::replay_engine_seed
```

### Check a change to an owner or convention

After `just owners`, run `just coherence` for a quick check of the Rust
sources, manifests, glossary, crate indexes, conventions baseline and
duplicate-code suppressions. The check needs no remote ref and leaves the
baseline alone. Use `just conventions-report` to inspect individual
findings, including the ones outside the hard checks.

Before pushing, fetch the comparison history with `git fetch origin main`
and run `just coherence-base origin/main`. It checks each baseline key and
then runs `just dupes` against the same commit. Also run `just ci`, which
includes the tests from `just coherence`.

### Duplicate code

Run `git fetch origin main` and `just dupes origin/main`. The check uses
Git and Bazel. The first scan needs network access to fetch the
[jscpd binary](MODULE.bazel) that Bazel pins. CI uses the exact base commit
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

`//bazel/tests:dupes_markers_test` checks the comments in Rust files under
`crates/*/src` and `crates/*/tests`. `just coherence`, `just ci` and
`just dupes` include this check. Ranges must close in the same file and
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

- **pre-commit** fixes staged files in place (rustfmt, buildifier, clippy autofixes,
  trailing whitespace, final newlines, line endings) and fails on anything it
  cannot fix: remaining clippy warnings, typos, merge-conflict markers, large
  files, and `actionlint` errors in workflows.
- **check** runs the same checks on every file with `just hooks`, and fixes
  nothing.
- **pre-push** runs `bazel test --config=lint //...`: the tests, Clippy,
  rustfmt and the documentation. Bazel skips what has not changed.

CI runs that command on Linux and macOS. On a pull request it takes only the
targets that the change can affect. Merge-queue groups and `main` take all of
them. The macOS job leaves targets tagged `any-host`, such as the
documentation, to Linux, except in a weekly run. The Linux job also tests the file and shell tools in Docker and in a
micro-VM. Separate jobs cover the oldest supported Rust, `compile_fail` error
codes, what only Cargo can show, the hk checks and the dependency audit. The
`compile_fail` check runs the doctests on a pinned nightly, because only
nightly rustdoc checks the error code that a `compile_fail` example names. On
pull requests and merge-queue groups, CI also compares the conventions baseline with the base
and fails when the change adds a copy of code that another crate already has;
`just coherence-base` runs both checks locally. CI and parser fuzzing also run
on the `merge_group` event, so a merge queue on `main` can test each pull
request on top of the ones queued ahead of it. See the [dependency audit](docs/dependency-audit.md) for tool setup, policy and license review notes.

## License

You may use Verona under either the [MIT License](LICENSE-MIT) or the
[Apache License, Version 2.0](LICENSE-APACHE), at your option. Separately
identified third-party material retains its original license.

Unless you explicitly state otherwise, contributions you intentionally submit
for inclusion in Verona are licensed under both terms, with no additional
conditions.
