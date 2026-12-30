"""Versions that Bazel, Cargo and the workflows each spell out must agree."""

import re
import tomllib
import unittest
from pathlib import Path


def read(path):
    return Path(path).read_text(encoding="utf-8")


def only(pattern, text):
    found = set(re.findall(pattern, text))
    if len(found) != 1:
        raise AssertionError(f"expected one value for {pattern}, found {sorted(found)}")
    return found.pop()


class Versions(unittest.TestCase):
    def setUp(self):
        self.package = tomllib.loads(read("Cargo.toml"))["workspace"]["package"]
        self.module = read("MODULE.bazel")
        self.defs = read("bazel/rust/defs.bzl")

    def test_the_macro_has_the_package_version(self):
        self.assertEqual(only(r'(?m)^VERSION = "(.+)"', self.defs), self.package["version"])
        self.assertEqual(only(r'(?m)^RUST_VERSION = "(.+)"', self.defs), self.package["rust-version"])

    def test_the_default_toolchain_is_the_pinned_one(self):
        channel = tomllib.loads(read("rust-toolchain.toml"))["toolchain"]["channel"]
        default = only(r'toolchains\.toolchain\(\n    edition = "2024",\n    version = "(.+)"', self.module)
        self.assertEqual(default, channel)

    def test_the_msrv_toolchain_is_the_oldest_supported_one(self):
        msrv = only(r'name = "msrv_rust_toolchains",\n    edition = "2024",\n    version = "(.+)"', self.module)
        self.assertEqual(msrv, self.package["rust-version"] + ".0")

    def test_no_cargo_profile_turns_debug_assertions_on(self):
        # Together with a feature they let the log show private values (#1075).
        # A tag build checks the binary itself.
        profiles = tomllib.loads(read("Cargo.toml")).get("profile", {})
        for name, profile in profiles.items():
            for table in [profile, *profile.get("package", {}).values()]:
                self.assertNotIn("debug-assertions", table, name)
        self.assertEqual(profiles["dist"]["inherits"], "release")

    def test_one_nightly_serves_doctests_and_fuzzing(self):
        nightly = only(r'version = "nightly/(.+)"', self.module)
        for path in [".github/workflows/parser-fuzz.yml", "crates/verona-testkit/tests/fuzz-parsers.sh"]:
            self.assertEqual(only(r"nightly-(\d{4}-\d\d-\d\d)", read(path)), nightly, path)


if __name__ == "__main__":
    unittest.main()
