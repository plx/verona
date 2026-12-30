"""Find literal mentions and likely owners in a Verona checkout (#1038)."""

import re
import subprocess
import sys
from pathlib import Path

DECLARATION = re.compile(
    r"^(?:pub(?:\([^)]*\))?\s+)?(?:(?:async|const)\s+)?"
    r"(?:struct|enum|trait|type|fn|const|static|mod)\s+(\w+)"
)


def matches(term):
    # Git limits the search to source and glossaries, including new files
    # but excluding ignored build products. The term never enters a shell.
    result = subprocess.run(
        [
            "git",
            "-c",
            "grep.column=false",
            "grep",
            "--untracked",
            "-n",
            "-I",
            "--no-color",
            "-F",
            "-z",
            "-e",
            term,
            "--",
            "GLOSSARY.md",
            "crates/*/GLOSSARY.md",
            "crates/*/*.rs",
        ],
        stdout=subprocess.PIPE,
        check=False,
    )
    if result.returncode not in (0, 1):
        result.check_returncode()
    # With -z, the path and line number each end in NUL.
    for record in result.stdout.split(b"\n"):
        if record:
            path, number, line = record.decode("utf-8").split("\0", 2)
            yield path, int(number), line.strip()


def search(term, full):
    glossary, definitions, uses = [], [], []
    owners, consumers = set(), set()
    for path, number, line in matches(term):
        if not full and len(line) > 180:
            start = max(0, line.find(term) - 50)
            snippet = line[start : start + 180]
            snippet = ("…" if start else "") + snippet + ("…" if start + 180 < len(line) else "")
        else:
            snippet = line
        hit = f"{path}:{number}  {snippet}"
        if path.endswith("GLOSSARY.md"):
            glossary.append((not line.startswith("|"), hit))
            continue
        crate = path.split("/")[1]
        declaration = DECLARATION.match(line)
        if declaration and term in declaration[1]:
            definitions.append((declaration[1] != term, hit))
            owners.add(crate)
        else:
            uses.append(("/tests/" in path or line.startswith(("//", "use ")), hit))
            consumers.add(crate)

    if not (glossary or definitions or uses):
        print("No literal matches in glossaries or Rust files. Try the behavior or a wire key.")
        return

    guidance = []
    for crate in sorted(owners | consumers, key=lambda name: (name not in owners, name)):
        directory = Path("crates", crate)
        notes = " ".join(
            str(directory / name) for name in ("AGENTS.md", "REVIEW.md", "GLOSSARY.md") if (directory / name).is_file()
        )
        guidance.append((False, f"{notes}\n  bazel test //crates/{crate}/..."))

    for title, rows, limit in [
        ("Glossary", glossary, 4),
        ("Likely definitions", definitions, 6),
        ("Uses and callers", uses, 10),
        ("Crate notes and tests", guidance, 6),
    ]:
        print(f"\n{title} ({len(rows)})")
        rows.sort(key=lambda row: row[0])
        for _, hit in rows if full else rows[:limit]:
            print(hit)
        if not full and len(rows) > limit:
            print(f"… {len(rows) - limit} more")
    if not full:
        print("\nFor all matches, append `all` to the just owners command.")


if __name__ == "__main__":
    if (
        len(sys.argv) not in (2, 3)
        or sys.argv[2:] not in ([], ["all"])
        or not sys.argv[1].strip()
        or sys.argv[1].splitlines() != [sys.argv[1]]
    ):
        sys.exit("Usage: just owners <single-line term> [all]")
    search(sys.argv[1], len(sys.argv) == 3)
