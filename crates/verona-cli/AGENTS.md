# Agent notes: verona-cli

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns the `verona` binary: arguments (`crates/verona-cli/src/args.rs`),
  exit codes (`Exit`), settings loading and the commands.
- The only crate that may use `anyhow` or print to stdout or stderr. Today
  `verona-checkpoint` and `verona-mcp` also use `anyhow` (#790).
- `doctor` calls the parsers and provider facts the commands use. Today
  `check_manifest` and `mcp_names` parse MCP manifests themselves, and
  `check_credentials` names `GOOGLE_BASE_URL` where
  `crates/verona-cli/src/settings/providers.rs` reads `GEMINI_BASE_URL`
  (#733).
- Reads the process environment only through the crates that own it:
  `verona-config`, `verona-credentials` and `verona-telemetry`. Today it
  reads `HOME`, the base URLs and the log variables itself (#752).

## Rules

- Validate an argument when clap parses it, into a library type, so a bad
  value exits with code 2. Today `-c` keys are split by hand instead of
  parsed as `verona_config::layer::KeyPath` (#735), and
  `--otel-traces-endpoint` is checked only when an engine is built (#736).
- Add no Tokio runtime builder, `block_in_place` or `Handle::block_on`: a
  process runs at most one runtime. Today six commands build their own, and
  `server_engine` calls `block_in_place` (#792).
- Errors reach `dispatch` as `anyhow::Error` and print once with
  `{error:#}`; never flatten a cause into text. Today `dispatch` flattens
  the doctor's error with `anyhow!("{e}")` (#739).
- `verona serve` on stdio, and with `--acp`, owns stdout for protocol
  frames. Write diagnostics to stderr or `--log-file`.
- Read credentials, provider endpoints, `chat_completions` registrations
  and `instructions.external_imports` from `Config::host_settings`, and
  anything that starts a process from `Config::execution_settings`.
- Add every credential value the CLI resolves to the one `SecretList`
  (`provider_logging`, `crates/verona-cli/src/run/setup.rs`) with
  `add_credential`.

## Types

- `--permission-mode` parses into `PermissionMode`
  (`crates/verona-cli/src/args.rs`), a mirror of
  `verona_types::PermissionMode` kept for clap's per-value help. Convert it
  with its `From` impl.

## Tests

- `crates/verona-cli/tests/` runs the binary. `tests/run.rs` holds most
  scenarios, ACP included. `--help` output is an insta snapshot in
  `crates/verona-cli/src/snapshots/`.
- Take temporary directories from `tempfile`. Today most files in
  `crates/verona-cli/tests/` build them by hand (#756).
- `cargo test -p verona-cli`
- `cargo clippy -p verona-cli --all-targets -- -D warnings`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).
