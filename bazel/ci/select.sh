#!/usr/bin/env bash
# Write the targets to test to a file. $BASE is a revision, or `none` to run
# everything and only record the hashes of this commit for later pull requests.
set -euo pipefail
targets=$1
cache="${BAZEL_DIFF_CACHE:-$HOME/.cache/bazel-diff}"
tool=$(mktemp)
bazel run --script_path="$tool" //bazel/ci:bazel-diff
output="${GITHUB_OUTPUT:-/dev/stdout}"
if [[ $BASE == none ]]; then
    echo '//...' >"$targets"
    echo 'mode=all' >>"$output"
fi
python3 -B bazel/ci/select_targets.py --base "$BASE" --bazel-diff "$tool" --cache "$cache" --output "$targets" >>"$output"
