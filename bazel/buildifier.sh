#!/usr/bin/env bash
# Run the pinned buildifier, which formats and lints BUILD and .bzl files. The
# git hooks, `just fmt` and CI all use it. It does not go through Bazel, so it
# also works when Bazel cannot load the files, waits for another build or is not
# installed. The first run downloads it.
set -euo pipefail

version=10.3.0
case "$(uname -s)-$(uname -m)" in
Linux-x86_64) name=linux-amd64 sum=5593d3228f4b1d81a43d6f9672dccd9c09bb760352e5c990250475f03f541e0a ;;
Linux-aarch64) name=linux-arm64 sum=fd1aac1714bd0beb9a905b780151e305ec550f0acf2e039677015f06703dea25 ;;
Darwin-x86_64) name=darwin-amd64 sum=3a1d2225c7f7c98a0056b854b6bb7dd284d26dc100f49ccdbbc3a68365fcf38c ;;
Darwin-arm64) name=darwin-arm64 sum=acd6c073fe7fba522e01493d624bef9ce10fb9792fc49edf8447a8e17983b2ac ;;
*) echo "No pinned buildifier for $(uname -sm)" >&2; exit 1 ;;
esac

tool="${XDG_CACHE_HOME:-$HOME/.cache}/verona-tools/buildifier-$version"
if [[ ! -x $tool ]]; then
    mkdir -p "${tool%/*}"
    # Two hooks can get here at once, so each renames its own finished copy.
    new=$(mktemp "$tool.XXXXXX")
    trap 'rm -f "$new"' EXIT
    curl -fsSL --retry 3 -o "$new" \
        "https://github.com/bazelbuild/buildtools/releases/download/v$version/buildifier-$name"
    if command -v sha256sum >/dev/null; then check=(sha256sum); else check=(shasum -a 256); fi
    echo "$sum  $new" | "${check[@]}" --check --status || { echo "buildifier $version has the wrong checksum" >&2; exit 1; }
    chmod 755 "$new"
    mv "$new" "$tool"
fi
exec "$tool" "$@"
