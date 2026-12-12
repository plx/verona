# Binary packages

## Install a tagged release

Choose a version in [GitHub Releases](https://github.com/plx/verona/releases).
A release built by this workflow includes native archives for Apple silicon
and Intel macOS, and for ARM64 and x86-64 Linux with glibc. On Windows, use
the Linux version inside WSL. See [platform support](platforms.md).
If no release is available yet, use the [source build](user-guide.md).

Download `verona-cli-installer.sh` from the release and inspect it. The
installer downloads the corresponding archive. To choose a directory and
leave shell profiles untouched, run the following from the download directory.

```sh
VERONA_CLI_UNMANAGED_INSTALL="$HOME/.local/bin" sh verona-cli-installer.sh
"$HOME/.local/bin/verona" --version
```

For a manual or offline install, download the matching archive and its
`.sha256` file. The example uses Apple silicon. Substitute your target
from the table below.

```sh
shasum -a 256 --strict --check verona-cli-aarch64-apple-darwin.tar.xz.sha256
tar -xf verona-cli-aarch64-apple-darwin.tar.xz
./verona-cli-aarch64-apple-darwin/verona --help
```

| System | Archive target |
| --- | --- |
| Apple silicon | `aarch64-apple-darwin` |
| Intel macOS | `x86_64-apple-darwin` |
| ARM64 Linux | `aarch64-unknown-linux-gnu` |
| x86-64 Linux | `x86_64-unknown-linux-gnu` |

The release also contains a Homebrew formula. To distribute it through a
[Homebrew tap](https://docs.brew.sh/Taps) you maintain, review `verona.rb`
and place it at `Formula/verona.rb` in that tap. Users can then run
`brew install owner/tap/verona` with the tap's actual name. The Verona
workflow publishes the formula as a release asset only.

Retain the bundled license files, Codex notice and `THIRD-PARTY-NOTICES.txt`
when redistributing an archive. The separate Monty worker is installed
independently where needed. See the [worker guide](../crates/verona-script/README.md)
and [dependency audit](dependency-audit.md).

## Verify packages locally

From the workspace root, use Python 3.11 or later, Ruby, the pinned Rust
toolchain, [dist 0.34.0](https://axodotdev.github.io/cargo-dist/book/) and
[cargo-about 0.9.3](https://embarkstudios.github.io/cargo-about/). The setup
script verifies the downloaded tools against pinned SHA-256 digests. It
provides both tools on Apple silicon and x86-64 Linux. On the other targets
install cargo-about separately to generate notices.

```sh
bash release/tools.sh "$PWD/target/release-tools"
export PATH="$PWD/target/release-tools:$PATH"
cargo fetch --locked
python3 release/notices.py
python3 release/package.py preview
python3 -B release/test_package.py
python3 release/package.py host
```

After the tool and crate downloads, these commands work offline. The
preview uses a temporary workspace and empty executable placeholders to
verify all four archive layouts, checksums, installer syntax and formula
URLs. The tests reject missing notices, mismatched checksums and version
drift. The host build creates actual packages in `target/distrib`, runs
the binary from the archive and exercises a fresh installation from a
local file URL in a temporary home. Neither operation creates a Git tag.

The notices generator compares the normal and build dependencies reported
by Cargo with the license inventory on all four targets. Some registry
packages omit their upstream copyright notice. The files in
[`release/notices`](../release/notices/) supply the original licenses
for the exact source commits identified by the packages' Cargo VCS
metadata. When the generator identifies a new missing license, check its
upstream file at that revision and retain its source URL on the first line.

## Release workflow

[The read-only checks](../.github/workflows/release-checks.yml) exercise
the preview on pull requests affecting packaging. Native builds in
[the release workflow](../.github/workflows/release.yml) require a
maintainer to create a new tag in `plx/verona` of the form `vX.Y.Z`
matching the workspace version on a commit reachable from `main`.
Each native runner verifies its binary and archive. The bundle job combines
the results, checks the formula against all digests and runs the shell
installer locally. Only the final job can attach verified assets to the
existing tag. A version mismatch, missing architecture or failed check
stops the release.
