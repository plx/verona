# Agent notes: verona-cli

The [root AGENTS.md](../../AGENTS.md) applies first.

## Ownership

- Owns the `verona` binary: arguments (`crates/verona-cli/src/args.rs`),
  exit codes (`Exit`), settings loading and the commands.
- Only this crate may print to stdout or stderr and use `anyhow`. Today
  `verona-checkpoint` and `verona-mcp` also use `anyhow` (#790).
- Share parsers with `doctor`. Inspect effective servers once with
  `Servers::inspect` (`crates/verona-mcp/src/config.rs`).
- Share `settings::mcp_servers` (`crates/verona-cli/src/settings.rs`) between
  startup and `config validate`. Offline discovery needs only credential
  variable names. Never resolve credentials or attach clients to validate.
- Use `BuiltinProvider::base_url_var` for provider variables and
  `BuiltinProvider::cataloged` to restore the catalog and reuse the pool
  (`crates/verona-cli/src/settings/providers.rs`).
- Read the environment only via `verona-config`, `verona-credentials` and
  `verona-telemetry`. Use `settings::env_snapshot` for home, harness paths,
  shell, `PATH` and base URLs and `env_directives` for the log filter.

## Rules

- Keep `settings::shell` and `settings::web_search` offline and host-only.
- Validate in clap with library types (bad arguments exit 2). Pass each
  `-c` value (`ConfigOverride` in `crates/verona-cli/src/args.rs`) to
  `Loader::overrides` once.
- Use `EndpointParser` in `crates/verona-cli/src/args.rs` for HTTP
  endpoint flags so clap never prints a rejected URL.
- Build Tokio runtimes only in `crates/verona-cli/src/runtime.rs`, one per
  process. Unit tests that drive a command inject theirs. Add no
  `block_in_place` or `Handle::block_on`.
- Outside `serve`, resolve credentials under `runtime::Interrupt`. Read the
  terminal before it, and watch it after.
- Errors reach `dispatch` as `anyhow::Error` and print once with
  `{error:#}`; never flatten a cause into text.
- `verona serve` on stdio, and with `--acp`, owns stdout for protocol
  frames. Write diagnostics to stderr or `--log-file`.
- Read credentials, provider endpoints, `chat_completions` registrations
  and `instructions.external_imports` from `Config::host_settings`, and
  anything that starts a process from `Config::execution_settings`.
- Use `verona-log` for startup warnings. Register credentials with
  `provider_logging` on the one `SecretList` even after a socket warning.
  Start `serve` workers strict. Only `run` and `sessions resume` may call
  `init_cli_stderr`.

## Types

- Convert `--permission-mode`'s `PermissionMode` mirror (for clap help in
  `crates/verona-cli/src/args.rs`) to `verona_types::PermissionMode` via `From`.

## Tests

- Run binary scenarios, ACP included, in `crates/verona-cli/tests/run.rs`.
  Check `--help` in `crates/verona-cli/src/snapshots/`.
- Take temporary directories from `tempfile`. Today most files in
  `crates/verona-cli/tests/` build them by hand (#756).
- `cargo test -p verona-cli`
- `cargo clippy -p verona-cli --all-targets -- -D warnings`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).
