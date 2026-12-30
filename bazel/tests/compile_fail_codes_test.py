"""Fail on a compile_fail example that names no error code."""

import re
import sys
from pathlib import Path


FENCE = re.compile(r"^\s*//[/!]\s*```[^`]*compile_fail")
CODE = re.compile(r"```[^`]*\bE\d{4}\b")


def main():
    fences = [
        (path, number, line)
        for path in sorted(Path("crates").glob("*/src/**/*.rs"))
        for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1)
        if FENCE.search(line)
    ]
    if not fences:
        sys.exit("Found no compile_fail example under crates/*/src")
    missing = [f"{path}:{number}: {line.strip()}" for path, number, line in fences if not CODE.search(line)]
    if missing:
        sys.exit("Name the expected error, as in compile_fail,E0308:\n" + "\n".join(missing))
    print(f"{len(fences)} compile_fail examples name their errors.")


if __name__ == "__main__":
    main()
