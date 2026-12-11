#!/usr/bin/env bash
set -euo pipefail

# From the repository root, run each parser for the given duration (#194).
duration=${1:-10s}
for parser in sse partial_json patch shell frontmatter; do
    run_dir="$PWD/target/parser-fuzz/$parser"
    mkdir -p "$run_dir/corpus"
    cp "crates/verona-testkit/tests/parser-corpus/$parser" "$run_dir/corpus/seed"
    cargo bolero test "fuzz_$parser" -p verona-testkit --profile dev \
        --toolchain nightly-2026-12-09 -T "$duration" -l 4096 \
        --corpus-dir "$run_dir/corpus" --crashes-dir "$run_dir/crashes"
done
