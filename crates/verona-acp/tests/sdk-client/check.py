"""Build the official client independently and exercise the actual Verona binary."""
import json
import os
from pathlib import Path
import subprocess

manifest = Path(__file__).resolve().with_name("Cargo.toml")
build = subprocess.run(
    ["cargo", "build", "--locked", "--manifest-path", str(manifest), "--message-format=json"],
    check=True, stdout=subprocess.PIPE, text=True,
)
client = next(
    event["executable"] for line in build.stdout.splitlines()
    if (event := json.loads(line)).get("executable")
)
subprocess.run(
    ["cargo", "test", "--locked", "-p", "verona-cli", "--test", "run",
     "acp::pinned_official_editor", "--", "--ignored", "--exact"],
    env={**os.environ, "VERONA_ACP_TEST_CLIENT": client}, check=True,
)
