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
just hooks     # install the hk pre-commit and pre-push hooks
```

Common commands (run `just` for the full list):

| Command             | What it does                                           |
| ------------------- | ------------------------------------------------------ |
| `just build`        | Build every crate                                      |
| `just test`         | Run the test suite                                     |
| `just clippy`       | Deny warnings in the workspace, all cloud transports and CI's grammar and script feature subsets |
| `just fmt`          | Format all Rust code                                   |
| `just ci`           | Run what CI runs: fmt check, clippy, tests, docs       |
| `just ready`        | Format, apply workspace and cloud clippy fixes, then run `just ci` |
| `just audit`        | Check dependency licenses, RustSec advisories and bans |
| `just conventions-report` | Print every finding of the conventions test |
| `just lint`         | Run every hk check against all files                   |
| `just dupes`        | Fail on new copies of code across crates (needs Node)  |
| `just dupes-report` | List every copy of code across crates                  |

The engine interleaving tests run offline with a virtual clock. They exercise a user message racing an interrupt while a tool completes cleanup. The following command replays a failing seed and checks every journal prefix.

```sh
VERONA_SIM_SEED=17 cargo test -p verona-core --test e2e interleavings::replay_engine_seed
```

### Git hooks

Hooks are managed by [hk](https://hk.jdx.dev) and configured in `hk.pkl`.

- **pre-commit** fixes staged files in place (rustfmt, clippy autofixes,
  trailing whitespace, final newlines, line endings) and fails on anything it
  cannot fix: remaining clippy warnings, typos, merge-conflict markers, large
  files, and `actionlint` errors in workflows.
- **pre-push** runs `cargo fmt --check`, clippy with `-D warnings`, and the
  full test suite.

CI runs the same `hk check --all` alongside separate fmt, clippy (Linux and
macOS), test (Linux and macOS), micro-VM, docs, MSRV, dependency audit and
`compile_fail` error code jobs. The `compile_fail` job runs the doctests on a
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
