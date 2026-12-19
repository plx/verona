#!/usr/bin/env bash
# Lint the feature combinations the workspace build misses (#965).
set -euo pipefail

# Keep these runs out of each caller's clippy.toml stale-path log.
# verona-script alone builds reqwest without its blocking client, so
# reqwest::blocking paths can be unresolved even when they are current.
lint_subset() {
    local package=$1
    local feature=$2
    if [[ -n "${GITHUB_ACTIONS:-}" ]]; then
        echo "::group::$package with ${feature:-no} features"
    fi
    cargo clippy -p "$package" --no-default-features ${feature:+--features "$feature"} \
        --all-targets --locked -- -D warnings
    if [[ -n "${GITHUB_ACTIONS:-}" ]]; then
        echo "::endgroup::"
    fi
}

for feature in "" bash python rust structural; do
    lint_subset verona-syntax "$feature"
done
lint_subset verona-script ""
