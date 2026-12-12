"""Check ACP launch arguments and environment before serving the MCP fixture (#296)."""

import os
from pathlib import Path
import runpy
import sys

assert sys.argv[2:] == ["literal argument with spaces"]
assert os.environ["EDITOR_FIXTURE"] == "editor-only-value"
assert "ANTHROPIC_API_KEY" not in os.environ
assert "OPENAI_API_KEY" not in os.environ
assert "EDITOR_PROVIDER_ALIAS" not in os.environ
runpy.run_path(str(Path(__file__).resolve().parents[3] / "verona-mcp/tests/fixtures/server.py"))
