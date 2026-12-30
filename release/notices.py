"""Generate the CLI's distribution notices from the locked registry sources (#300)."""

import json
import subprocess
import tempfile
from collections import defaultdict
from pathlib import Path

import tomllib

OUTPUT = Path("target/release-notices/THIRD-PARTY-NOTICES.txt")


def inventory():
    # Use the same license preferences as the audit. cargo-deny remains
    # responsible for enforcing package versions on individual exceptions.
    policy = tomllib.loads(Path("deny.toml").read_text())["licenses"]
    targets = tomllib.loads(Path("dist-workspace.toml").read_text())["dist"]["targets"]
    tree = subprocess.check_output(
        [
            "cargo",
            "tree",
            "--locked",
            "--offline",
            "--package",
            "verona-cli",
            "--edges",
            "normal,build",
            "--prefix",
            "none",
            "--format",
            "{p}",
            *(arg for target in targets for arg in ("--target", target)),
        ],
        text=True,
    )
    expected = {
        (name, version.removeprefix("v"))
        for line in tree.splitlines()
        if line.strip()
        for name, version in [line.split()[:2]]
    }
    config = [
        f"accepted = {json.dumps(policy['allow'])}",
        f"targets = {json.dumps(targets)}",
        "ignore-dev-dependencies = true",
    ]
    for exception in policy["exceptions"]:
        name, _, version = exception["crate"].partition("@")
        if any(n == name and (not version or version == v) for n, v in expected):
            config.extend([f"[{name}]", f"accepted = {json.dumps(exception['allow'])}"])
    with tempfile.TemporaryDirectory() as temp:
        path = Path(temp) / "about.toml"
        path.write_text("\n".join(config) + "\n", encoding="utf-8")
        data = json.loads(
            subprocess.check_output(
                [
                    "cargo",
                    "about",
                    "generate",
                    "--locked",
                    "--offline",
                    "--fail",
                    "--config",
                    path,
                    "--format",
                    "json",
                    "--manifest-path",
                    "crates/verona-cli/Cargo.toml",
                ]
            )
        )
    found = {(p["package"]["name"], p["package"]["version"]) for p in data["crates"]}
    if expected - found:
        raise ValueError(f"Missing packages in inventory: {sorted(expected - found)}")
    return data


def license_text(record, package, directory, supplements):
    # The AWS-LC distributions carry several licenses in one file.
    if package["name"] in {"aws-lc-rs", "aws-lc-sys"}:
        return (directory / "LICENSE").read_text(encoding="utf-8")
    if record["source_path"] or record["id"] == "Apache-2.0":
        return record["text"]

    # A few crates ship without their repository's LICENSE. Generic SPDX
    # templates for these omit the author's actual copyright notice.
    vcs = json.loads((directory / ".cargo_vcs_info.json").read_text())
    repo = package["repository"].removesuffix(".git")
    source = f"{repo}/blob/{vcs['git']['sha1']}/LICENSE"
    if source not in supplements:
        raise ValueError(f"Missing upstream notice for {package['name']} at {source}")
    return supplements[source]


def render(data):
    supplements = {}
    for path in Path(__file__).with_name("notices").glob("*.txt"):
        text = path.read_text(encoding="utf-8")
        supplements[text.splitlines()[0]] = text

    def identity(package):
        return f"{package['name']} {package['version']}"

    packages = {
        identity(row["package"]): row["package"] for row in data["crates"] if row["package"]["source"] is not None
    }
    grouped = defaultdict(set)
    covered = set()
    for record in data["licenses"]:
        for item in record["used_by"]:
            name = identity(item["crate"])
            if name not in packages:
                continue
            package = packages[name]
            directory = Path(package["manifest_path"]).parent
            text = license_text(record, package, directory, supplements).strip()
            if not text:
                raise ValueError(f"Empty license for {name}")
            grouped[text].add(name)
            covered.add(name)

    if not packages or packages.keys() != covered:
        raise ValueError(f"Incomplete license inventory: {sorted(packages.keys() - covered)}")

    for name, package in packages.items():
        for path in Path(package["manifest_path"]).parent.iterdir():
            if path.is_file() and path.name.upper().startswith(("NOTICE", "COPYRIGHT", "THIRD_PARTY", "THIRD-PARTY")):
                grouped[path.read_text(encoding="utf-8").strip()].add(name)

    lines = ["Verona third-party notices", "", "CLI dependencies across release targets", ""]
    for name, package in sorted(packages.items()):
        lines.append(f"{name}  {package['license']}")
    for text, users in sorted(grouped.items()):
        lines.extend(["", "=" * 72, ", ".join(sorted(users)), "", text])
    return "\n".join(lines) + "\n"


if __name__ == "__main__":
    notices = render(inventory())
    OUTPUT.parent.mkdir(parents=True, exist_ok=True)
    OUTPUT.write_text(notices, encoding="utf-8")
