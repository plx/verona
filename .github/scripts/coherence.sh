#!/usr/bin/env bash
# Enforce workspace ownership and conventions locally and in hk (#1039).
set -euo pipefail

# A developer may have opted into regenerating fixtures in this shell.
# Checks must leave the baseline, generated files and snapshots alone.
unset "${!VERONA_UPDATE_@}"
export INSTA_UPDATE=no

# hk supplies its Rust globs, then -- and the selected push paths. A mixed
# push needs just one run because the workspace includes both test binaries.
if [[ ${1:-} == push ]]; then
    shift
    patterns=()
    while [[ $1 != -- ]]; do
        patterns+=("$1")
        shift
    done
    shift
    for file in "$@"; do
        for pattern in "${patterns[@]}"; do
            # A leading **/ also covers a file at the repository root.
            if [[ $file == $pattern || $file == ${pattern#\*\*/} ]]; then
                exec cargo test --locked --workspace --quiet
            fi
        done
    done
fi

export CARGO_NET_OFFLINE=true
exec cargo test --locked -p verona-core --test conventions --test workspace_layout
