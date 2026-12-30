#!/usr/bin/env bash
# Exercise isolated consumers without workspace feature unification (#1075).
set -euo pipefail
unset "${!VERONA_UPDATE_@}"
export CARGO_NET_OFFLINE=true INSTA_UPDATE=no

# The facade UI tests build separate consumers for each integration set.
cargo test --locked -p verona-log --all-features
cargo test --locked -p verona-telemetry --all-features
cargo test --locked -p verona-cli --features dev-disclosure --test run telemetry
