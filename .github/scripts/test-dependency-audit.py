"""Verify the policy rejects both a license and a RustSec advisory (#151)."""

import json
import subprocess
import tempfile
from pathlib import Path


def main():
    with tempfile.TemporaryDirectory() as directory:
        fixture = Path(directory)
        manifest = fixture / "Cargo.toml"
        manifest.write_text(
            '[workspace]\nexclude = ["dev-probe"]\n[package]\nname = "audit-policy-probe"\n'
            'version = "0.1.0"\nlicense = "MIT"\nedition = "2024"\n'
            '[lib]\npath = "lib.rs"\n[dependencies]\ntime = "=0.1.45"\n'
            '[dev-dependencies]\naudit-dev-probe = { path = "dev-probe" }\n',
            encoding="utf-8",
        )
        dev_probe = fixture / "dev-probe"
        dev_probe.mkdir()
        (dev_probe / "Cargo.toml").write_text(
            '[package]\nname = "audit-dev-probe"\nversion = "0.1.0"\n'
            'license = "GPL-3.0-only"\nedition = "2024"\n[lib]\npath = "lib.rs"\n',
            encoding="utf-8",
        )
        (dev_probe / "lib.rs").touch()
        (fixture / "lib.rs").touch()
        # Resolve metadata only. The fixture never compiles or runs the old dependency.
        subprocess.run(
            ["cargo", "metadata", "--format-version", "1", "--manifest-path", manifest],
            stdout=subprocess.DEVNULL,
            check=True,
        )
        result = subprocess.run(
            [
                "cargo",
                "deny",
                "--manifest-path",
                manifest,
                "--config",
                "deny.toml",
                "--frozen",
                "--format",
                "json",
                "check",
                "licenses",
                "advisories",
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            check=False,
        )
    errors = []
    for line in result.stdout.splitlines():
        record = json.loads(line)
        if record["type"] == "diagnostic" and record["fields"]["severity"] == "error":
            errors.append(record["fields"])
    rejected_license = any(
        error["code"] == "rejected"
        and any(graph.get("Krate", {}).get("name") == "audit-dev-probe" for graph in error["graphs"])
        for error in errors
    )
    rejected_advisory = any(
        error["code"] == "vulnerability" and error["advisory"]["id"] == "RUSTSEC-2020-0071" for error in errors
    )
    if result.returncode == 0 or not (rejected_license and rejected_advisory):
        raise SystemExit("Expected both audit failures. Full diagnostics follow.\n" + result.stdout)


if __name__ == "__main__":
    main()
