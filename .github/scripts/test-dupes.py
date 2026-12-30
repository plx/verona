"""Exercise suppression checks and the pinned detector on a scratch history (#1040)."""

import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

SCRIPT = Path(__file__).with_name("dupes.py").absolute()
os.environ["JSCPD"] = os.path.abspath(os.environ["JSCPD"])
START = "// jscpd:ignore-start independent mirror, #123\n"
END = "// jscpd:ignore-end\n"

# Keep an example of the repeated layered-config helpers even after #1041.
HELPERS = """fn scratch() -> TempDir {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    fs::create_dir(dir.path().join(".verona")).unwrap();
    dir
}

fn write(path: &Path, text: &str) {
    fs::write(path, text).expect("write config file");
}
"""


def body(name):
    lines = [f"fn {name}(mut value: usize) -> usize {{"]
    lines.extend(f"    value = {name}_{i}(value);" for i in range(10))
    return "\n".join([*lines, "    value", "}", ""])


def put(root, name, source):
    path = root / "crates" / name
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(source, encoding="utf-8")


def run(root, *args, success=True):
    result = subprocess.run(
        [sys.executable, SCRIPT, *args],
        cwd=root,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        check=False,
    )
    if (result.returncode == 0) != success:
        raise AssertionError(f"{args} exited {result.returncode}\n{result.stdout}")
    return result.stdout


def commit(root):
    subprocess.run(["git", "add", "crates"], cwd=root, check=True)
    subprocess.run(
        [
            "git",
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "fixture",
            "--no-gpg-sign",
        ],
        cwd=root,
        check=True,
    )
    return subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=root, text=True).strip()


def markers(root):
    strings = r"""const A: &str = "escaped \" // jscpd:ignore-start";
const B: &str = r##" "#
    // jscpd:ignore-end
"##;
const C: &[u8] = br#"/* jscpd:ignore-start */"#;
fn borrow<'a>(s: &'a str) -> &'a str { s }
const QUOTE: char = '"';
"""
    put(root, "a/src/messages.rs", strings + START + "fn f() {}\n" + END)
    put(root, "a/tests/other.rs", "/* nested /* ok */ jscpd:ignore-start mirrored (#12). */\n" + END)
    run(root, "markers")
    for source, expected in [
        ("// jscpd:ignore-start (#123)\n" + END, "reason"),
        ("// jscpd:ignore-start mirror\n" + END, "issue"),
        ("// jscpd:ignore-start mirror #0\n" + END, "issue"),
        (START + START + END + END, "nested"),
        (START, "unclosed"),
        (END, "unmatched"),
    ]:
        put(root, "b/src/bad.rs", strings + source)
        output = run(root, "markers", success=False)
        assert "b/src/bad.rs:" in output and expected in output, output
    # A closing marker in a different file cannot complete a range.
    put(root, "a/tests/other.rs", START)
    output = run(root, "check", "HEAD", success=False)
    assert "unclosed" in output and "unmatched" in output, output
    put(root, "a/tests/other.rs", "")
    put(root, "b/src/bad.rs", "")


def exercise(root):
    subprocess.run(["git", "init", "-q"], cwd=root, check=True)
    shutil.copy(SCRIPT.parents[2] / ".jscpd.json", root)
    markers(root)
    for crate in ("a", "b"):
        put(root, f"{crate}/src/old.rs", body("old"))
    put(root, "a/src/original.rs", body("shared"))
    base = commit(root)

    put(root, "b/src/mirror.rs", START + body("shared") + END)
    # Two local copies separated by unrelated code should share one header.
    for name in ("journal", "projector"):
        put(root, f"a/src/{name}.rs", body("project") + body(name) + body("rebuild"))
    put(root, "a/tests/loader.rs", HELPERS)
    put(root, "b/tests/config.rs", HELPERS)
    put(root, "a/tests/vendor/copy.rs", HELPERS)
    put(root, "a/tests/bindings.rs", "// @generated\n" + HELPERS)
    put(root, "b/tests/generated/output.rs", HELPERS)
    run(root, "check", base)
    report = run(root, "report")
    for kind, pair in [
        ("cross-crate", "a/src/old.rs <-> crates/b/src/old.rs"),
        ("same crate", "a/src/journal.rs <-> crates/a/src/projector.rs"),
        ("integration tests", "a/tests/loader.rs <-> crates/b/tests/config.rs"),
    ]:
        header = f"[{kind}] crates/{pair}"
        assert report.count(header) == 1, report
        ranges = 2 if kind == "same crate" else 1
        assert re.search(re.escape(header) + r"\n  \d+-\d+ <-> \d+-\d+" * ranges, report), report
    assert not any(name in report for name in ["mirror.rs", "vendor/", "bindings.rs", "output.rs"]), report

    # Advance HEAD so only the original event base still sees the addition.
    put(root, "b/src/copy.rs", body("shared"))
    head = commit(root)
    output = run(root, "check", base, success=False)
    assert base in output and "copy.rs" in output, output
    run(root, "check", head)
    assert "Cannot resolve base" in run(root, "check", "missing", success=False)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        exercise(Path(directory))
    print("Duplicate checks passed.")
