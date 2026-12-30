"""Drive the real verona child and check the terminal it leaves behind (#1633)."""

import fcntl
import json
import os
import select
import signal
import struct
import subprocess
import sys
import termios
import time


def require(condition, message):
    if not condition:
        # Never print the terminal stream. A test can exercise private text.
        raise AssertionError(message)


def resize(fd, columns, rows):
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, columns, 0, 0))


def drive(master, slave, child, plan):
    transcript = bytearray()
    offset = 0

    def read(timeout):
        if not select.select([master], [], [], timeout)[0]:
            return False
        transcript.extend(os.read(master, 65536))
        return True

    for index, (action, arg) in enumerate(plan["steps"]):
        if action == "see":
            deadline = time.monotonic() + 15
            marker = arg.encode()
            while marker not in transcript[offset:]:
                require(time.monotonic() < deadline and child.poll() is None,
                        f"no terminal landmark at step {index}")
                read(0.1)
            offset = transcript.index(marker, offset) + len(marker)
            require(not termios.tcgetattr(slave)[3] & (termios.ICANON | termios.ECHO),
                    "input is not raw")
        elif action == "key":
            os.write(master, arg.encode())
        elif action == "signal":
            child.send_signal(getattr(signal, arg))
        elif action == "file":
            deadline = time.monotonic() + 15
            while not os.path.isfile(arg):
                require(time.monotonic() < deadline and child.poll() is None,
                        f"no fixture marker at step {index}")
                read(0.05)
        elif action == "resize":
            resize(slave, *arg)
            child.send_signal(signal.SIGWINCH)
        elif action == "revise-package":
            # Only the isolated preview fixture supplies this replacement.
            package = ".verona/packages/review/"
            os.replace(package + "replacement.md", package + "COMMAND.md")
        else:
            raise ValueError("unknown PTY step")

    deadline = time.monotonic() + 15
    while child.poll() is None:
        require(time.monotonic() < deadline, "timed out waiting for exit")
        read(0.05)
    while read(0):
        pass
    require(child.returncode == plan["exit"], f"direct exit status {child.returncode}")
    for marker in plan.get("absent", []):
        require(marker.encode() not in transcript, "unexpected text in terminal output")
    enter = b"\x1b[?1049h"
    leave = b"\x1b[?1049l"
    if plan.get("pipe"):
        require(enter not in transcript and b"must both be terminals" in transcript,
                "a redirected stream must fail before setup")
        return
    require(enter in transcript and leave in transcript, "alternate screen not paired")
    for mode, start, end in [(2004, "h", "l"), (1006, "h", "l"), (25, "l", "h")]:
        control = f"\x1b[?{mode}".encode()
        require(0 <= transcript.find(control + start.encode())
                < transcript.rfind(control + end.encode()), f"unpaired mode {mode}")
    diagnostics = b"verona tui:"
    require(diagnostics not in transcript[:transcript.index(leave)],
            "diagnostic while drawing")
    if plan["exit"] == 1:
        require(diagnostics in transcript, "missing failure report")


def main():
    plan = json.loads(sys.argv[1])
    master, slave = os.openpty()
    try:
        before = termios.tcgetattr(slave)
        resize(slave, *plan.get("size", [96, 28]))
        streams = {"stdin": slave, "stdout": slave, "stderr": slave}
        if plan.get("pipe"):
            streams[plan["pipe"]] = subprocess.DEVNULL
        # No controlling terminal inherited from the test runner. The child
        # gets its PTY on stdin and stdout and explicit resize notifications.
        child = subprocess.Popen(sys.argv[2:], start_new_session=True, **streams)
        try:
            drive(master, slave, child, plan)
            # On macOS, switching back to canonical mode can set PENDIN
            # until the line discipline next checks for pending input.
            select.select([slave], [], [], 0)
            require(termios.tcgetattr(slave) == before, "terminal attributes changed")
        finally:
            if child.poll() is None:
                child.kill()
            child.wait(timeout=5)
    finally:
        os.close(master)
        os.close(slave)


if __name__ == "__main__":
    main()
