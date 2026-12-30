#!/usr/bin/env bash
# Write limits.bazelrc on a machine with little disk, and remove it on any
# other. .bazelrc reads the file if it exists and says what the limits are.
# `just bootstrap` runs this. CI has its own configuration.
set -euo pipefail
cd "$(dirname "$0")/.."

# Judge by what never changes on a machine. Judging by free space would switch
# the flags, and so rebuild everything, once the disk fills up.
reason=
size=$(df -Pk . | awk 'NR == 2 { print int($2 / 1048576) }')
if [[ ${CLAUDE_CODE_REMOTE:-} == true ]]; then
    # df shows the size of the host's disk here, not the session's share.
    reason='a Claude Code cloud container'
elif ((size < 64)); then
    reason="a disk of $size GB"
fi

if [[ -n $reason ]]; then
    printf '# Written by bazel/limits.sh for %s.\ncommon --config=small-disk\n' "$reason" >limits.bazelrc
    echo "Bazel uses less disk here: this is $reason."
else
    rm -f limits.bazelrc
fi
