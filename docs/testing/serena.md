# Try Serena over MCP

[Serena](https://oraios.github.io/serena/02-usage/030_clients.html) can use a
language server to distinguish names that look identical in a text search.
For example, the [sample](serena/pricing.cpp) defines both
`shipping::cents` and `rewards::cents`. A reference query for the first
one points to `shipping::quote`. A whole-word search for `cents` returns
six lines, including the other definition, its caller, a comment and a string.

## Run the sample

From the Verona checkout on macOS, build the CLI and install
[Serena 2.1.0](https://pypi.org/project/serena-agent/2.1.0/) in a separate
[uv environment](https://docs.astral.sh/uv/pip/environments/).

```sh
cargo build --locked -p verona-cli
sample=$(mktemp -d)
uv venv --python 3.13 "$sample/env"
uv pip install --python "$sample/env/bin/python" 'serena-agent==2.1.0'
"$sample/env/bin/python" docs/testing/serena/measure.py \
  --verona "${CARGO_TARGET_DIR:-target}/debug/verona" \
  --serena "$sample/env/bin/serena" --repeats 3
```

Allow network access for installation and the first language-server download.
The [runner](serena/measure.py) uses separate temporary homes for Verona
and Serena and copies only the synthetic C++ file into the sample project.
It creates a read-only Serena project, expands the two paths in the
[server configuration](serena/config.toml), and grants the three named
queries in that temporary Verona home. Each trial launches the CLI in a
new session. The provider is a loopback HTTP fixture with a dummy credential.
No live model or provider account is needed.

A successful run prints six medians. It fails if the MCP tool declarations
differ from the allowlist, if a tool returns an error, if the result lacks
the expected evidence or authority notices, if the source changes, or if
byte counts vary within a task. The runner removes its temporary homes
and checkout on exit. The Python environment remains in `$sample/env`.

## Configure a project

Serena runs as a separate GPL-3.0-or-later process over stdio. Use a
project you are comfortable letting it and its language server read.
Verona's MCP tool filters control the model's available queries. The child
process still has the host account's filesystem access.

1. Create a [Serena project](https://oraios.github.io/serena/02-usage/050_configuration.html)
   from a C++ project directory with
   `"$sample/env/bin/serena" project create --language cpp --name verona-sample "$PWD"`.
   For an existing project, use its configuration instead. Set
   `read_only: true` in `.serena/project.yml`.
2. Copy the `[mcp.servers.serena]` table from [config.toml](serena/config.toml)
   into a dedicated `$VERONA_HOME/config/config.toml`. Replace the sample paths
   with absolute paths to the executable and the project. Host commands
   start in the directory containing the configuration file. Keep that
   Verona home specific to this project. A checkout-local configuration
   instead requires [checkout approval](../configuration.md#checkout-approval).
3. Start a new session. Allow individual queries only after reviewing their
   [MCP tool descriptions](../configuration.md#reviewing-mcp-tool-changes).
   For a headless fixture, the runner supplies exact-name rules for the three
   entries below. It never grants a wildcard.

| Request | Qualified tool | Arguments for the sample |
| --- | --- | --- |
| Outline | `mcp__serena__get_symbols_overview` | `{"relative_path":"pricing.cpp","depth":1}` |
| Body | `mcp__serena__find_symbol` | `{"relative_path":"pricing.cpp","name_path_pattern":"shipping/cents","include_body":true}` |
| Callers | `mcp__serena__find_referencing_symbols` | `{"relative_path":"pricing.cpp","name_path":"shipping/cents"}` |

## What changed on this fixture

These measurements used Verona [2128fba](https://github.com/plx/verona/commit/2128fbaa55ee9b1e4f53c076651d60f7a39d32cf),
a debug build on macOS, Python 3.13, Serena 2.1.0 and its clangd 19.1.2.
Three tasks × two configurations × three repetitions gave 18 CLI sessions.
Each used two scripted Messages requests and one actual tool call.
Both requests declare the tools. The second includes the tool result.
The script reverses the order of each pair on the middle repetition.

| Task | Built-in operation | Built-in result bytes | Serena result bytes | Built-in seconds | Serena seconds |
| --- | --- | ---: | ---: | ---: | ---: |
| Outline | `read` | 644 | 399 | 0.789 | 1.858 |
| Body | `grep` for `^int cents\(` | 225 | 415 | 0.725 | 1.965 |
| Callers | `grep` for `\bcents\b` | 405 | 542 | 0.691 | 3.832 |

The compact UTF-8 JSON `tools` array grew from 22,334 to 29,272 bytes,
an extra **6,938 bytes per request**. Result sizes measure the
`tool_result.content` array including authority notices. All byte counts
were stable. Times are median wall-clock seconds per fresh process, including
startup. Only the first Serena process in the run downloads clangd. Other
builds were running on the same Mac, so timing is approximate.

The outline saved 245 result bytes on this tiny file. The built-in body
query matched both definitions. Serena returned one qualified definition
and its location. The reference result included surrounding code and marked
the call in `quote`, omitting all the unrelated matches. These queries trade
a larger tool list and startup cost for less disambiguation work. This
exercise measures the evidence a model receives. The scripted choices
and synthetic usage counts tell us nothing about model accuracy or billing.
