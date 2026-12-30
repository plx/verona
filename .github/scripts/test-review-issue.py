"""Exercise the read-only issue report in a disposable checkout (#1042)."""

import json
import subprocess
import sys
import tempfile
from pathlib import Path


SCRIPT = Path(__file__).with_name("review-issue.py").absolute()


def check(root):
    def report(*args, payload=None):
        return subprocess.check_output([sys.executable, SCRIPT, *args], cwd=root,
                                       input=json.dumps(payload), text=True)

    def event(body):
        return report("--event", payload={"repository": {"full_name": "test/verona"},
                                          "pull_request": {"body": body}})

    subprocess.run(["git", "init", "-q"], cwd=root, check=True)
    crate = root / "crates/example"
    (crate / "src").mkdir(parents=True)
    (root / "AGENTS.md").write_text(
        "See #110. [example](https://github.com/other/project/issues/11)\n"
        "- The hash stays the same. #11 types it and keeps that form.\n"
        "- See [#12](https://github.com/plx/verona/issues/12).\n")
    (crate / "REVIEW.md").write_text("- Today the reader keeps\n  two copies (#11).\n")
    (root / "GLOSSARY.md").write_text(
        "| Type | Planned change |\n| --- | --- |\n| One | #11, #12 |\n| Two (#13) | |\n")
    source = crate / "src/lib.rs"
    source.write_text(
        "//! Old fixture (#12) before #13.\n"
        "#[deprecated(note = \"use New, #11\")]\n"
        "#[expect(\n    deprecated,\n    reason = \"#11\"\n)]\n"
        "// jscpd:ignore-start kept for <wire>, #11\n"
        "// jscpd:ignore-end\n")

    def files():
        return {path: path.read_bytes() for path in root.rglob("*") if path.is_file()}

    before = files()
    active, history = report("11").split("Historical")
    assert "crates/example/REVIEW.md:2" in active and "Today the reader keeps" in active
    assert "GLOSSARY.md:3" in active and "#110" not in active + history
    assert "AGENTS.md:2" in active and "keeps that form" in active
    for line in [2, 5, 7]:
        assert f"lib.rs:{line}" in active
    assert "lib.rs" not in history
    assert "lib.rs:1" in report("12").split("Historical")[1]
    assert "GLOSSARY.md:4" not in report("13").split("Historical")[0]
    assert "No references" in report("999")

    assert not report("--event", payload={}).strip()
    for body in [None, "", "Part of #11", "Closes other/project#11", "`Closes #11`",
                 "<!--\nFixes #11\n-->", "```md\nCloses #11\n```", "    Closes #11",
                 "~~~\nFixes #11\n~~~", "> Closes #11", "<code>Resolves #11</code>"]:
        assert not event(body).strip(), body
    summary = event("Part of #110\nCLOSES: #11, resolves test/verona#12. Fixes #11.\n"
                    "<!-- resolves #99 --> `closes #14`\nfixed #999")
    assert summary.count("## Issue #") == 3 and "## Issue #110" not in summary
    assert "## Issue #12" in summary and "## Issue #999" in summary
    assert "&lt;wire&gt;" in summary and "<wire>" not in summary
    assert "## Issue #11" in event("```text\n<!-- example\n```\nCloses #11")
    assert not event("<!--\n```text\n-->\n`Fixes #11`")
    assert before == files()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        check(Path(directory))
    print("Issue reference and pull request fixtures passed.")
