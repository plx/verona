"""Choose the tests that a change can affect, with bazel-diff.

Prints the labels to a file, one per line, and `mode=all|some|none` for
$GITHUB_OUTPUT. Any doubt means `all`: a failed query, an unknown base, or a
change that the target graph does not describe, such as .bazelrc.

The hashes of a commit never change, so --cache keeps them by commit. Main
fills it, and a pull request then hashes only its own tree.
"""

import argparse
import os
from pathlib import Path
import re
import subprocess
import sys
import time


# These choose how Bazel runs or what the hashes mean, and appear in no target.
EVERYTHING = re.compile(
    r"^(\.bazelrc|\.bazelversion|\.bazelignore|bazel/ci/.*|\.github/actions/.*|\.github/workflows/ci\.yml)$"
)

# Third-party crates count one by one. The hub's extension is used only
# through labels, so a new crate version affects just the crates that use it.
FLAGS = [
    "--fineGrainedHashExternalRepos=@crates,@nono_crates,@acp_sdk_crates",
    "--labelOnlyModuleExtensions=@rules_rs//rs:extensions.bzl%crate",
    "--partialGraph",
]


def git(*args):
    return subprocess.check_output(["git", *args], text=True).strip()


def hashes(tool, output, base=None):
    started = time.monotonic()
    command = [tool, "generate-hashes", "-w", ".", "-b", "bazel", *FLAGS]
    if base:
        command.append(f"--baseHashes={base}")
    partial = output.with_suffix(".partial")
    subprocess.run([*command, partial], check=True)
    partial.rename(output)
    print(f"hashed {output.stem} in {time.monotonic() - started:.0f} s", file=sys.stderr)


def select(options):
    base = git("rev-parse", "--verify", options.base + "^{commit}")
    head = git("rev-parse", "HEAD")
    changed = git("diff", "--name-only", base, head).splitlines()
    for path in changed:
        if EVERYTHING.match(path):
            print(f"{path} changed, which no target describes", file=sys.stderr)
            return None
    tool = Path(options.bazel_diff).absolute()
    before = options.cache / f"{base}.json"
    after = options.cache / f"{head}.json"
    if not before.exists():
        # One checkout keeps one Bazel server and output directory.
        git("checkout", "--quiet", "--detach", base)
        try:
            hashes(tool, before)
        finally:
            git("checkout", "--quiet", "--detach", head)
    if not after.exists():
        hashes(tool, after, before)
    impacted = options.cache / "impacted.txt"
    subprocess.run([tool, "get-impacted-targets", "-w", ".", "-b", "bazel",
                    f"--startingHashes={before}", f"--finalHashes={after}",
                    "--excludeExternalTargets", "-o", impacted], check=True)
    labels = [line for line in impacted.read_text(encoding="utf-8").splitlines()
              if line.startswith("//")]
    if not labels:
        return []
    # An explicit label overrides the manual tag, so drop those here. Rules
    # that are not tests still matter: their lints and docs are builds.
    query = options.cache / "query.txt"
    query.write_text("let i = set({}) in kind(rule, $i) except attr(tags, '\\bmanual\\b', $i)"
                     .format("\n".join(labels)), encoding="utf-8")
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
    # `bazel run` starts elsewhere and names the checkout here.
    os.chdir(os.environ.get("BUILD_WORKSPACE_DIRECTORY", "."))
    if options.base == "none":
        head = options.cache / (git("rev-parse", "HEAD") + ".json")
        if not head.exists():
            hashes(Path(options.bazel_diff).absolute(), head)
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
