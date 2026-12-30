"""Run the conventions comparison on local Git histories (#1033, #1075)."""

import shutil
import subprocess
import tempfile
from pathlib import Path


SCRIPT = ".github/scripts/conventions-diff.sh"
BASELINE = "crates/verona-core/tests/conventions/conventions.baseline"
RULES = Path(BASELINE).with_name("conventions.rules")


def run(root, *args):
    return subprocess.check_output(args, cwd=root, text=True).strip()


def commit(root, text):
    (root / BASELINE).write_text(text, encoding="utf-8")
    run(root, "git", "add", ".")
    run(root, "git", "-c", "user.name=Fixture", "-c", "user.email=test@example.invalid",
        "commit", "--quiet", "--no-gpg-sign", "-m", "fixture")
    return run(root, "git", "rev-parse", "HEAD")


def check(root, base, text, success, *messages, local=False):
    (root / BASELINE).write_text(text, encoding="utf-8")
    command = ["just", "conventions-diff"] if local else ["bash", SCRIPT]
    result = subprocess.run([*command, base], cwd=root, capture_output=True, text=True)
    output = result.stdout + result.stderr
    if (result.returncode == 0) != success or any(m not in output for m in messages):
        raise AssertionError(f"{command} {base} gave {result.returncode} for {text!r}\n{output}")
    return result.stdout


def exercise(root):
    run(root, "git", "init", "--quiet")
    source = Path(__file__).resolve().parents[2]
    for path in [SCRIPT, SCRIPT.replace(".sh", ".rs"), "justfile", "rust-toolchain.toml",
                 str(Path(BASELINE).with_name("debt.rs"))]:
        (root / path).parent.mkdir(exist_ok=True, parents=True)
        shutil.copyfile(source / path, root / path)
    old = "R1.id\ta.rs\told\t1\n"
    new = "R1.id\tb.rs\tnew\t1\n"
    legacy = commit(root, old)
    rules = root / RULES
    rules.write_text("R1.id\nR8.source\n", encoding="utf-8")
    base = commit(root, old)
    check(root, legacy, old, True)
    rules.write_text("R1.id\n", encoding="utf-8")
    check(root, base, old, False, "Keep R8.source")
    rules.write_text("R1.id\nR8.source\n", encoding="utf-8")
    check(root, "HEAD", old, True)
    check(root, base, "", True, "Reduction: R1.id")
    check(root, base, old.replace("1\n", "2\n"), False, "Increase:", "1 -> 2")
    check(root, "missing", old, False, "Cannot resolve base")
    for bad, message in [
        (old + old, "repeats"),
        ("R1.id a b 1", "four fields"),
        ("R1.id\ta\tb\t0", "positive"),
        ("R1.id\t\tb\t1", "nonblank"),
        ("R0.bad\ta\tb\t1", "enforced family"),
    ]:
        check(root, base, bad, False, message)

    # Simulate a merge group. Its base predates both the previous queued
    # commit and the change under test. Editing another test buys no debt.
    (root / BASELINE).with_name("test.rs").write_text("// unrelated\n", encoding="utf-8")
    commit(root, "")
    commit(root, new)
    workflow = check(root, base, new, False, "Addition: R1.id", "Reduction: R1.id")
    local = check(root, base, new, False, "Addition: R1.id", local=True)
    if workflow != local:
        raise AssertionError("just and CI reported different findings")

    rename = "# rename\t#123\tmoved method\tR1.id\tb.rs\tnew\ta.rs\told\n"
    check(root, base, new + rename, True, "Addition for review", "Reduction", "#123")
    check(root, base, new + rename.replace("#123", "#0"), False, "Invalid")
    check(root, base, new + rename.replace("moved method", " "), False, "Invalid")
    check(root, base, new.replace("1\n", "2\n") + rename, False, "same count")
    check(root, base, old + new + rename, False, "replace one key")
    check(root, base, new + rename.replace("R1.id", "R2.time"), False, "Invalid")

    intro = "# introduce\t#456\tpre-existing finding\tR2.time\tc.rs\tclock\n"
    seed = "R2.time\tc.rs\tclock\t2\n"
    check(root, base, old + seed + intro, False, "newly registered")
    rules.write_text("R1.id\nR2.time\nR8.source\n", encoding="utf-8")
    check(root, legacy, old + seed + intro, False, "Cannot read", "conventions.rules")
    check(root, base, old + (seed + intro).replace("R2.time", "R8.source"), False,
          "newly registered")
    check(root, base, old + seed + intro, True, "Addition for review", "#456")
    check(root, base, old + seed + intro + new, False, "Addition: R1.id")
    previous = commit(root, old + seed + intro)
    check(root, previous, old + seed + intro, True)
    check(root, previous, old + seed.replace("2\n", "3\n") + intro, False, "Increase")
    check(root, previous, old + seed + intro + seed.replace("clock", "other"), False,
          "Addition: R2.time")
    prior = commit(root, old + intro)
    check(root, prior, old + intro + seed, False, "Addition: R2.time")
    check(root, prior, old + intro.replace("#456", "#457") + seed, False, "newly registered")

    # A baseline-only change can retire a site while another caller still
    # needs the dependency. It cannot trade one call for another or restore it.
    rules.write_text("R1.id\nR2.time\nR8.source\nR9.backend\nR9.dependency\n", encoding="utf-8")
    site = "R9.backend\tsrc/lib.rs\tprod fn emit / macro tracing::warn " + "a" * 64 + "\t1\n"
    edge = "R9.dependency\tCargo.toml\ttracing normal default\t1\n"
    logging = commit(root, site + edge)
    check(root, logging, site.replace("::warn", "::info") + edge, False,
          "Addition: R9.backend", "tracing::info", "Reduction: R9.backend", "tracing::warn")
    check(root, logging, edge, True, "Reduction: R9.backend")
    reduced = commit(root, edge)
    check(root, reduced, site + edge, False, "Addition: R9.backend")
    check(root, reduced, "", True, "Reduction: R9.dependency")

    malformed = commit(root, "not a baseline\n")
    check(root, malformed, old, False, "base:", "four fields")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        exercise(Path(directory))
    print("Conventions comparison fixtures passed.")
