# How to do things in Verona. Run `just` to list them. Most recipes start one
# Bazel command, printed as it runs, so this file also shows how to do more.
# docs/build.md explains the build.

set shell := ["bash", "-euo", "pipefail", "-c"]

# List available recipes.
default:
    @just --list

# Setup -----------------------------------------------------------------------

# Install what a fresh machine needs, then the git hooks.
[group("setup")]
bootstrap:
    bash bazel/bootstrap.sh
    hk install

# Everyday --------------------------------------------------------------------

# Build targets, by default everything.
[group("build")]
build *targets="//...":
    bazel build {{ targets }}

# Test targets, by default everything. Unchanged tests are not run again.
[group("build")]
test *targets="//...":
    bazel test {{ targets }}

# Run one test by name: `just test-one verona-core:unit_tests children::`.
[group("build")]
test-one target filter *flags:
    bazel test //crates/{{ target }} --test_arg={{ filter }} --test_arg=--nocapture --test_output=all {{ flags }}

# Check formatting and Clippy, without building the tests.
[group("build")]
lint *targets="//...":
    bazel build --config=lint {{ targets }}

# Build, test, lint and document every target, then check hygiene. CI also runs cargo-checks, msrv, compile-fail, audit, test-docker, test-kvm and coherence-base.
[group("build")]
ci:
    bazel test --config=lint //...
    hk check --all

# Format the Rust and Python code and the BUILD files.
[group("build")]
fmt:
    bash bazel/buildifier.sh -lint=fix -r "$PWD"
    bazel run @rules_rust//tools/upstream_wrapper:rustfmt -- --edition 2024 --config-path "$PWD/rustfmt.toml" $(git ls-files --deduplicate --cached --others --exclude-standard '*.rs' | while read -r file; do [[ ! -f $file ]] || echo "$PWD/$file"; done)
    bazel run --run_in_cwd //bazel/python:ruff -- check --fix
    bazel run --run_in_cwd //bazel/python:ruff -- format

# Apply Clippy's automatic fixes. Bazel has no equivalent, so this uses Cargo.
[group("build")]
clippy-fix:
    cargo clippy --workspace --all-targets --all-features --fix --allow-dirty --allow-staged

# Run Verona from the checkout: `just run doctor`.
[group("build")]
run *args:
    bazel run --run_in_cwd //crates/verona-cli:verona -- {{ args }}

# Build the documentation of one library and print where it is. The binary's is //crates/verona-cli:verona_docs.
[group("build")]
doc crate="verona-core":
    bazel build //crates/{{ crate }}:docs
    @echo "$(bazel info bazel-bin)/crates/{{ crate }}/docs.rustdoc/{{ replace(crate, "-", "_") }}/index.html"

# Dependencies ------------------------------------------------------------------

# Record a change to Cargo.toml, Cargo.lock or MODULE.bazel in Bazel's lockfile. Any build does too.
[group("dependencies")]
deps:
    bazel mod deps --lockfile_mode=update >/dev/null

# Record a change to pyproject.toml, such as a new version, in uv.lock.
[group("dependencies")]
[positional-arguments]
py-lock *options:
    bazel run //:py_lock.run -- "$@"

# Check licenses, advisories and bans in each lockfile. Fetches the advisories.
[group("dependencies")]
audit:
    cargo deny --locked check advisories bans licenses
    cargo deny --manifest-path crates/verona-acp/tests/sdk-client/Cargo.toml --config deny.toml --locked check advisories bans licenses
    cd crates/verona-sandbox/nono && cargo deny --config ../../../deny.toml --locked check advisories bans licenses

# Check what only Cargo can show, such as unused dependencies.
[group("dependencies")]
cargo-checks:
    cargo fetch --locked
    bash .github/scripts/cargo-checks.sh

# Other configurations ------------------------------------------------------------

# Type-check on the oldest supported Rust.
[group("configurations")]
msrv:
    bazel build --config=msrv //crates/...

# Check the error codes of compile_fail examples, which only nightly does.
[group("configurations")]
compile-fail:
    bazel run --run_in_cwd //bazel/python:interpreter -- bazel/ci/compile_fail.py

# Test the file and shell tools in a Docker guest. Run it as a non-root user.
[group("configurations")]
test-docker:
    bazel test --config=docker //crates/verona-tools-fs:docker_test

# Test the file and shell tools in a micro-VM. Needs /dev/kvm.
[group("configurations")]
test-kvm:
    bazel test --config=kvm //crates/verona-tools-fs:microsandbox_test

# On Linux, build Verona's container image and load it into the local Docker daemon.
[group("configurations")]
image:
    bazel run //containers:load_verona

# Coherence -------------------------------------------------------------------------

# Find a term in glossaries and Rust, with crate notes and tests. Append all for every hit.
[group("coherence")]
[positional-arguments]
owners term *options:
    @python3 .github/scripts/owners.py "$@"

# Find promises and historical references before closing an issue (offline, read-only).
[group("coherence")]
[positional-arguments]
review-issue number:
    bazel run --run_in_cwd //bazel/python:interpreter -- .github/scripts/review-issue.py "$1"

# Check conventions, workspace layout and duplicate-code markers.
[group("coherence")]
coherence:
    bazel test //crates/verona-core:conventions_test //crates/verona-core:workspace_layout_test //bazel/tests:dupes_markers_test

# Compare the conventions baseline and cross-crate copies with a fetched revision.
[group("coherence")]
[positional-arguments]
coherence-base base="origin/main":
    just conventions-diff "$1"
    just dupes "$1"

# Print every finding of the conventions test, the measured-only rules included.
[group("coherence")]
conventions-report:
    bazel test //crates/verona-core:conventions_test --test_arg=--ignored --test_arg=--exact --test_arg=report --test_arg=--nocapture --test_output=all

# Check the working baseline against a fetched commit, by rule, subject and key.
[group("coherence")]
[positional-arguments]
conventions-diff base="origin/main":
    bazel run //.github/scripts:conventions-diff -- "$1"

# Check for new cross-crate copies against a fetched commit.
[group("coherence")]
[positional-arguments]
dupes base="origin/main":
    bazel run //.github/scripts:dupes -- check "$1"

# Group copies by file pair, including local and test code (advisory).
[group("coherence")]
dupes-report:
    bazel run //.github/scripts:dupes -- report

# Checked-in files that tests compare ---------------------------------------------------

# Rewrite the built-in section table in the configuration reference.
[group("generated")]
config-reference:
    VERONA_UPDATE_CONFIG_REFERENCE=1 bazel run //crates/verona-config:reference_test

# Rewrite the checked-in client bindings from the protocol's Rust types.
[group("generated")]
protocol-bindings:
    VERONA_UPDATE_PROTOCOL_BINDINGS=1 bazel run //crates/verona-protocol:unit_tests -- --exact bindings::checked_in_client_bindings_match_the_protocol

# Hooks -------------------------------------------------------------------------------------

# Run every hk check against all files, or every fixer with `just hooks fix`.
[group("hooks")]
hooks action="check":
    hk {{ action }} --all
