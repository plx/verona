#!/usr/bin/env bash
# Type-check client.ts with the Node.js and TypeScript that Bazel supplies.
set -euo pipefail
# Bazel links to these files, so resolve the import beside the link.
exec "$1" "$2" --strict --noEmit --preserveSymlinks --types "" crates/verona-protocol/tests/typescript/client.ts
