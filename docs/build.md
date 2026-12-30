# Building with Bazel

Bazel builds, tests, lints and packages this repository: the crates, the
separate worker and conformance clients, the container images, the
documentation and the tests of the scripts that CI uses.
[Cargo's part](#cargos-part) lists what stays outside. Its tools and fixtures are
pinned in [`MODULE.bazel`](../MODULE.bazel), so a build needs Bazel, a shell and
Git and nothing else.

```sh
just bootstrap                               # install Bazelisk, hk and the linters
bazel test //...                             # everything; unchanged tests are not run again
bazel test //crates/verona-model/...         # one crate
bazel test --config=lint //...               # what CI runs: tests, Clippy, rustfmt, docs
```

Run `just` for the other commands. Each recipe prints the Bazel command that
it starts.

## Cargo's part

`Cargo.toml` and `Cargo.lock` stay the source of truth for dependencies,
features and lints. Bazel reads them, so `cargo add` and rust-analyzer work as
before, and no BUILD file repeats a version. After a change to either file, the
next Bazel command records it in `MODULE.bazel.lock`. Commit that file too,
since CI fails without it. `just deps` does only that.

Dependabot does not know about that file. Check out its pull request, run
`just deps` and push the result. For a new Rust version, change `MODULE.bazel`
there first.

Cargo itself still does what Bazel has no equivalent for:

| Task | Why |
| --- | --- |
| `just clippy-fix` | Only `cargo clippy` applies suggestions. |
| `just audit` | cargo-deny reads lockfiles and today's advisories. |
| Release archives, installers and the Homebrew formula | cargo-dist makes them ([releases](releases.md)). See [the shipped binary](#the-shipped-binary). |
| Coverage-guided parser fuzzing | cargo-bolero drives the fuzzer. The same parsers run on random input as ordinary Bazel tests. |
| New golden files and `insta` snapshots | `bazel test` cannot write to the checkout. `bazel run` of a test can rewrite a file that exists, as `just protocol-bindings` does, but not add one. |
| `just cargo-checks` | It checks unused dependencies, paths in `clippy.toml` that no longer resolve, and `verona-log` as a separate crate uses it. |

The user guide and the evaluation guides also build the CLI with `cargo build`,
which needs only Rust. Three sets of checks use neither: `release/` tests its
own packaging, `.github/scripts/test-dependency-audit.py` needs cargo-deny and
the network, and `bench/harbor` needs Harbor and Docker.

## Where things are

| Path | What it holds |
| --- | --- |
| [`MODULE.bazel`](../MODULE.bazel) | Toolchains, the three Cargo lockfiles, and pinned fixtures and tools |
| [`.bazelrc`](../.bazelrc) | Flags, and the `lint`, `msrv`, `nightly`, `docker`, `kvm` and `small-disk` configurations |
| `crates/*/BUILD.bazel` | One `verona_crate` per crate |
| [`bazel/rust/defs.bzl`](../bazel/rust/defs.bzl) | `verona_crate`, which finds targets as Cargo does |
| [`bazel/rust/configured.bzl`](../bazel/rust/configured.bzl) | Rules that build or test the same crates with other features |
| [`bazel/tests`](../bazel/tests) | Checks across files, such as versions that must agree |
| [`bazel/ci`](../bazel/ci) | The choice of targets for a pull request |
| [`containers`](../containers) | Images |

`verona_crate` follows Cargo's target discovery, so a new module, fixture or
`tests/<name>.rs` needs no BUILD edit:

| Cargo | Bazel |
| --- | --- |
| `cargo test -p verona-model --lib` | `bazel test //crates/verona-model:unit_tests` |
| `cargo test -p verona-model --test invariants` | `bazel test //crates/verona-model:invariants_test` |
| `cargo test -p verona-model --doc` | `bazel test //crates/verona-model:doc_tests` |
| `cargo check -p verona-model` | `bazel build --config=clippy //crates/verona-model/...` |
| `... -- some::test --nocapture` | `... --test_arg=some::test --test_arg=--nocapture --test_output=all` |
| `cargo run -p verona-cli -- doctor` | `bazel run //crates/verona-cli:verona -- doctor` |

Edit a BUILD file when a test opens a file outside its own `src` and `tests`,
when a crate gains a feature that only tests turn on, or when a crate is new.

## Python

Bazel pins the Python that it runs. A `py_test` or `py_binary` gets it without
asking, and [a Rust test](#writing-a-test-that-works-in-both) through a helper.
To start any other script with it:

```sh
bazel run --run_in_cwd //bazel/python:interpreter -- <script> <arguments>
```

`pyproject.toml` names the third-party packages, and `just py-lock` records their
exact versions in `uv.lock`. Bazel reads that file, and so does uv, so
`uv sync --all-groups` makes the same environment for an editor. Commit
`MODULE.bazel.lock` too if it changes. ruff is one of them. `just fmt`, the
commit hook and CI run it through Bazel.

In CI and the justfile, a script uses the machine's `python3` only where Bazel
cannot be counted on, and then only with the standard library. These do:

- `just owners`, which would otherwise wait for a running build.
- The checks of Cargo itself: `cargo-checks.sh` with the scripts that it
  starts, and `test-dependency-audit.py`.
- `release/`, `test-logging-profiles.py` and the provider smoke workflow, whose
  jobs have no Bazel.
- Setup, and tools that examine a build that is slow or fails. Today's setup
  scripts are all shell.

`bench/harbor` is a project of its own and brings its Python packages itself.

## Writing a test that works in both

A test sees only the files that its target declares, laid out as links. It
starts in the repository root of that tree, while Cargo starts it in the
package.

- Name a fixture with `verona_testkit::package_path!("tests/server.py")` and a
  binary with `verona_testkit::binary_path!("verona")`. Both are absolute, so
  a child process finds them from any directory. `env!("CARGO_MANIFEST_DIR")`
  is a relative path under Bazel. It serves only for a file that the test
  opens itself.
- Start Python with `verona_testkit::checkout::python()` and add
  `//bazel/python` to the target's `data`. Under Bazel that is the pinned
  interpreter, and under Cargo the `python3` on `PATH`. verona-process depends
  on nothing in the workspace, so its target passes the path in a variable.
- Declare a file from another crate in `test_data`, or in
  `test_compile_data` for an `include_str!`.
- A test that resolves or refuses links sets `copy` in its overrides and gets
  real files.
- Host programs come from `/bin` and `/usr/bin`: a shell, Git, `ps`, coreutils
  and, for the sandbox tests, `curl`. Bazel does not notice when one of them
  changes.
- An `#[ignore]` test that needs a worker or a service gets a `rerun_test`,
  which starts the same binary with that dependency.

A pass is kept until an input changes. To run a test again, for example to try
new Proptest cases, add `--nocache_test_results`, and `--runs_per_test=20` to
look for flakiness.

## On a small disk

One checkout needs about 16 GB: the build's outputs, mostly test programs, and
the toolchains and crates that Bazel downloads. `just bootstrap` notices a
Claude Code cloud container or a disk under 64 GB and writes `limits.bazelrc`,
which turns on the `small-disk` configuration in `.bazelrc`. It cuts the outputs
from about 10 GB to 8. Run `bash bazel/limits.sh` to do only that. The file is
not checked in, and no other machine has it.

A second checkout has its own outputs. A disk cache has no size limit unless
you set one, as `small-disk` does. `bazel clean` frees a checkout's outputs.

## Features and variants

One Cargo workspace build unifies features, and so does Bazel's: each
third-party crate is built once with every feature that any member asks for.
First-party crates have three flags:

- `dev_features` is on by default. It adds what only `[dev-dependencies]` turn
  on, such as `test-support`.
- `dev_disclosure` is off by default. It adds the feature of that name.
- `debug_assertions` is on by default. Turning it off compiles
  `cfg(debug_assertions)` as a release does, without optimizing.

Set them through the rules in `configured.bzl`, never on the command line. The
rules reset the flags for third-party crates, so a variant rebuilds only
first-party code. Bazel cannot do that for a flag on the command line.

`variants` in a BUILD file covers feature sets that no workspace build
compiles, such as `verona-syntax` with one grammar.

Cargo resolves the dependencies of build scripts apart from the target's.
`rules_rs` merges the two, so `tree-sitter`'s build script would turn on
`serde_json/preserve_order` in Verona's own JSON and change the bytes that it
sends. [A patch](../bazel/patches/rules_rs_build_script_features.patch) stops
that, and `//bazel/tests:shipped_features_test` fails if it comes back.

### The shipped binary

`//containers:verona_binary` is optimized, without development features. Its
first-party crates match a release, and two tests hold them to it:
`//bazel/tests:shipped_features_test` reads the features of every crate below
it, and `//bazel/tests:logging_profiles_test` checks the logs of three
unoptimized builds: one with debug assertions and `dev-disclosure`, and one
without each of them. Only a release tag checks the logs of optimized builds.

The image `//containers:verona` holds that binary. Both have the tag `manual`,
so `//...` skips them. `just image` builds them, and so does CI once a week.

Release archives still come from cargo-dist. In Bazel's build, third-party
crates also have the features that only Verona's tests ask for, such as
`tokio/test-util`, because `rules_rs` has no way to leave `[dev-dependencies]`
out of its resolution.

## In CI

[The workflow](../.github/workflows/ci.yml) has four jobs:

| Job | What it does |
| --- | --- |
| Bazel, on Linux and macOS | `bazel test --config=lint` on the chosen targets. Linux adds the Docker and micro-VM guests and, for a pull request, the comparisons with its base. macOS leaves targets tagged `any-host`, such as documentation, to Linux. |
| Older and nightly Rust | `just msrv` and `just compile-fail` |
| Cargo checks | `just cargo-checks`, when a manifest, `clippy.toml`, `verona-log` or a crate that it uses changes |
| Repository | File hygiene, spelling, workflow lints and the dependency audit |

**macOS.** This is the slowest job, and some failures show only there. Wait for
it before merging. Only the repository's owner may rely on a local run instead:
`bazel test --config=lint //...` on a Mac, at the commit to be merged, covers
everything that the job does.

**Choosing targets.** On a pull request, [bazel-diff](https://github.com/Tinder/bazel-diff)
hashes the target graph of the change and of its base, and only targets whose
hash differs are built and tested. A change to `.bazelrc`, `MODULE.bazel`, the
workflow or `bazel/ci` runs everything, and so does any failure to compare. A
new version in `Cargo.lock` runs only what uses that crate. A push to
main and a merge group always name every target. To see what a committed change
selects:

```sh
BASE=origin/main bash bazel/ci/select.sh /tmp/targets.txt
```

**Caching.** Each push to main saves Bazel's disk cache in GitHub's cache,
without the entries that the run did not use. Every other run restores the
newest one and saves nothing, so a pull request cannot change what another
run reads. A target whose inputs match an entry is not built, and a test that
passed on them is not run again.

GitHub keeps 10 GB of caches for a repository, and beyond that drops what went
unread the longest. One set of these is 4 to 5 GB. With more in it than two
sets, GitHub can drop one that is still in use, and the next jobs build from
nothing. So the workflow does not keep downloads.

A cached pass tries no new Proptest cases and does not notice a new version of
Docker, the kernel or another host program. So once a week, a scheduled run
of main repeats every test, and on macOS includes the `any-host` targets.
