"""Find remaining work and historical references without contacting GitHub (#1042)."""

import html
import json
import re
import subprocess
import sys
from pathlib import Path

ISSUE = re.compile(r"(?:(?<!\w)#|github\.com/plx/verona/issues/)([1-9][0-9]*)\b", re.IGNORECASE)
CLOSING = re.compile(
    r"\b(?:close[sd]?|fix(?:ed|es)?|resolve[sd]?):?\s+"
    r"(?:(?P<repo>[\w.-]+/[\w.-]+))?#(?P<number>[1-9][0-9]*)\b", re.IGNORECASE)
EXAMPLES = re.compile(
    r"^ {0,3}(?P<fence>`{3,}|~{3,})[^\n]*\n.*?(?:^ {0,3}(?P=fence)[`~]*[ \t]*$|\Z)"
    r"|<!--.*?(?:-->|\Z)|<(?P<tag>code|pre)\b[^>]*>.*?</(?P=tag)>"
    r"|^(?: {4}|\t| {0,3}>)[^\n]*|(?P<span>`+).*?(?P=span)", re.DOTALL | re.MULTILINE | re.IGNORECASE)
PROMISE = re.compile(r"\b(?:today|until|still|remaining|todo|fixme|planned|will|removes?)\b", re.IGNORECASE)
ATTRIBUTE = re.compile(r"^\s*#!?\[\s*(?:expect|deprecated)\b")


def closing_issues(event):
    """Recognize explicit local closing keywords in prose, once per issue."""
    body = (event.get("pull_request") or {}).get("body") or ""
    repo = (event.get("repository") or {}).get("full_name", "").lower()
    # Consume examples in document order. A literal <!-- inside a fenced
    # example must not hide a real closing keyword after the fence.
    body = EXAMPLES.sub(" ", "\n".join(body.splitlines()))
    return list(dict.fromkeys(m["number"] for m in CLOSING.finditer(body)
                              if not m["repo"] or m["repo"].lower() == repo))


def sources():
    names = ["AGENTS.md", "CLAUDE.md", "REVIEW.md", "GLOSSARY.md"]
    paths = names + [f":(glob)crates/*/{name}" for name in names] + ["crates/*.rs"]
    result = subprocess.check_output(["git", "ls-files", "-z", "--cached", "--others",
                                      "--exclude-standard", "--", *paths])
    for name in sorted(set(result.decode().split("\0"))):
        path = Path(name)
        if path.is_file() and not path.is_symlink():
            yield path


def context(path, lines, row, number):
    """Use nearby lines for wrapped prose and multiline Rust attributes."""
    line = lines[row]
    if line.startswith("|"):
        last_cell = line.rstrip().rstrip("|").rsplit("|", 1)[-1]
        planned = path.name == "GLOSSARY.md" and any(
            m[1] == number for m in ISSUE.finditer(last_cell))
        return planned, line
    first, last = row, row
    if path.suffix == ".rs":
        while first and not ATTRIBUTE.match(lines[first]) and row - first < 12:
            if "]" in lines[first - 1] or not lines[first - 1].strip():
                break
            first -= 1
        if ATTRIBUTE.match(lines[first]):
            return True, " ".join(s.strip() for s in lines[first:row + 1])
        return "jscpd:ignore-start" in line or bool(PROMISE.search(line)), line.strip()
    while first and lines[first - 1].strip() and lines[first].startswith(" ") and row - first < 6:
        first -= 1
    while last + 1 < len(lines) and lines[last + 1].startswith(" ") and last - row < 3:
        last += 1
    text = " ".join(s.strip() for s in lines[first:last + 1])
    future = rf"#{number}\s+(?:adds|types|renames|moves|replaces|fixes|unifies|makes|checks)\b"
    return bool(PROMISE.search(text) or re.search(future, text)), text


def reports(numbers):
    hits = {number: ([], []) for number in numbers}
    if not hits:
        return
    for path in sources():
        lines = path.read_text(encoding="utf-8").splitlines()
        for row, line in enumerate(lines):
            if "#" not in line and "/issues/" not in line:
                continue
            for number in {m[1] for m in ISSUE.finditer(line)} & hits.keys():
                active, text = context(path, lines, row, number)
                hits[number][0 if active else 1].append(f"{path}:{row + 1}  {text}")
    for number, (active, history) in hits.items():
        text = ["Likely remaining work", *active, "", "Historical references and other context", *history]
        yield number, "\n".join(text) if active or history else "No references found."


if __name__ == "__main__":
    if sys.argv[1:] == ["--event"]:
        # Only issue numbers select output. Never interpolate the PR body into a command.
        for number, text in reports(closing_issues(json.load(sys.stdin))):
            print(f"## Issue #{number} (advisory)\n\n<pre>{html.escape(text)}</pre>\n")
    elif len(sys.argv) == 2 and re.fullmatch("[1-9][0-9]*", sys.argv[1]):
        for number, text in reports([sys.argv[1]]):
            print(f"Issue #{number}\n{text}")
    else:
        sys.exit("Usage: just review-issue <positive issue number>")
