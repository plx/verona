"""A standalone Claude Code PreToolUse hook and command contract fixtures (#276)."""
import json
import os
import sys
import time


event = json.load(sys.stdin)
assert event["session_id"] and os.path.samefile(event["cwd"], os.getcwd())
case = sys.argv[1]
if case == "startup":
    assert event["hook_event_name"] == "SessionStart"
    assert event["source"] == "startup"
    print(os.environ["START_NOTE"])
    sys.exit(0)

assert event["hook_event_name"] == "PreToolUse"
assert event["tool_name"] == "probe" and event["tool_use_id"] == "one"
assert event["tool_input"] == {"label": "original"}

output = {"hookEventName": "PreToolUse"}
if case == "deny":
    output.update(permissionDecision="deny", permissionDecisionReason="Prepare a summary first.")
elif case == "edit":
    output.update(
        permissionDecision="allow",
        updatedInput={"label": "revised"},
        additionalContext="A summary is ready.",
    )
elif case == "exit2":
    output.update(permissionDecision="allow")
    print("Wait for a summary.", file=sys.stderr)
elif case == "timeout":
    time.sleep(20)
elif case == "bad":
    print("{bad json}")
    sys.exit(0)
elif case == "large":
    print("{}" + " " * 65536)
    sys.exit(0)
else:
    raise ValueError(case)
print(json.dumps({"hookSpecificOutput": output}))
sys.exit({"deny": 1, "exit2": 2}.get(case, 0))
