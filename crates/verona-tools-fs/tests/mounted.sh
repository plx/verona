#!/usr/bin/env bash
# Load the pinned guest image, then run one ignored test of mounted.rs in it.
set -euo pipefail
kind=$1 test=$2 image=$3
export HOME="$TEST_TMPDIR"
case "$kind" in
docker)
    if [[ $(id -u) == 0 ]]; then
        echo "Run this test as a user other than root. It checks who owns the guest's files." >&2
        exit 1
    fi
    export VERONA_TEST_DOCKER="${VERONA_TEST_DOCKER:-$(command -v docker)}"
    export VERONA_TEST_DOCKER_SOCKET="${VERONA_TEST_DOCKER_SOCKET:-/var/run/docker.sock}"
    export VERONA_TEST_DOCKER_IMAGE=localhost/verona-test/mounted-guest:alpine-3.20
    "$VERONA_TEST_DOCKER" --host "unix://$VERONA_TEST_DOCKER_SOCKET" load --quiet --input "$image"
    ;;
microsandbox)
    msb=$4 krun=$5
    if [[ ! -r /dev/kvm || ! -w /dev/kvm ]]; then
        echo "This test needs read and write access to /dev/kvm." >&2
        exit 1
    fi
    # Lay the release out the way its install.sh does. The home holds Unix
    # sockets, so its path must be short.
    MSB_HOME=$(mktemp -d /tmp/msb.XXXXXX)
    export MSB_HOME
    trap 'rm -rf "$MSB_HOME"' EXIT
    lib=$(basename "$krun")
    abi=${lib#libkrunfw.so.}
    abi=${abi%%.*}
    install -D -m 755 "$msb" "$MSB_HOME/bin/msb"
    install -D -m 644 "$krun" "$MSB_HOME/lib/$lib"
    ln -s "$lib" "$MSB_HOME/lib/libkrunfw.so.$abi"
    ln -s "libkrunfw.so.$abi" "$MSB_HOME/lib/libkrunfw.so"
    "$MSB_HOME/bin/msb" load --quiet --tag alpine:3.20 <"$image"
    export VERONA_TEST_MSB="$MSB_HOME/bin/msb" VERONA_TEST_MSB_HOME="$MSB_HOME"
    ;;
esac
# libtest passes when a filter matches nothing.
if [[ $("$test" --ignored --exact "$kind" --list --format terse) != *": test"* ]]; then
    echo "mounted.rs has no test named $kind" >&2
    exit 1
fi
"$test" --ignored --exact "$kind"
