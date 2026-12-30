#!/usr/bin/env bash
# Write the targets to test to a file. $BASE is a revision, or `none` to run
# everything and only record the hashes of this commit for later pull requests.
set -euo pipefail
targets=$1
cache="${BAZEL_DIFF_CACHE:-$HOME/.cache/bazel-diff}"
# A copy, since the tool runs while Bazel builds other revisions.
mkdir -p "$cache"
bazel build //bazel/ci:bazel-diff
tool="$cache/bazel-diff"
install -m 755 "$(bazel info bazel-bin)/bazel/ci/bin/bazel-diff" "$tool"
output="${GITHUB_OUTPUT:-/dev/stdout}"
if [[ $BASE == none ]]; then
    echo '//...' >"$targets"
    echo 'mode=all' >>"$output"
fi
python3 -B bazel/ci/select_targets.py --base "$BASE" --bazel-diff "$tool" --cache "$cache" --output "$targets" >>"$output"
