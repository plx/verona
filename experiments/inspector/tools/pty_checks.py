"""Exercise the release binary in private tui-test 0.1.2 sessions (#144)."""
import argparse
from collections import Counter
import hashlib
import json
import os
from pathlib import Path
import secrets
import subprocess


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def save(path, data):
    body = json.dumps(data, ensure_ascii=False, indent=2) + "\n"
    require("VT_PRIVATE_" not in body, "private sentinel in evidence")
    path.write_text(body, encoding="utf-8")


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


class Session:
    def __init__(self, args, label, palette, no_color=False):
        self.base = [args.cli, "--session", "lipan-check-" + secrets.token_hex(6), "--json"]
        self.env = dict(os.environ)
        self.env.pop("NO_COLOR", None)
        if no_color:
            self.env["NO_COLOR"] = "1"
        self.folder = args.out / label
        self.folder.mkdir()
        self.timeline = []
        self.program = args.program
        self.palette = palette
        self.inputs = args.packet / "inputs"
        self.label = label

    def cmd(self, *args):
        result = subprocess.run([*self.base, *args], env=self.env, capture_output=True,
                                encoding="utf-8", timeout=20)
        require("VT_PRIVATE_" not in result.stdout + result.stderr, "private sentinel")
        require(result.returncode == 0, "CLI failure at " + args[0])
        reply = json.loads(result.stdout)
        require(reply["ok"], "unsuccessful request for " + args[0])
        return reply.get("data")

    def __enter__(self):
        print("PTY", self.label, flush=True)
        self.cmd("run", "--config", str(self.inputs / "tui-test.toml"), "--profile", "dark",
                 "--backend", "alacritty", "--cols", "96", "--rows", "28",
                 "--env", "TERM=xterm-256color", "--env", "COLORTERM=truecolor",
                 str(self.program), "--data", str(self.inputs / "gate.json"),
                 "--themes", str(self.palette), "--theme", "dark")
        return self

    def __exit__(self, exc, value, tb):
        try:
            if exc is None:
                active = self.cmd("state")["modes"]
                self.cmd("type", "q")
                self.cmd("wait", "exit", "--timeout", "8000")
                state = self.cmd("state")
                ending = {k: state[k] for k in ("exited", "exit_signal", "cursor", "modes", "last_exit")}
                save(self.folder / "exit.json", dict(active=active, after=ending))
                require(state["exited"] == 0 and state["exit_signal"] is None, "process exit")
                require(active["alternate_screen"] and active["bracketed_paste"], "inactive TUI")
                require(state["cursor"]["visible"] and state["modes"]["cursor_visible"], "hidden cursor")
                for mode in ("alternate_screen", "bracketed_paste", "focus_events"):
                    require(not state["modes"][mode], "unrestored terminal mode " + mode)
        finally:
            self.cmd("close")
            save(self.folder / "steps.json", self.timeline)

    def step(self, action, *markers, size=(96, 28), absent=()):
        print("  ", action[0] if action else "launch", *markers, flush=True)
        if action:
            self.cmd(*action)
        self.cmd("wait", "idle", "--timeout", "8000")
        screen = self.cmd("packed-screen")
        self.timeline.append(dict(action=action, expected=markers, absent=absent, screen=screen))
        require((screen["cols"], screen["rows"]) == size, "incorrect viewport")
        for marker in markers:
            require(marker in screen["text"], "missing current-screen marker " + marker)
        for marker in absent:
            require(marker not in screen["text"], "unexpected current-screen marker " + marker)
        return screen["text"]

    def accent(self, label, color):
        cells = self.cmd("cells", "0", "0", "96", "28")["cells"]
        require(not any(c["link"] for c in cells), "unexpected hyperlink")
        colors = Counter(c["fg"] for c in cells)
        subset = [c for c in cells if c["char"] in ("▸", "!", "›")]
        save(self.folder / (label + ".json"), dict(foregrounds=colors, markers=subset))
        if color is None:
            require(all(c["fg"] == c["bg"] == "default" for c in cells), "NO_COLOR")
        else:
            require(any(c["fg"] == color.lower() and c["char"] == "▸" for c in subset),
                    "wrong accent at the focus marker")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--program", type=Path, required=True)
    parser.add_argument("--packet", type=Path, default=Path("docs/tui-lipan"))
    parser.add_argument("--cli", default="tui-test")
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    args.out = args.out.resolve()
    args.program = args.program.resolve(strict=True)
    args.packet = args.packet.resolve(strict=True)
    require(args.packet not in args.out.parents, "choose a fresh output outside the kit")
    args.out.mkdir(parents=True)
    source = args.packet / "inputs/themes.json"
    colors = json.loads(source.read_text(encoding="utf-8"))
    initial = ("▸ Settings", "Checkout", "! Untrusted", "Diagnostics")
    with Session(args, "journey", source) as s:
        first = s.step([], *initial)
        s.accent("dark", colors["dark"]["accent"])
        require(first == s.step(["type", "t"], *initial), "palette changed content")
        s.accent("light", colors["light"]["accent"])
        s.step(["type", "t"], *initial)
        s.step(["type", "/"], "Filter", "Enter  Accept")
        s.step(["write", "\x1b[200~budget\nq123t\x1b[201~"], "Filter", "budget", "q123t", "Enter  Accept")
        s.step(["key", "press", "Escape"], *initial, absent=("q123t",))
        s.step(["mouse", "click", "--on-text", "2 Resolved"], "▸ Resolved", "24/24", "West gate confirmed")
        s.step(["mouse", "click", "10", "10"], "› SUMMARY", "› #20", "2 / 3")
        s.step(["key", "press", "Enter"], "▸ Entry", "› #20")
        s.step(["resize", "60", "18"], "24/24", "Entrance review complete", "Esc Back", size=(60, 18))
        s.step(["type", "?"], "Keyboard help", size=(60, 18))
        s.step(["resize", "38", "9"], "Resize", "Quit", size=(38, 9))
        s.step(["resize", "140", "42"], "Keyboard help", size=(140, 42))
        s.step(["mouse", "click", "30", "0"], "Keyboard help", size=(140, 42))
        s.step(["key", "press", "Escape"], "▸ Entry", "› #20", "24/24", size=(140, 42))
        s.step(["resize", "96", "28"], "▸ Entry", "› #20")
        s.step(["key", "press", "Escape"], "▸ Resolved", "2 / 3")
        s.step(["type", "g15"], "Go to event", "15", "Enter  Accept")
        s.step(["key", "press", "Enter"], "15/24", "R3", "Entrance B2", "North gate")
        s.step(["type", "3"], "▸ Journal", "Highlight #15", "Retry gate check")
        s.step(["key", "press", "Home"], "Highlight #1", "15/24")
        # The CLI's mouse scroll has no cell arguments. Use the SGR mouse
        # encoding of wheel down over zero-based (5, 6) in the journal.
        before = s.cmd("packed-screen")["text"]
        after = s.step(["write", "\x1b[<65;6;7M"], "15/24", "▸ Journal")
        require(before != after, "wheel failed to move journal window")
        s.step(["type", "i"], "Recorded settings", "plan", "15/24")
        s.step(["key", "press", "Escape"], "▸ Journal", "15/24")
    with Session(args, "unicode", source) as s:
        s.step([], *initial)
        s.step(["type", "/release.notes"], "Filter", "release.notes")
        s.step(["key", "press", "Enter"], "1 match")
        screen = s.step(["key", "press", "Enter"], "▸ Key detail", "Café", "東門", "🚲",
                        r"\u{1b}", r"\u{202e}", absent=("\x1b", "\u202e"))
        cells = s.cmd("cells", "0", "0", "96", "28")["cells"]
        require(not any(c["link"] for c in cells), "unexpected content hyperlink")
        evidence = [c for c in cells if c["char"] in ("東", "門", "e\u0301", "é", "🚲")]
        save(s.folder / "glyphs.json", evidence)
        glyphs = {c["char"]: c for c in evidence}
        require("e\u0301" in glyphs and glyphs["門"]["x"] == glyphs["東"]["x"] + 2,
                "split combining or wide character")
        # Supplemental only. The 0.1.2 rasterizer rejects multi-codepoint cells
        # before font selection. Preserve that diagnostic and the original cells.
        result = subprocess.run([*s.base, "screenshot", "-o", str(s.folder / "controls.png")],
                                env=s.env, capture_output=True, encoding="utf-8", timeout=20)
        response = json.loads(result.stdout)
        message = response.get("message", "")
        if result.returncode:
            require(result.returncode == 5 and "U+0065 U+0301" in message and
                    "recording rasterizer could not render glyphs" in message, "unexpected PNG failure")
        save(s.folder / "png-status.json", dict(exit=result.returncode, message=message))
        s.cmd("screenshot", "-o", str(s.folder / "controls.svg"))
        require(s.cmd("packed-screen")["text"] == screen, "unstable character sample")
    custom = args.out / "custom.json"
    colors["dark"]["accent"] = "#F192F0"
    save(custom, colors)
    with Session(args, "custom", custom) as s:
        require(first == s.step([], *initial), "custom palette changed text")
        s.accent("override", colors["dark"]["accent"])
    with Session(args, "monochrome", source, no_color=True) as s:
        require(first == s.step([], *initial), "NO_COLOR changed text")
        s.accent("no-color", None)
        s.step(["resize", "38", "9"], "Resize", "Quit", size=(38, 9))
    save(args.out / "results.json", dict(program_sha256=sha(args.program), source=sha(source),
                                        custom=sha(custom), passed=["journey", "unicode", "custom", "monochrome"]))
    print("All PTY checks passed.")


if __name__ == "__main__":
    main()
