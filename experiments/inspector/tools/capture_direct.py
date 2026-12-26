"""Run the unmodified evaluation tour with tui-test 0.1.2's direct-child exit check (#144).

Supply the packet path first, then the ordinary capture.py arguments. The
packet starts a program with 'run', without shell integration. Keep every
step (including 'wait exit') and check the process instead of a shell command.
"""
import importlib.util
import json
from pathlib import Path
import sys


def main():
    packet = Path(sys.argv.pop(1)).resolve()
    spec = importlib.util.spec_from_file_location("tour", packet / "tools/capture.py")
    tour = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(tour)
    invoke = tour.invoke

    def direct(cmd):
        if cmd[3:] != ["expect", "exit-code", "0", "--timeout", "8000"]:
            return invoke(cmd)
        result = json.loads(invoke(cmd[:3] + ["--json", "state"]))
        tour.require(result.get("ok"), "Could not read session state")
        state = result["data"]
        tour.require(state["exited"] == 0 and state["exit_signal"] is None,
                     "Expected a clean direct child exit")
        print("Direct process exited 0", flush=True)
        return ""

    tour.invoke = direct
    tour.main()


if __name__ == "__main__":
    main()
