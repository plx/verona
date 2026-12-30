#!/usr/bin/env bash
# What only Cargo can show: how it resolves this workspace and a consumer of
# verona-log. Everything else runs in Bazel (docs/build.md). CI runs this for a
# change to its inputs, which .github/workflows/ci.yml lists, and on main.
set -euo pipefail
unset "${!VERONA_UPDATE_@}"
export INSTA_UPDATE=no

# verona-log's tests/ui.rs is in no Bazel target.
cargo fmt --all -- --check

log=$(mktemp)
trap 'rm -f "$log"' EXIT
# [workspace.lints.cargo] reports unused dependencies here and nowhere else.
cargo clippy --locked --workspace --all-features --all-targets -- -D warnings 2>&1 | tee "$log"
# A stale ban in clippy.toml only warns, even under -D warnings.
if grep -qF 'does not refer to a' "$log"; then
    echo 'error: a clippy.toml path no longer resolves. Correct the path and check its fixture.' >&2
    exit 1
fi

# The bans hold for renamed crates and inside macros (#1067, #1075).
python3 -B .github/scripts/test-logging-lints.py
# A consumer of verona-log gets the features it asks for and no more, and the
# compiler's own errors for the rest (#1059, #1075).
export CARGO_NET_OFFLINE=true
cargo test --locked -p verona-log --test ui
cargo test --locked -p verona-log --test ui --all-features
