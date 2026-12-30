#!/usr/bin/env bash
# Type-check client.ts with the Node.js and TypeScript that Bazel supplies.
set -euo pipefail
# The toolchain names Node.js from the execution root, not from the test's files.
node=${1/#external\//../}
# Bazel links to these files, so resolve the import beside the link.
exec "$node" "$2" --strict --noEmit --preserveSymlinks --types "" crates/verona-protocol/tests/typescript/client.ts
