# Verona convenience commands. Run `just` to list them.

set shell := ["bash", "-euo", "pipefail", "-c"]

# The jscpd release that `dupes` and `dupes-report` run. Keep it in step with
# JSCPD_VERSION in the `dupes` job of .github/workflows/ci.yml.
jscpd_version := "5.4.3"

# List available recipes.
default:
    @just --list

# Find a term in glossaries and Rust, with crate notes and tests. Append all for every hit.
[positional-arguments]
owners term *options:
    @python3 .github/scripts/owners.py "$@"

# Build every crate in the workspace.
build *args:
    cargo build --workspace --all-targets {{ args }}

# Type-check the workspace without producing binaries.
check *args:
    cargo check --workspace --all-targets {{ args }}

# Run the test suite.
test *args:
    cargo test --workspace {{ args }}

# Deny warnings in the workspace, optional cloud transports and CI's
# grammar and script feature subsets. Check clippy.toml paths on the
# workspace and cloud runs even though unresolved paths only warn.
clippy *args:
    #!/usr/bin/env bash
    set -euo pipefail
    log="$(mktemp)"
    trap 'rm -f "$log"' EXIT
    # Output goes through tee, so keep cargo's colours when it reaches a terminal.
    if [ -t 1 ]; then export CARGO_TERM_COLOR="${CARGO_TERM_COLOR:-always}"; fi
    cargo clippy --workspace --all-targets {{ args }} -- -D warnings 2>&1 | tee "$log"
    cargo clippy -p verona-provider-cloud --all-features --all-targets {{ args }} -- -D warnings 2>&1 | tee -a "$log"
    if grep -qF 'does not refer to a' "$log"; then
        echo 'error: a clippy.toml path no longer resolves; fix or remove the entry' >&2
        exit 1
    fi
    # Subsets can omit reqwest::blocking, so keep them out of the path check.
    bash .github/scripts/clippy-feature-subsets.sh

# Apply clippy's automatic fixes to the workspace and all cloud transports.
clippy-fix:
    cargo clippy --workspace --all-targets --fix --allow-dirty --allow-staged
    cargo clippy -p verona-provider-cloud --all-features --all-targets --fix --allow-dirty --allow-staged

# Format all Rust code.
fmt:
    cargo fmt --all

# Check formatting without changing files.
fmt-check:
    cargo fmt --all -- --check

# Regenerate the built-in section table in the configuration reference.
config-reference:
    VERONA_UPDATE_CONFIG_REFERENCE=1 cargo test --locked -p verona-config --test reference

# Refresh checked-in out-of-process client bindings from Rust.
protocol-bindings:
    VERONA_UPDATE_PROTOCOL_BINDINGS=1 cargo test --locked -p verona-protocol --lib bindings::checked_in_client_bindings_match_the_protocol

# Print every finding of the conventions test, the measured-only rules and blocked R1 ids included.
conventions-report:
    cargo test --locked -p verona-core --test conventions -- --ignored --exact report --nocapture

# Check the working baseline against a fetched commit, by rule, subject and key.
[positional-arguments]
conventions-diff base="origin/main":
    @bash .github/scripts/conventions-diff.sh "$1"

# Compare Agent Skills fixture acceptance with the isolated upstream validator.
skill-conformance:
    python3 crates/verona-skills/tests/reference/check.py

# Exercise the production ACP launcher with the isolated, pinned official SDK.
acp-conformance:
    python3 crates/verona-acp/tests/sdk-client/check.py

# Build the docs, failing on any rustdoc warning. The optional cloud
# transports are documented on their own with every feature. Both runs would
# write the same output directory, so the workspace run leaves that crate out.
doc *args:
    RUSTDOCFLAGS="-D warnings" cargo doc --workspace --exclude verona-provider-cloud --no-deps {{ args }}
    RUSTDOCFLAGS="-D warnings" cargo doc -p verona-provider-cloud --all-features --no-deps {{ args }}

# Check the locked dependency graph against the license, advisory and ban policy.
audit:
    cargo deny --locked check advisories bans licenses

# jscpd scans each crate's `src` with the settings in .jscpd.json, scans the
# tree at `base` the same way, and fails on any cross-crate clone of at least
# 50 tokens and 5 lines that `base` does not have. Fetch `base` first. The
# `dupes` CI job runs the same command against a pull request's base branch.
#
# Move copied code to one home instead. A copy that has to stay is wrapped in
# `// jscpd:ignore-start <reason, #issue>` and `// jscpd:ignore-end`.
#
# `just ci` and the hk hooks leave this out: it needs Node, network access for
# the first `npm exec`, and a base ref, which a pre-commit hook does not have.
[doc("Fail if the working tree adds a copy of code that another crate already has.")]
dupes base="origin/main":
    npm exec --yes --package=jscpd@{{ jscpd_version }} -- jscpd crates/*/src --config .jscpd.json --baseline-from-ref "{{ base }}" --fail-on-new-clones

# Print every cross-crate clone in the tree and write them to target/jscpd/jscpd-report.json.
dupes-report:
    npm exec --yes --package=jscpd@{{ jscpd_version }} -- jscpd crates/*/src --config .jscpd.json --reporters console,json --output target/jscpd

# Build and open the docs in a browser.
doc-open:
    cargo doc --workspace --no-deps --open

# Run everything CI runs: fmt, clippy, tests and docs.
ci: fmt-check clippy test doc

# Format code, apply clippy fixes, then run the full CI suite.
ready: fmt clippy-fix ci

# Install the hk git hooks into this clone.
hooks:
    hk install

# Run every hk check against all files (what the hooks enforce).
lint:
    hk check --all

# Run every hk fixer against all files.
lint-fix:
    hk fix --all

# Remove build artifacts.
clean:
    cargo clean
