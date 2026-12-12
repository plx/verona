#!/usr/bin/env bash
# Install the release-only tools into a caller-selected directory (#300).
set -euo pipefail

dest=${1:?supply an output directory}
mkdir -p "$dest"
cd "$dest"
host=$(rustc -vV | sed -n 's/^host: //p')
case "$host" in
    aarch64-apple-darwin) sha=d1eec30e63eed23e5a5bd48fe96eae314799811bffca254ec1d2264638ba1890 ;;
    x86_64-apple-darwin) sha=6aa89bb1e7c18f51ae8b148ce2fc6ab00ac46ed8173d4f2ed9afa12101218773 ;;
    aarch64-unknown-linux-gnu) sha=58efb33edf01342875bfd0c3ce2befa9d73075579ca1b3e5dd75b98c88f92e83 ;;
    x86_64-unknown-linux-gnu) sha=7fee44ff3ff71ed0064b32d4ec62fee6b58bd37c5887b12a86aedddc5af0c7b5 ;;
    *) echo "Unsupported release host $host" >&2; exit 1 ;;
esac

fetch() {
    local path=$1 name=$2 checksum=$3 executable=$4
    curl --proto '=https' --tlsv1.2 --fail --silent --show-error --location --retry 3 \
        "https://github.com/$path/$name" -o "$name"
    printf '%s  %s\n' "$checksum" "$name" | shasum -a 256 --check
    tar -xf "$name" --strip-components=1 "${name%.tar.*}/$executable"
}
fetch axodotdev/cargo-dist/releases/download/v0.34.0 "cargo-dist-$host.tar.xz" "$sha" dist

# The Linux plan job generates one inventory for all four targets.
if [[ "$host" == x86_64-unknown-linux-gnu ]]; then
    fetch EmbarkStudios/cargo-about/releases/download/0.9.3 \
        cargo-about-0.9.3-x86_64-unknown-linux-musl.tar.gz \
        3ad1e94ea1e63d69d1961f4fb15ccbbe9575d906111f96d2cb4dce6df48f71b4 cargo-about
elif [[ "$host" == aarch64-apple-darwin ]]; then
    fetch EmbarkStudios/cargo-about/releases/download/0.9.3 \
        cargo-about-0.9.3-aarch64-apple-darwin.tar.gz \
        45520df8680978a6e7c4023ace0e3f311c73efc208cd68e5a7f4ed4822fa0349 cargo-about
fi
