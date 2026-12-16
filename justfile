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

# Run clippy with warnings treated as errors.
clippy *args:
    cargo clippy --workspace --all-targets {{ args }} -- -D warnings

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

# Print every finding of the conventions test, the measured-only rules and blocked R1 ids included.
conventions-report:
    cargo test --locked -p verona-core --test conventions -- --ignored --exact report --nocapture

# Compare Agent Skills fixture acceptance with the isolated upstream validator.
skill-conformance:
    python3 crates/verona-skills/tests/reference/check.py

# Exercise the production ACP launcher with the isolated, pinned official SDK.
acp-conformance:
    python3 crates/verona-acp/tests/sdk-client/check.py

# Build the docs, failing on any rustdoc warning.
doc *args:
    RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps {{ args }}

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
