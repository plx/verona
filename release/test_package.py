"""Negative controls for the offline release checks (#300)."""

import hashlib
import io
import json
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import unittest

import notices
import package


class ReleaseChecks(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)

    def archive(self, missing=None):
        name = "verona-cli-fixture"
        output = self.root / f"{name}.tar.xz"
        with tarfile.open(output, "w:xz") as archive:
            for source in package.FILES:
                if source.name != missing:
                    archive.add(source, arcname=f"{name}/{source.name}")
            entry = tarfile.TarInfo(f"{name}/verona")
            archive.addfile(entry, io.BytesIO())
        digest = hashlib.sha256(output.read_bytes()).hexdigest()
        output.with_suffix(".xz.sha256").write_text(f"{digest} *{output.name}\n")
        return output

    def test_preview_binary_cannot_pass_as_a_release(self):
        archive = self.archive()
        package.check_archive(self.root, "fixture", preview=True)
        with self.assertRaisesRegex(ValueError, "Missing executable"):
            package.check_archive(self.root, "fixture")
        with archive.open("ab") as output:
            output.write(b"changed")
        with self.assertRaisesRegex(ValueError, "Bad checksum"):
            package.check_archive(self.root, "fixture", preview=True)

    def test_missing_notices_fail_even_with_correct_checksum(self):
        for missing in ["NOTICE-CODEX", "THIRD-PARTY-NOTICES.txt"]:
            self.archive(missing)
            with self.assertRaisesRegex(ValueError, missing):
                package.check_archive(self.root, "fixture", preview=True)

    def test_dist_blank_lines_do_not_break_strict_digest_checks(self):
        archive = self.archive()
        sidecar = archive.with_suffix(".xz.sha256")
        expected = sidecar.read_bytes()
        sidecar.write_bytes(expected + b"\n")
        package.check_archive(self.root, "fixture", preview=True)
        self.assertEqual(sidecar.read_bytes(), expected)

    def test_combined_checksums_require_every_archive_once(self):
        path = self.root / "sha256.sum"
        checksums = {"arm": "a", "intel": "i"}
        for bad in ["a *arm\n", "a *arm\ni *intel\ni *intel\n", "a *arm\ni *other\n"]:
            path.write_text(bad)
            with self.assertRaisesRegex(ValueError, "Bad checksum"):
                package.verify_checksums(path, checksums)
            self.assertEqual(path.read_text(), bad)
        path.write_text("i *intel\n\na *arm\n\n")
        package.verify_checksums(path, checksums)
        self.assertEqual(path.read_text(), "a *arm\ni *intel\n")

    def test_missing_license_for_new_upstream_revision_fails(self):
        data = {"name": "sample", "repository": "https://github.com/example/sample"}
        record = {"id": "MIT", "source_path": None, "text": "generic template"}
        (self.root / ".cargo_vcs_info.json").write_text(json.dumps({"git": {"sha1": "new"}}))
        with self.assertRaisesRegex(ValueError, "Missing upstream notice"):
            notices.license_text(record, data, self.root, {})

    def test_tag_must_match_workspace_version(self):
        command = [sys.executable, "release/package.py", "preview", "--tag", "vwrong"]
        result = subprocess.run(command, text=True, capture_output=True, check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"Expected {package.TAG}", result.stderr)

    def test_wrong_formula_digest_cannot_pass(self):
        (self.root / "verona-cli-installer.sh").write_text(f"# {package.DOWNLOAD}\n")
        (self.root / "verona.rb").write_text(f'url "{package.DOWNLOAD}/example"\nsha256 "old"\n')
        with self.assertRaisesRegex(ValueError, "Incorrect Homebrew"):
            package.verify_installers(self.root, {"example": "new"}, preview=True)


if __name__ == "__main__":
    unittest.main()
