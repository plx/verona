# Agent notes: verona-cli

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns the `verona` binary: arguments (`crates/verona-cli/src/args.rs`),
  exit codes (`Exit`), settings loading and the commands.
- The only crate that may use `anyhow` or print to stdout or stderr. Today
  `verona-checkpoint` and `verona-mcp` also use `anyhow` (#790).
- `doctor` calls the parsers and provider facts the commands use. Read
  effective server declarations once with `Servers::inspect`
  (`crates/verona-mcp/src/config.rs`) and use `BuiltinProvider::base_url_var`
  (`crates/verona-cli/src/settings/providers.rs`) for provider variables.
- Share `settings::mcp_servers` (`crates/verona-cli/src/settings.rs`) between
  startup and `config validate`. Offline discovery needs only credential
  variable names. Never resolve credentials or attach clients to validate.
- Reads the process environment only through the crates that own it:
  `verona-config`, `verona-credentials` and `verona-telemetry`. The home,
  the harness directories, the shell, `PATH` and the base URLs come from
  `settings::env_snapshot`, and the log filter from `env_directives`.

## Rules

- Validate an argument when clap parses it, into a library type, so a bad
  value exits with code 2. Pass each parsed `-c` value (`ConfigOverride`
  in `crates/verona-cli/src/args.rs`) through `Loader::overrides` once.
- Use `EndpointParser` in `crates/verona-cli/src/args.rs` for HTTP
  endpoint flags so clap never prints a rejected URL.
- Add no Tokio runtime builder, `block_in_place` or `Handle::block_on`: a
  process runs at most one runtime. Today six commands build their own, and
  `server_engine` calls `block_in_place` (#792).
- Errors reach `dispatch` as `anyhow::Error` and print once with
  `{error:#}`; never flatten a cause into text.
- `verona serve` on stdio, and with `--acp`, owns stdout for protocol
  frames. Write diagnostics to stderr or `--log-file`.
- Read credentials, provider endpoints, `chat_completions` registrations
  and `instructions.external_imports` from `Config::host_settings`, and
  anything that starts a process from `Config::execution_settings`.
- Build native transports through `BuiltinProvider::cataloged` in
  `crates/verona-cli/src/settings/providers.rs` so a resumed session can
  restore its catalog and reuse the connection pool.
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
