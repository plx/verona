#!/usr/bin/env bash
# Write the targets to test to a file. $BASE is a revision, or `none` to run
# everything, and then a push also records the hashes of this commit for later
# pull requests. A failure to compare never fails the job: it selects everything.
set -euo pipefail
targets=$1
output="${GITHUB_OUTPUT:-/dev/stdout}"
cache="${BAZEL_DIFF_CACHE:-$HOME/.cache/bazel-diff}"
tool="$cache/bazel-diff"

everything() {
    echo '//...' >"$targets"
    echo 'mode=all' >>"$output"
}

if [[ $BASE == none ]]; then
    everything
    [[ ${SAVE:-} == true ]] || exit 0
fi
# A copy, since the tool runs while Bazel builds other revisions. CI leaves
# cached outputs in the cache unless a build asks for them.
mkdir -p "$cache"
if ! { bazel build --remote_download_outputs=toplevel //bazel/ci:bazel-diff //bazel/python:interpreter &&
    bin=$(bazel info bazel-bin) &&
    install -m 755 "$bin/bazel/ci/bin/bazel-diff" "$tool"; }; then
    echo 'cannot build bazel-diff or Python' >&2
    [[ $BASE == none ]] || everything
    exit 0
fi
# This also stores the bytecode of the modules that it imports. Tests start the
# same Python in a sandbox, where they can use that but not store it.
"$bin/bazel/python/python3" bazel/ci/select_targets.py --base "$BASE" --bazel-diff "$tool" --cache "$cache" --output "$targets" >>"$output"
