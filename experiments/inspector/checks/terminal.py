"""Exercise the real executable in fresh, private tui-test sessions (#144)."""
import argparse
import contextlib
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import select
import subprocess
import termios
import time
import tty

INPUT = Path(__file__).resolve().parents[3] / "docs" / "ratatui" / "inputs"


def run_json(*args):
    reply = subprocess.run(args, capture_output=True, text=True, timeout=20, check=False)
    if reply.returncode:
        raise RuntimeError(f"tui-test command {args[4]} failed ({reply.returncode})")
    response = json.loads(reply.stdout)
    assert response["ok"]
    return response.get("data")


def arguments(config, name="gate.json", themes=None):
    return [str(config.program.resolve()), "--data", str(INPUT / name),
            "--themes", str(themes or INPUT / "themes.json"), "--theme", "dark"]


@contextlib.contextmanager
def session(config, *, name="gate.json", themes=None, mono=False):
    session_id = "inspector-" + secrets.token_hex(6)

    def call(*args):
        return run_json(config.cli, "--session", session_id, "--json", *args)

    try:
        call("run", "--backend", "alacritty", "--cols", "96", "--rows", "28",
             "--config", str(INPUT / "tui-test.toml"), "--profile", "dark",
             "--env", "TERM=xterm-256color", "--env", "COLORTERM=truecolor",
             "--env", "NO_COLOR=1" if mono else "NO_COLOR=",
             *arguments(config, name, themes))
        call("wait", "text", "Settings")
        yield call
    finally:
        call("close")


def screen(call, *present, absent=()):
    """Each check reads a single current viewport, after waiting for the action."""
    for label in present:
        try:
            call("wait", "text", label, "--timeout", "5000")
        except RuntimeError as cause:
            live = call("packed-screen")["text"]
            markers = re.findall(r"Browsing #\d+|Pinned #\d+|▸ [a-zA-Z ]+|\d+/\d+", live)
            raise RuntimeError(f"Missing landmark {label!r}, current markers {markers}") from cause
    call("wait", "idle", "--timeout", "5000")
    packed = call("packed-screen")
    text = packed["text"]
    assert all(label in text for label in present), f"missing landmark in {present}"
    assert all(label not in text for label in absent)
    assert "VT_PRIVATE_" not in text
    return packed


def exit_check(call):
    call("type", "q")
    call("wait", "exit", "--timeout", "5000")
    state = call("state")
    assert state["exited"] == 0 and state["exit_signal"] is None
    assert state["cursor"]["visible"]
    modes = state["modes"]
    for key, enabled in modes.items():
        if key.startswith(("alternate_screen", "bracketed_paste", "mouse")):
            assert not enabled, (key, enabled)
    assert not modes["alternate_screen"] and not modes["bracketed_paste"]
    return dict(exit=state["exited"], cursor=state["cursor"], modes=modes)


def find(packed, word):
    for y, line in enumerate(packed["text"].splitlines()):
        if word in line:
            return str(line.index(word)), str(y)
    raise AssertionError(f"missing pointer target {word}")


def cell(call, x, y):
    return call("cells", str(x), str(y), "1", "1")["cells"][0]


