"""Capture synthetic Guide and help screens for manual review (#1635).

Run with --program target/debug/verona --out NEW_DIR. Requires Python 3,
Microsoft tui-test 0.1.2 and JetBrains Mono. Adapted from the Inspector
trial's docs/ratatui/tools/capture.py at 1c9e9fa7. No snapshot updates.
"""

import argparse
import json
import secrets
import shutil
import subprocess
import tempfile
from pathlib import Path

PROFILE = Path(__file__).with_name("gallery.toml").resolve()
SIZES = [(60, 18), (96, 28), (140, 42)]


def check(condition, message):
    if not condition:
        # Do not include subprocess output in errors or the gallery.
        raise RuntimeError(message)


def tour(cli, program, out, root, theme, cols, rows):
    project = root / "meeting-notes"
    project.mkdir()
    env = {
        "HOME": str(root),
        "VERONA_HOME": str(root / "verona"),
        "PATH": "/usr/bin:/bin",
        "TERM": "xterm-256color",
        "COLORTERM": "truecolor",
    }
    session = "vt-" + secrets.token_hex(6)
    grid = f"{cols}x{rows}-{theme}"

    def run(*args):
        result = subprocess.run(
            [cli, "--session", session, *args], cwd=project, env=env, capture_output=True, timeout=25, check=False
        )
        check(result.returncode == 0, f"{grid} failed during {args[0]}")
        return result.stdout

    def get(*args):
        reply = json.loads(run("--json", *args))
        check(reply["ok"], f"{grid} could not read {args[0]}")
        return reply["data"]

    def frame():
        screen = get("packed-screen")
        check((screen["cols"], screen["rows"]) == (cols, rows), "Wrong viewport")
        for private in ("VT_PRIVATE_", str(root), str(program)):
            check(private not in screen["text"], "Unexpected private text in capture")
        return screen["text"], get("cells", "0", "0", str(cols), str(rows)), get("get", "cursor")

    def capture(name, *landmarks):
        for marker in landmarks:
            run("wait", "text", marker, "--timeout", "8000")
        run("wait", "idle", "--timeout", "8000")
        before = frame()
        check(all(value in before[0] for value in landmarks), "Missing landmark in final frame")
        image = root / f"{name}-{grid}.png"
        run("screenshot", "-o", image)
        check(image.read_bytes().startswith(b"\x89PNG\r\n\x1a\n"), "Missing PNG")
        check(before == frame(), "Text, style or cursor changed during capture")
        return before

    version = run("--version").splitlines()
    check(version and version[0] == b"tui-test 0.1.2", "Use Microsoft tui-test 0.1.2")
    try:
        run(
            "run",
            "--config",
            PROFILE,
            "--profile",
            theme,
            "--recording-mode",
            "disabled",
            "--backend",
            "alacritty",
            "--cols",
            str(cols),
            "--rows",
            str(rows),
            program,
            "tui",
            "-C",
            project,
        )
        run("wait", "text", project.name, "--timeout", "8000")
        run("type", "g")
        run("wait", "text", "[Guide]")
        if theme == "light":
            run("type", "t")
        run("key", "press", "Home")
        for _ in range(3):
            run("key", "press", "Down")
        toggle = "t Dark" if theme == "light" else "t Light"
        guide = capture("guide", toggle, "› Scope outcomes", "verona inspect scopes")
        run("type", "?")
        capture("help", toggle, "[Guide]", "Keyboard help", "Close help")
        run("key", "press", "Escape")
        run("wait", "text", "Keyboard help", "--not")
        run("wait", "idle")
        # The hidden cursor follows the last cell in the redraw diff.
        # Its position can change while every visible cell stays identical.
        restored = frame()
        check(guide[:2] == restored[:2], "Help changed the selection or viewport")
        check(
            not guide[2]["value"]["visible"] and not restored[2]["value"]["visible"],
            "The cursor should stay hidden outside text input",
        )
        run("type", "q")
        run("wait", "exit", "--timeout", "8000")
        # Direct children report exited, distinct from a shell's last_exit.
        state = get("state")
        code = state["exited"]
        check(type(code) is int and code == 0 and state["exit_signal"] is None, "The client did not quit cleanly")
    finally:
        run("close")
    for scene in ("guide", "help"):
        image = root / f"{scene}-{grid}.png"
        shutil.copyfile(image, out / image.name)
        print(image.name)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--program", required=True, type=Path)
    parser.add_argument("--out", required=True, type=Path)
    parser.add_argument("--cli", default="tui-test")
    args = parser.parse_args()
    program = args.program.resolve(strict=True)
    cli = shutil.which(args.cli)
    if not cli:
        parser.error("Install Microsoft tui-test 0.1.2 or pass --cli PATH")
    cli = Path(cli).resolve(strict=True)
    build = program.stat()
    args.out.mkdir(parents=True, exist_ok=False)
    for cols, rows in SIZES:
        for theme in ("dark", "light"):
            # Keep the daemon's Unix socket path short even on macOS.
            with tempfile.TemporaryDirectory(prefix="verona-", dir="/tmp") as tmp:
                tour(cli, program, args.out, Path(tmp), theme, cols, rows)
                now = program.stat()
                check(
                    (now.st_ino, now.st_mtime_ns) == (build.st_ino, build.st_mtime_ns),
                    "The executable changed during the tour",
                )


if __name__ == "__main__":
    main()
