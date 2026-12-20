# Verona convenience commands. Run `just` to list them.

set shell := ["bash", "-euo", "pipefail", "-c"]

# List available recipes.
default:
    @just --list

# Find a term in glossaries and Rust, with crate notes and tests. Append all for every hit.
[positional-arguments]
owners term *options:
    @python3 .github/scripts/owners.py "$@"

# Find promises and historical references before closing an issue (offline, read-only).
[positional-arguments]
review-issue number:
    @python3 .github/scripts/review-issue.py "$1"

# Build every crate in the workspace.
build *args:
    cargo build --workspace --all-targets {{ args }}

# Type-check the workspace without producing binaries.
check *args:
    cargo check --workspace --all-targets {{ args }}

# Run the test suite.
test *args:
    cargo test --workspace {{ args }}

# Enforce Clippy on full and partial builds and verify the resolved logging bans.
clippy *args:
    bash .github/scripts/clippy.sh {{ args }}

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

# Enforce conventions and workspace layout offline with cached dependencies.
coherence:
    @bash .github/scripts/coherence.sh

# Compare baseline keys and cross-crate clones with a fetched Git revision.
[positional-arguments]
coherence-base base="origin/main":
    #!/usr/bin/env bash
    set -euo pipefail
    revision=$(git rev-parse --verify --quiet --end-of-options "$1^{commit}") || {
        echo "Cannot resolve base '$1'. Fetch its history first (git fetch origin main for origin/main)." >&2
        exit 1
    }
    just conventions-diff "$revision"
    python3 -B .github/scripts/test-conventions-diff.py
    command -v npm >/dev/null || {
        echo "Install Node.js and npm for the clone check. The first npm exec needs network access." >&2
        exit 1
    }
    just dupes "$revision"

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

# Check suppression comments without running Node or fetching a base.
dupes-markers:
    @python3 .github/scripts/dupes.py markers

# Check suppressions and new cross-crate copies against a fetched commit.
[positional-arguments]
dupes base="origin/main":
    @python3 .github/scripts/dupes.py check "$1"

# Group copies by file pair, including same-crate and integration-test matches (advisory).
dupes-report:
    @python3 .github/scripts/dupes.py report

# Build and open the docs in a browser.
doc-open:
    cargo doc --workspace --no-deps --open

# Exercise isolated logging consumers, scoped sinks and CLI disclosure offline.
logging-tests:
    bash .github/scripts/logging-tests.sh

# Check resolved build settings and actual CLI warnings on a private terminal.
logging-profiles:
    python3 -B .github/scripts/test-logging-profiles.py

# Check formatting, Clippy, the workspace, logging boundaries and docs.
ci: fmt-check clippy test logging-tests logging-profiles doc

# Format code, apply Clippy fixes, then run the local ci recipe.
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
