"""Check POSIX tty attributes and mouse reporting across a real process exit (#144)."""
import argparse
from hashlib import sha256
import json
import os
from pathlib import Path
import re
import select
import subprocess
import termios
import time


def flags(attrs):
    return dict(zip(("input", "output", "control", "local", "ispeed", "ospeed"), attrs[:6]))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--program", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    command = [str(args.program.resolve(strict=True)), "--data", "docs/tui-lipan/inputs/gate.json",
               "--themes", "docs/tui-lipan/inputs/themes.json", "--theme", "dark"]
    master, slave = os.openpty()
    try:
        termios.tcsetwinsize(slave, (28, 96))
        before = termios.tcgetattr(master)
        env = dict(os.environ, TERM="xterm-256color", COLORTERM="truecolor")
        # The native runner also needs a controlling terminal. The helper is single threaded.
        with subprocess.Popen(command, env=env, pass_fds=(slave,),
                              preexec_fn=lambda: os.login_tty(slave)) as child:
            data = bytearray()
            active = None
            deadline = time.monotonic() + 10
            try:
                while time.monotonic() < deadline:
                    if select.select([master], [], [], 0.05)[0]:
                        chunk = os.read(master, 65536)
                        if not chunk:
                            break
                        data.extend(chunk)
                    elif child.poll() is not None:
                        break
                    # Synchronize only. All viewport checks use the emulator in pty_checks.py.
                    if active is None and b"Settings" in data:
                        active = termios.tcgetattr(master)
                        os.write(master, b"q")
                child.wait(timeout=1)
            finally:
                if child.poll() is None:
                    child.terminate()
            after = termios.tcgetattr(master)
        if active is None or child.returncode != 0:
            raise RuntimeError("executable did not complete the tty check")
        modes = {}
        for numbers, action in re.findall(rb"\x1b\[\?(\d+(?:;\d+)*)([hl])", data):
            for mode in numbers.decode().split(";"):
                modes.setdefault(mode, []).append("on" if action == b"h" else "off")
        result = dict(program_sha256=sha256(args.program.read_bytes()).hexdigest(), exit=child.returncode,
                      before=flags(before), active=flags(active), after=flags(after),
                      all_tty_attributes_restored=before == after, modes=modes)
        with args.out.open("x", encoding="utf-8") as f:
            json.dump(result, f, indent=2)
            f.write("\n")
        if active[3] & (termios.ICANON | termios.ECHO) or before != after:
            raise RuntimeError("expected raw input during the run and exact restoration after q")
        for mode in ("1000", "1002", "1003", "1006", "1015"):
            if mode in modes and modes[mode][-1] != "off":
                raise RuntimeError("mouse reporting still on for " + mode)
        for mode, expected in {"25": "on", "1049": "off", "1004": "off", "2004": "off"}.items():
            if modes.get(mode, [None])[-1] != expected:
                raise RuntimeError("unexpected final state for terminal mode " + mode)
        if "on" not in modes.get("1006", []):
            raise RuntimeError("no SGR mouse reporting")
        print("Raw mode observed, all attributes restored, mouse reporting off.")
    finally:
        os.close(master)
        os.close(slave)


if __name__ == "__main__":
    main()
