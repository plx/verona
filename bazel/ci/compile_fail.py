"""Check on nightly that every compile_fail example fails with its own error.

Stable rustdoc ignores the error code after `compile_fail`. This runs the
doctests of each crate that has such an example, and then looks for each one's
own result line, such as

    test crates/a/src/b.rs - b::C (line 7) - compile fail ... ok

because rustdoc says nothing about an example that it leaves out.
//bazel/tests:compile_fail_codes_test checks that each names its error.
"""

import os
import re
import subprocess
import sys
from pathlib import Path

FENCE = re.compile(r"^\s*//[/!]\s*```[^`]*compile_fail")
RESULT = re.compile(r"^test (\S+) - .*\(line (\d+)\) - compile fail \.\.\. ok$", re.MULTILINE)


def main():
    os.chdir(Path(__file__).resolve().parents[2])
    fences = {
        (str(path), number)
        for path in Path("crates").glob("*/src/**/*.rs")
        for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1)
        if FENCE.search(line)
    }
    if not fences:
        sys.exit("Found no compile_fail example under crates/*/src")
    crates = sorted({path.split("/")[1] for path, _ in fences})
    run = subprocess.run(
        [
            "bazel",
            "test",
            "--config=nightly",
            "--test_output=all",
            *(f"//crates/{crate}:doc_tests" for crate in crates),
        ],
        stdout=subprocess.PIPE,
        text=True,
        check=False,
    )
    sys.stdout.write(run.stdout)
    if run.returncode:
        sys.exit(run.returncode)
    missing = fences - {(path, int(line)) for path, line in RESULT.findall(run.stdout)}
    for path, line in sorted(missing):
        prefix = f"::error file={path},line={line}::" if "GITHUB_ACTIONS" in os.environ else f"{path}:{line}: "
        print(f"{prefix}This compile_fail example did not run")
    if missing:
        sys.exit(1)
    print(f"All {len(fences)} compile_fail examples in {len(crates)} crates fail with the errors they name.")


if __name__ == "__main__":
    main()
