"""Build and verify Verona release packages locally or in the tag workflow (#300)."""

import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import tarfile
import tempfile
from pathlib import Path

import tomllib

PACKAGE = tomllib.loads(Path("Cargo.toml").read_text())["workspace"]["package"]
DIST = tomllib.loads(Path("dist-workspace.toml").read_text())["dist"]
VERSION = PACKAGE["version"]
TAG = f"v{VERSION}"
DOWNLOAD = f"{PACKAGE['repository']}/releases/download/{TAG}"
FILES = [
    Path("README.md"),
    Path("LICENSE"),
    Path("LICENSE-APACHE"),
    Path("LICENSE-MIT"),
    Path("crates/verona-tools-patch/LICENSE-CODEX"),
    Path("crates/verona-tools-patch/NOTICE-CODEX"),
    Path("target/release-notices/THIRD-PARTY-NOTICES.txt"),
]


def verify(condition, message):
    if not condition:
        raise ValueError(message)


def verify_checksums(path, checksums):
    # dist 0.34 adds empty lines. macOS shasum --strict rejects them even
    # when every digest matches. Validate the entire inventory first.
    records = [line for line in path.read_text().splitlines() if line]
    expected = [f"{checksums[name]} *{name}" for name in sorted(checksums)]
    verify(sorted(records) == sorted(expected), f"Bad checksum inventory in {path.name}")
    path.write_text("\n".join(expected) + "\n")


def build(target_dir, kind, host=None):
    command = [
        "dist",
        "build",
        "--tag",
        TAG,
        "--artifacts",
        kind,
        "--no-local-paths",
        "--output-format=json",
    ]
    if host:
        command.extend(["--target", host])
    env = dict(os.environ, CARGO_TARGET_DIR=str(target_dir.resolve()), CARGO_NET_OFFLINE="true")
    raw = subprocess.check_output(command, env=env, cwd=target_dir.parent)
    manifest = json.loads(raw)
    verify(manifest["dist_version"] == DIST["cargo-dist-version"], "Wrong dist version")
    verify(manifest["announcement_tag"] == TAG, "Inconsistent announcement tag")
    if kind == "local":
        (target_dir / "distrib" / f"{host}-dist-manifest.json").write_bytes(raw)


def check_archive(output, triple, preview=False, native=False):
    name = f"verona-cli-{triple}"
    file = output / f"{name}.tar.xz"
    with file.open("rb") as stream:
        checksum = hashlib.file_digest(stream, "sha256").hexdigest()
    verify_checksums(file.with_suffix(".xz.sha256"), {file.name: checksum})
    expected = {f"{name}/{path.name}": path for path in FILES}
    expected[f"{name}/verona"] = None
    with tarfile.open(file, "r|xz") as archive:
        for member in archive:
            if member.isdir() and member.name == name:
                continue
            verify(member.isfile() and member.name in expected, f"Unexpected {member.name}")
            source = expected.pop(member.name)
            if source:
                data = archive.extractfile(member).read()
                verify(data and data == source.read_bytes(), f"Bad {source.name} in {name}")
            elif not preview:
                verify(member.size and member.mode & 0o111, f"Missing executable in {name}")
                if native:
                    with tempfile.TemporaryDirectory() as home:
                        executable = Path(home) / "verona"
                        with executable.open("wb") as dest:
                            shutil.copyfileobj(archive.extractfile(member), dest)
                        executable.chmod(0o755)
                        smoke_binary(executable, {"HOME": home, "PATH": "/usr/bin:/bin"})
    verify(not expected, f"Missing files in {name}: {sorted(expected)}")
    return file.name, checksum


def smoke_binary(executable, env):
    version = subprocess.check_output([executable, "--version"], env=env, text=True)
    verify(version.strip() == f"verona {VERSION}", f"Wrong version: {version}")
    subprocess.run([executable, "--help"], env=env, check=True, stdout=subprocess.DEVNULL)


def smoke_install(output):
    # Test the generated installer on a local archive with no Rust toolchain,
    # network endpoint, preexisting user settings or shell profile changes.
    with tempfile.TemporaryDirectory() as home:
        root = Path(home)
        env = {
            "HOME": home,
            "TMPDIR": home,
            "PATH": "/usr/bin:/bin:/usr/sbin:/sbin",
            "VERONA_CLI_DOWNLOAD_URL": output.resolve().as_uri(),
            "VERONA_CLI_UNMANAGED_INSTALL": str(root / "bin"),
        }
        subprocess.run(["/bin/sh", output / "verona-cli-installer.sh"], env=env, check=True)
        smoke_binary(root / "bin" / "verona", env)


def verify_installers(output, checksums, preview=False):
    shell = output / "verona-cli-installer.sh"
    formula = output / "verona.rb"
    subprocess.run(["/bin/sh", "-n", shell], check=True)
    subprocess.run(["ruby", "-c", formula], check=True)
    installer = shell.read_text()
    verify(DOWNLOAD in installer, "Wrong installer download URL")
    pairs = re.findall(r'url "([^"]+)"\s+sha256 "(\w+)"', formula.read_text())
    expected = {f"{DOWNLOAD}/{name}": checksum for name, checksum in checksums.items()}
    verify(dict(pairs) == expected, "Incorrect Homebrew URLs or checksums")
    verify_checksums(output / "sha256.sum", checksums)
    for name, digest in checksums.items():
        verify(name in installer, f"Missing installer entry for {name}")
        if not preview:
            verify(digest in installer, f"Missing installer checksum for {name}")
    if not preview:
        smoke_install(output)


def package(mode, target):
    output = target / "distrib"
    host = subprocess.check_output(["rustc", "-vV"], text=True).split("host: ")[1].split()[0]
    verify(host in DIST["targets"], f"Unsupported packaging host {host}")
    triples = [host] if mode in {"local", "host"} else DIST["targets"]
    if mode == "preview":
        build(target, "lies")
    if mode in {"local", "host"}:
        build(target, "local", host)
    if mode in {"bundle", "host"}:
        for triple in triples:
            verify((output / f"{triple}-dist-manifest.json").is_file(), f"Missing {triple}")
        build(target, "global", host if mode == "host" else None)
    checksums = dict(
        check_archive(output, t, preview=mode == "preview", native=mode in {"host", "local"}) for t in triples
    )
    if mode != "local":
        verify_installers(output, checksums, mode == "preview")
    print(f"Verified {mode} packages for {TAG}: {', '.join(triples)}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=("preview", "host", "local", "bundle"))
    parser.add_argument("--tag", default=TAG)
    args = parser.parse_args()
    verify(args.tag == TAG, f"Expected {TAG}, got {args.tag}")
    if args.mode == "preview":
        # dist writes to workspace/target/distrib even with CARGO_TARGET_DIR
        # set. Isolate empty preview binaries from real packages.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for name in ["Cargo.toml", "Cargo.lock", "dist-workspace.toml", "rust-toolchain.toml"]:
                shutil.copy(name, root / name)
            for path in FILES:
                if path.parent == Path("."):
                    shutil.copy(path, root / path)
            (root / "target").mkdir()
            for path in (Path("crates"), Path("target/release-notices")):
                (root / path).symlink_to(path.resolve(), target_is_directory=True)
            package(args.mode, root / "target")
    else:
        package(args.mode, Path("target"))