def tour(config):
    report = {}
    with session(config) as call:
        start = screen(call, "Checkout", "careful", "Untrusted")
        active = call("state")
        modes = active["modes"]
        print("Live modes", modes, flush=True)
        assert modes["alternate_screen"] and modes["bracketed_paste"]
        assert not active["cursor"]["visible"]
        report["active_modes"] = modes

        call("type", "/")
        call("write", "\x1b[200~abc\nq23t\x1b[201~")
        screen(call, "abc q23t", "Esc cancel", "Checkout")
        assert call("state")["cursor"]["visible"]
        call("key", "press", "Escape")
        assert screen(call, "No values supplied") == start
        call("type", "/")
        call("write", "\x1b[200~budgets.session.tokens\x1b[201~")
        call("key", "press", "Enter")
        call("key", "press", "Enter")
        budget = screen(call, "▸ Key detail", "50000", "host only", "user.toml:18")
        call("resize", "60", "18")
        small = screen(call, "▸ Key detail", "50000", "host only")
        assert (small["cols"], small["rows"]) == (60, 18)
        call("resize", "38", "9")
        screen(call, "Resize to 60", "Quit")
        call("resize", "96", "28")
        assert screen(call, "▸ Key detail", "50000") == budget
        report["paste_resize"] = "PASS"

        call("key", "press", "Escape")
        call("type", "/release.notes")
        call("key", "press", "Enter")
        call("key", "press", "Enter")
        call("resize", "140", "42")
        wide = screen(call, "release.notes", "Café", "🚲", "\\u{001B}[35mReview\\u{202E}")
        print("Unicode", [line.strip() for line in wide["text"].splitlines() if "Café" in line])
        assert "東門" in wide["text"] and "e\u0301" in wide["text"]
        report["unicode_and_escapes"] = "PASS"

        call("key", "press", "Escape")
        call("resize", "96", "28")
        settings = screen(call, "Checkout", "▸ / release.notes")
        call("mouse", "click", *find(settings, "2 Resolved"))
        screen(call, "24/24", "West gate confirmed")
        call("type", "g10")
        call("key", "press", "Enter")
        p = screen(call, "10/24", "Reading note", absent=("West gate confirmed", "Completed.", "North gate"))
        call("mouse", "click", *find(p, "Reading note"))
        screen(call, "3 / 3", "O1 · In progress")
        call("type", "]")
        call("key", "press", "End")
        call("key", "press", "Enter")
        current = screen(call, "11/24", "North gate", "▸ Entry detail", "Monday", "🚲")
        call("type", "o")
        screen(call, "11/24", "Browsing #11", "operation.completed")
        call("key", "press", "Escape")
        assert screen(call, "▸ Entry detail", "North gate") == current
        report["resolved_and_cross_link"] = "PASS"

        call("key", "press", "Escape")
        call("type", "g15")
        call("key", "press", "Enter")
        screen(call, "15/24", "Entrance B2", "North gate")
        call("type", "3")
        p = screen(call, "Browsing #15", "Retry gate check", "context.transition_committed")
        # Inject one SGR wheel tick at a known row (one-based terminal coordinates).
        x, y = map(int, find(p, "◆ #15"))
        call("write", f"\x1b[<65;{x+1};{y+1}M")
        scrolled = screen(call, "Browsing #16", "Pinned #15")
        assert int(find(scrolled, "◆ #15")[1]) < y
        call("write", f"\x1b[<64;{x+1};{y+1}M")
        assert screen(call, "Browsing #15") == p
        report["wheel"] = "PASS"
        call("mouse", "click", *find(p, "Restore default mode"))
        before = screen(call, "Browsing #16", "Pinned #15", "control.changed")
        call("type", "?")
        screen(call, "Keyboard shortcuts")
        call("mouse", "click", *find(before, "1 Settings"))
        call("key", "press", "Down")
        screen(call, "Keyboard shortcuts")
        call("key", "press", "Escape")
        assert screen(call, "Browsing #16", "Pinned #15") == before
        call("type", "/config.applied")
        call("key", "press", "Enter")
        screen(call, "Browsing #2", "1 / 4")
        call("key", "press", "Down")
        call("key", "press", "Down")
        screen(call, "Browsing #12", "3 / 4")
        call("key", "press", "Space")
        screen(call, "▸ Event detail", "Browsing #12", "15/24", "none · internal")
        call("key", "press", "Escape")
        call("key", "press", "Enter")
        screen(call, "12/24", "North gate")
        call("type", "i")
        values = screen(call, "Recorded settings", "accept-edits", "12/24", "v Changes")
        call("type", "v")
        screen(call, "12/24", "#11 → #12", "default → accept-edits", "Added #12", "v Values")
        call("type", "v")
        assert screen(call, "v Changes", "12/24") == values
        call("key", "press", "Escape")
        screen(call, "12/24", "North gate", absent=("Recorded settings",))
        report["recorded_comparison"] = "PASS"
        report["journal_pointer_modal_apply"] = "PASS"
        report["restored"] = exit_check(call)
    return report


def other_bundles(config):
    with session(config, name="gap.json") as call:
        call("type", "2")
        screen(call, "26/26", "State unavailable from #25")
        call("type", "[3")
        call("key", "press", "Space")
        screen(call, "25/26", "artifact.recorded", "Unsupported version 99", "Payload withheld")
        call("type", "g24")
        call("key", "press", "Enter")
        screen(call, "24/26", "West gate confirmed")
        call("type", "hi")
        screen(call, "26/26", "Recorded settings unavailable", absent=("West gate confirmed",))
        call("key", "press", "Escape")
        exit_check(call)
    with session(config, name="empty.json") as call:
        screen(call, "20 sections", "No values supplied")
        call("type", "2")
        screen(call, "No session supplied")
        call("resize", "38", "9")
        screen(call, "Resize to 60", "Quit")
        exit_check(call)
    return dict(gap="PASS", empty_and_tiny_exit="PASS")


