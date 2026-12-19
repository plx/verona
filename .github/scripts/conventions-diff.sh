#!/usr/bin/env bash
# Compare the local baseline with an immutable snapshot (#1033).
set -euo pipefail
base="${1:?usage: conventions-diff.sh <base>}"
commit=$(git rev-parse --verify --quiet --end-of-options "$base^{commit}") || {
    echo "Cannot resolve base '$base'. Fetch its history first (git fetch origin main for origin/main)." >&2
    exit 1
}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
rustc --edition=2024 -D warnings "$(dirname "$0")/conventions-diff.rs" -o "$tmp/check"
"$tmp/check" "$commit"
