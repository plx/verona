#!/usr/bin/env bash
# Build the isolated worker and test actual enforcement via the CLI (#215).
set -euo pipefail
cd "$(dirname "$0")/../../.."
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
if [[ "$CARGO_TARGET_DIR" != /* ]]; then
    CARGO_TARGET_DIR="$PWD/$CARGO_TARGET_DIR"
fi
(
    cd crates/verona-sandbox/nono
    cargo fmt --check
    cargo clippy --locked --all-targets -- -D warnings
    cargo build --locked
    cargo test --locked --all-targets
)
export VERONA_TEST_NONO="$CARGO_TARGET_DIR/debug/verona-nono"
cargo test --locked -p verona-sandbox --lib proxy:: -- --include-ignored
cargo test --locked -p verona-sandbox --lib package:: -- --include-ignored
cargo test --locked -p verona-core --lib scheduler::tests::packaged:: -- --include-ignored
cargo test --locked -p verona-core --test engine_api resources::a_supervised_transform -- --ignored
cargo test --locked -p verona-cli --test run sandbox:: -- --include-ignored
