"""Choosing targets, against a scratch repository and a stand-in for bazel-diff."""

import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().with_name("select_targets.py")

# Records each call and the commit that was checked out for it.
STAND_IN = """#!{python}
import json, subprocess, sys
from pathlib import Path
head = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
with open({log!r}, "a") as log:
    log.write(json.dumps([head, *sys.argv[1:]]) + "\\n")
if Path({broken!r}).exists():
    sys.exit("broken")
if "generate-hashes" in sys.argv:
    Path(sys.argv[-1]).write_text("{{}}")
elif "get-impacted-targets" in sys.argv:
    Path(sys.argv[-1]).write_text("//a:lib\\n//a:lib_test\\n@crates//b\\n")
else:
    print("//a:lib_test")
"""


class SelectTargets(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        root = Path(scratch.name).resolve()
        self.repo, self.cache, self.output = root / "repo", root / "cache", root / "targets.txt"
        self.log, self.broken = root / "log", root / "broken"
        self.repo.mkdir()
        programs = root / "bin"
        programs.mkdir()
        for name in ["bazel", "bazel-diff"]:
            program = programs / name
            program.write_text(STAND_IN.format(python=sys.executable, log=str(self.log), broken=str(self.broken)))
            program.chmod(0o755)
        self.tool = programs / "bazel-diff"
        self.env = os.environ | {
            "PATH": f"{programs}:{os.environ['PATH']}",
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_AUTHOR_NAME": "a",
            "GIT_AUTHOR_EMAIL": "a@example.invalid",
            "GIT_COMMITTER_NAME": "a",
            "GIT_COMMITTER_EMAIL": "a@example.invalid",
        }
        self.git("init", "--quiet", "--initial-branch=topic")
        self.base = self.commit("README.md")

    def git(self, *args):
        return subprocess.check_output(["git", *args], cwd=self.repo, env=self.env, text=True).strip()

    def commit(self, path):
        file = self.repo / path
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_text(file.read_text() + "x" if file.exists() else "x")
        self.git("add", "--all")
        self.git("commit", "--quiet", "--message", path)
        return self.git("rev-parse", "HEAD")

    def select(self, base="HEAD^"):
        """The mode, the chosen targets and the calls of the stand-in."""
        self.log.write_text("")
        run = subprocess.run(
            [
                sys.executable,
                "-B",
                SCRIPT,
                "--base",
                base,
                "--bazel-diff",
                self.tool,
                "--cache",
                self.cache,
                "--output",
                self.output,
            ],
            cwd=self.repo,
            env=self.env,
            text=True,
            stdout=subprocess.PIPE,
            check=True,
        )
        targets = self.output.read_text().split() if self.output.exists() else []
        return run.stdout.strip(), targets, [json.loads(line) for line in self.log.read_text().splitlines()]

    def test_the_base_is_hashed_at_its_own_commit_and_the_branch_comes_back(self):
        head = self.commit("a/lib.rs")
        mode, targets, calls = self.select()
        self.assertEqual((mode, targets), ("mode=some", ["//a:lib_test"]))
        self.assertEqual([call[0] for call in calls], [self.base, head, head, head])
        self.assertEqual(self.git("symbolic-ref", "--short", "HEAD"), "topic")
        # The next time both are known.
        self.assertEqual(len(self.select()[2]), 2)

    def test_ci_stays_on_a_detached_commit(self):
        head = self.commit("a/lib.rs")
        self.git("checkout", "--quiet", "--detach")
        self.assertEqual(self.select()[0], "mode=some")
        self.assertEqual(self.git("rev-parse", "HEAD"), head)

    def test_a_manifest_makes_bazel_diff_hash_the_whole_graph_again(self):
        # Features of a shared crate can come from any member's manifest.
        self.commit("crates/a/Cargo.toml")
        hashed = [call for call in self.select()[2] if "generate-hashes" in call]
        for call in hashed:
            self.assertIn("--partialGraphRebuildPattern=Cargo.toml", call)

    def test_what_no_target_describes_selects_everything(self):
        for path in [
            ".bazelrc",
            "MODULE.bazel",
            "rustfmt.toml",
            "clippy.toml",
            "pyproject.toml",
            "uv.lock",
            "bazel/ci/select.sh",
            ".github/workflows/ci.yml",
        ]:
            with self.subTest(path):
                self.commit(path)
                self.assertEqual(self.select(), ("mode=all", ["//..."], []))

    def test_a_new_crate_version_does_not_select_everything(self):
        self.commit("MODULE.bazel.lock")
        self.assertEqual(self.select()[0], "mode=some")

    def test_an_uncommitted_or_new_file_selects_everything(self):
        self.commit("a/lib.rs")
        (self.repo / "new_test.rs").write_text("x")
        self.assertEqual(self.select(), ("mode=all", ["//..."], []))

    def test_a_failure_selects_everything_on_the_right_commit(self):
        head = self.commit("a/lib.rs")
        self.broken.write_text("")
        self.assertEqual(self.select()[:2], ("mode=all", ["//..."]))
        self.assertEqual(self.git("rev-parse", "HEAD"), head)
        self.assertEqual(self.select("no-such-revision")[:2], ("mode=all", ["//..."]))
        # A push only records hashes, so it goes on without them.
        self.assertEqual(self.select("none")[0], "")


if __name__ == "__main__":
    unittest.main()
