"""Choose the tests that a change can affect, with bazel-diff.

Prints the labels to a file, one per line, and `mode=all|some|none` for
$GITHUB_OUTPUT. Any doubt means `all`: a failed query, an unknown base, or a
change that the target graph does not describe, such as .bazelrc.

The hashes of a commit never change, so --cache keeps them by commit. Main
fills it, and a pull request then hashes only its own tree.
"""

import argparse
import os
import re
import subprocess
import sys
import time
from contextlib import contextmanager
from pathlib import Path

# These choose how Bazel runs, how it lints or what the hashes mean. No target
# names them, and the hashes leave out the Python packages that uv.lock pins.
# MODULE.bazel registers the toolchains, which bazel-diff can see only from
# Bazel 9.4 on. A new crate version changes just its lockfile.
EVERYTHING = re.compile(
    r"^(\.bazelrc|\.bazelversion|\.bazelignore|MODULE\.bazel|clippy\.toml|rustfmt\.toml"
    r"|pyproject\.toml|uv\.lock|bazel/ci/.*|\.github/actions/.*|\.github/workflows/ci\.yml)$"
)

# Third-party crates count one by one. The hub's extension is used only
# through labels, so a new crate version affects just the crates that use it.
FLAGS = [
    "--fineGrainedHashExternalRepos=@crates,@nono_crates,@acp_sdk_crates",
    "--labelOnlyModuleExtensions=@rules_rs//rs:extensions.bzl%crate",
    "--partialGraph",
    # A member's manifest sets the features of crates that others share, so
    # derive nothing from the base when one changes.
    "--partialGraphRebuildPattern=Cargo.toml",
]


def git(*args):
    return subprocess.check_output(["git", *args], text=True).strip()


@contextmanager
def checked_out(revision):
    """Hold another revision in this checkout, which keeps one Bazel server."""
    branch = subprocess.run(
        ["git", "symbolic-ref", "--quiet", "--short", "HEAD"], stdout=subprocess.PIPE, text=True, check=False
    ).stdout.strip()
    back = [branch] if branch else ["--detach", git("rev-parse", "HEAD")]
    git("checkout", "--quiet", "--detach", revision)
    try:
        yield
    finally:
        # Never go on to test the wrong revision.
        if subprocess.run(["git", "checkout", "--quiet", *back], check=False).returncode:
            sys.exit(f"cannot return to {back[-1]}")


def hashes(tool, output, base=None):
    started = time.monotonic()
    command = [tool, "generate-hashes", "-w", os.getcwd(), "-b", "bazel", *FLAGS]
    if base:
        command.append(f"--baseHashes={base}")
    partial = output.with_suffix(".partial")
    subprocess.run([*command, partial], check=True)
    partial.rename(output)
    print(f"hashed {output.stem} in {time.monotonic() - started:.0f} s", file=sys.stderr)


def select(options):
    base = git("rev-parse", "--verify", options.base + "^{commit}")
    head = git("rev-parse", "HEAD")
    if git("status", "--porcelain"):
        # The hashes are kept by commit, so they must describe one. A new file
        # can be a new target.
        print("there are uncommitted or untracked files", file=sys.stderr)
        return None
    changed = git("diff", "--name-only", base, head).splitlines()
    for path in changed:
        if EVERYTHING.match(path):
            print(f"{path} changed, which no target describes", file=sys.stderr)
            return None
    tool = Path(options.bazel_diff).absolute()
    before = options.cache / f"{base}.json"
    after = options.cache / f"{head}.json"
    if not before.exists():
        with checked_out(base):
            hashes(tool, before)
    if not after.exists():
        hashes(tool, after, before)
    impacted = options.cache / "impacted.txt"
    subprocess.run(
        [
            tool,
            "get-impacted-targets",
            "-w",
            os.getcwd(),
            "-b",
            "bazel",
            f"--startingHashes={before}",
            f"--finalHashes={after}",
            "--excludeExternalTargets",
            "-o",
            impacted,
        ],
        check=True,
    )
    labels = [line for line in impacted.read_text(encoding="utf-8").splitlines() if line.startswith("//")]
    if not labels:
        return []
    # An explicit label overrides the manual tag, so drop those here. Rules
    # that are not tests still matter: their lints and docs are builds.
    query = options.cache / "query.txt"
    query.write_text(
        "let i = set({}) in kind(rule, $i) except attr(tags, '\\bmanual\\b', $i)".format("\n".join(labels)),
        encoding="utf-8",
    )
    found = subprocess.check_output(["bazel", "query", f"--query_file={query}"], text=True)
    return found.splitlines()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base", required=True, help="revision to compare with, or 'none' to only hash HEAD")
    parser.add_argument("--bazel-diff", required=True)
    parser.add_argument("--cache", type=Path, required=True)
    parser.add_argument("--output", type=Path, default="targets.txt")
    options = parser.parse_args()
    options.cache = options.cache.absolute()
    options.cache.mkdir(parents=True, exist_ok=True)
    if options.base == "none":
        head = options.cache / (git("rev-parse", "HEAD") + ".json")
        try:
            if not head.exists():
                hashes(Path(options.bazel_diff).absolute(), head)
        except (OSError, subprocess.CalledProcessError) as error:
            print(f"cannot hash this revision: {error}", file=sys.stderr)
        return
    try:
        labels = select(options)
    except (OSError, subprocess.CalledProcessError) as error:
        print(f"cannot compare the revisions: {error}", file=sys.stderr)
        labels = None
    mode = "all" if labels is None else "some" if labels else "none"
    options.output.write_text("\n".join(["//..."] if labels is None else labels) + "\n", encoding="utf-8")
    print(f"mode={mode}")
    print(f"{mode}: {'every' if labels is None else len(labels)} target(s)", file=sys.stderr)


if __name__ == "__main__":
    main()
