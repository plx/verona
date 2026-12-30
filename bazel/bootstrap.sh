#!/usr/bin/env bash
# Install the tools that `just` recipes start. Bazel fetches everything else:
# compilers, linkers, Python and the test fixtures. Safe to run again.
set -euo pipefail

# Keep in step with .github/workflows/ci.yml.
hk=2.16.0
actionlint=1.7.12
cargo_deny=0.22.3

has() { command -v "$1" >/dev/null; }

if ! has bazel; then
    if has brew; then
        brew install bazelisk
    else
        case "$(uname -s)-$(uname -m)" in
        Linux-x86_64) arch=amd64 sum=22e7d3a188699982f661cf4687137ee52d1f24fec1ec893d91a6c4d791a75de8 ;;
        Linux-aarch64) arch=arm64 sum=8ded44b58a0d9425a4178af26cf17693feac3b87bdcfef0a2a0898fcd1afc9f2 ;;
        *) echo "Install Bazelisk for $(uname -sm) by hand: https://github.com/bazelbuild/bazelisk" >&2; exit 1 ;;
        esac
        mkdir -p "$HOME/.local/bin"
        curl -fsSL --retry 3 -o "$HOME/.local/bin/bazel.new" \
            "https://github.com/bazelbuild/bazelisk/releases/download/v1.28.1/bazelisk-linux-$arch"
        echo "$sum  $HOME/.local/bin/bazel.new" | sha256sum --check --quiet
        chmod +x "$HOME/.local/bin/bazel.new"
        mv "$HOME/.local/bin/bazel.new" "$HOME/.local/bin/bazel"
        has bazel || echo "Add $HOME/.local/bin to PATH." >&2
        export PATH="$HOME/.local/bin:$PATH"
    fi
fi

# rust-analyzer, dependency edits, the audit and Clippy's fixes use Cargo.
if ! has cargo; then
    echo "Install Rust from https://rustup.rs. rust-toolchain.toml picks the version." >&2
    exit 1
fi
has hk || cargo install hk --version "$hk" --locked
has typos || cargo install typos-cli --locked
has cargo-deny || cargo install cargo-deny --version "$cargo_deny" --locked
if ! has actionlint; then
    if has brew; then
        brew install actionlint
    elif has go; then
        go install "github.com/rhysd/actionlint/cmd/actionlint@v$actionlint"
    else
        echo "Install actionlint $actionlint: https://github.com/rhysd/actionlint" >&2
    fi
fi

bash bazel/buildifier.sh -version
bash bazel/limits.sh
bazel --version
