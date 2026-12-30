"""Fail on a Rust test that names the machine's python3."""

import re
import sys
from collections import Counter
from pathlib import Path


COMMENT = re.compile(r"^\s*//")

# Lines that name it on purpose, for each file.
ALLOWED = {
    # The helper: the name under Cargo, and the pinned interpreter's path.
    "crates/verona-testkit/src/checkout.rs": 2,
    # The same choice in a crate that cannot use the helper.
    "crates/verona-process/tests/run.rs": 1,
    # Only Cargo runs this test.
    "crates/verona-log/tests/ui.rs": 1,
    # A sample of what Python prints.
    "crates/verona-hooks/src/command/tests.rs": 1,
}


def main():
    sources = sorted(Path("crates").glob("**/*.rs"))
    if not sources:
        sys.exit("Found no Rust source under crates")
    found = [
        (path.as_posix(), f"{path}:{number}: {line.strip()}")
        for path in sources
        for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1)
        if "python3" in line and not COMMENT.search(line)
    ]
    counts = Counter(path for path, _ in found)
    wrong = {path for path in counts.keys() | ALLOWED.keys() if counts[path] != ALLOWED.get(path, 0)}
    if wrong:
        sys.exit(
            "Start Python with verona_testkit::checkout::python() (docs/build.md), "
            "or correct ALLOWED in this test:\n"
            + "\n".join([line for path, line in found if path in wrong] or sorted(wrong))
        )
    print(f"{len(sources)} files name python3 only where they should.")


if __name__ == "__main__":
    main()
