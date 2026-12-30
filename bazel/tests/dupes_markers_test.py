"""Check the duplicate-code suppressions in every Rust source and test."""

import sys
from pathlib import Path

import dupes


def main():
    paths = [
        path
        for path in sorted(Path("crates").glob("*/**/*.rs"))
        if path.parts[2] in ("src", "tests")
    ]
    if not paths:
        sys.exit("Found no Rust source under crates")
    errors = [
        error
        for path in paths
        for error in dupes.marker_errors(path, path.read_text(encoding="utf-8"))
    ]
    if errors:
        sys.exit("\n".join(errors))


if __name__ == "__main__":
    main()