def colors(config):
    palettes = json.loads((INPUT / "themes.json").read_text())
    original = palettes["dark"]["accent"].lower()
    replacement = "#ff71ad"
    palettes["dark"]["accent"] = replacement
    override = config.out.resolve() / "custom-accent.json"
    override.write_text(json.dumps(palettes, indent=2) + "\n")
    evidence = {}
    for scenario, theme_path, mono, expected in [
        ("normal", None, False, original),
        ("override", override, False, replacement),
        ("monochrome", None, True, "default"),
    ]:
        with session(config, themes=theme_path, mono=mono) as call:
            packed = screen(call, "VERONA", "▸ Sections & keys", "! Untrusted")
            first = cell(call, *find(packed, "VERONA"))
            assert first["fg"].lower() == expected, first
            call("type", "/budgets.session.tokens")
            call("key", "press", "Enter")
            call("key", "press", "Enter")
            state = screen(call, "▸ Key detail", "! host only", "50000")
            selected = cell(call, *find(state, "▸ Key detail"))
            assert selected["fg"].lower() == expected
            call("screenshot", "-o", str(config.out.resolve() / f"{scenario}.png"))
            evidence[scenario] = dict(title=first, focus=selected, screen=state["text"])
            exit_check(call)
    assert len({s["screen"] for s in evidence.values()}) == 1
    return evidence


def raw_modes(config):
    """Check the OS flags and mode requests separately from visible-screen assertions."""
    master, slave = os.openpty()
    try:
        termios.tcsetwinsize(slave, (28, 96))
        before = termios.tcgetattr(slave)
        captured = bytearray()
        with subprocess.Popen(arguments(config), stdin=slave, stdout=slave, stderr=slave,
                              start_new_session=True) as process:
            try:
                deadline = time.monotonic() + 5
                while b"\x1b[?2004h" not in captured:
                    assert time.monotonic() < deadline, "input modes did not become active"
                    if select.select([master], [], [], 0.1)[0]:
                        captured.extend(os.read(master, 65536))
                flags = termios.tcgetattr(slave)[tty.LFLAG]
                assert not flags & (termios.ICANON | termios.ECHO)
                os.write(master, b"q")
                while process.poll() is None or select.select([master], [], [], 0)[0]:
                    assert time.monotonic() < deadline, "process did not exit"
                    if select.select([master], [], [], 0.05)[0]:
                        captured.extend(os.read(master, 65536))
                assert process.returncode == 0
                assert termios.tcgetattr(slave) == before, "termios changed on exit"
            finally:
                if process.poll() is None:
                    process.kill()
                    process.wait(timeout=3)
    finally:
        os.close(master)
        os.close(slave)
    modes = {}
    for value in (1000, 1002, 1003, 1006, 1015, 2004, 1049, 25):
        toggles = re.findall(rb"\x1b\[\?" + str(value).encode() + b"([hl])", captured)
        start, end = (b"l", b"h") if value == 25 else (b"h", b"l")
        assert start in toggles and toggles[-1] == end, (value, toggles)
        modes[value] = [t.decode() for t in toggles]
    assert b"VT_PRIVATE_" not in captured
    return dict(termios_restored=True, mode_changes=modes)


def exit_adapter(config):
    # The kit asks for a shell-command exit status even though it uses "run".
    # Prove the local adapter accepts the correct statuses and rejects the wrong ones.
    results = []
    adapter = Path(__file__).with_name("tui-test-direct")
    cli = Path(shutil.which(config.cli)).resolve()
    env = {**os.environ, "PATH": str(cli.parent) + os.pathsep + os.environ["PATH"]}
    for path, status in [("/usr/bin/true", 0), ("/usr/bin/false", 1)]:
        session_id = "inspector-exit-" + secrets.token_hex(5)
        args = ["--session", session_id]
        try:
            run_json(cli, *args, "--json", "run", path)
            run_json(cli, *args, "--json", "wait", "exit", "--timeout", "3000")
            state = run_json(cli, *args, "--json", "state")
            assert state["exited"] == status
            check = ["expect", "exit-code", str(status), "--timeout", "100"]
            original = subprocess.run([cli, *args, *check], capture_output=True, timeout=3)
            for goal in (0, 1):
                check[2] = str(goal)
                adjusted = subprocess.run([adapter, *args, *check], env=env, capture_output=True, timeout=3)
                assert (adjusted.returncode == 0) == (goal == status)
            results.append(dict(program=path, exited=status, last_exit=state["last_exit"],
                                unmodified_check=original.returncode, adapter="both cases correct"))
        finally:
            run_json(cli, *args, "--json", "close")
    return results


def main():
    if not __debug__:
        raise SystemExit("Run with assertions enabled")
    parser = argparse.ArgumentParser()
    parser.add_argument("--cli", default="tui-test")
    parser.add_argument("--program", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    config = parser.parse_args()
    config.out.mkdir(exist_ok=False, parents=True)
    report = dict(binary_sha256=hashlib.sha256(config.program.read_bytes()).hexdigest(),
                  os_modes=raw_modes(config), adapter=exit_adapter(config))
    report.update(tour(config))
    report.update(other_bundles(config))
    report["theme"] = colors(config)
    (config.out / "terminal.json").write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n")
    print("Real PTY checks passed.")


if __name__ == "__main__":
    main()
