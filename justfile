# Verona convenience commands. Run `just` to list them.

set shell := ["bash", "-euo", "pipefail", "-c"]

# List available recipes.
default:
    @just --list

# Build every crate in the workspace.
build *args:
    cargo build --workspace --all-targets {{ args }}

# Type-check the workspace without producing binaries.
check *args:
    cargo check --workspace --all-targets {{ args }}

# Run the test suite.
test *args:
    cargo test --workspace {{ args }}

# Run clippy with warnings treated as errors, on the workspace and on the
# optional cloud transports, which no workspace crate enables. A clippy.toml
# path that no longer resolves is only a warning, even under -D warnings, so
# fail on it too.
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

# Apply clippy's automatic fixes.
clippy-fix:
    cargo clippy --workspace --all-targets --fix --allow-dirty --allow-staged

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
