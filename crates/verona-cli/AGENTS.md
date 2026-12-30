# Agent notes: verona-cli

The [root AGENTS.md](../../AGENTS.md) applies first.

## Ownership

- Own the `verona` binary, arguments, exit codes, settings and commands.
- Only this crate may print to stdout or, with `output::tell`, to stderr.
- Share `settings::offline::SETTINGS` readers across `doctor` and
  `config validate`. Inspect servers once with `settings::inspect_mcp_servers`.
- Share `settings::mcp_servers` across startup and validation. Validate with
  credential variable names only, without credentials or clients.
- Use `settings::ProjectFiles` (`crates/verona-cli/src/settings.rs`) to
  discover skills, commands and agent profiles.
- Use `BuiltinProvider::base_url_var` for provider variables and
  `BuiltinProvider::cataloged` to restore the catalog and reuse the pool
  (`crates/verona-cli/src/settings/providers.rs`).
- Read the environment only via `verona-config`, `verona-credentials` and
  `verona-telemetry`. Use `settings::env_snapshot` for home, harness paths,
  shell, `PATH` and base URLs and `env_directives` for the log filter.
- Never choose a session from the catalog alone, which can be behind. Use
  `sessions::find_current`.

## Rules

- Keep `settings::shell` and `settings::web_search` offline and host-only.
- Validate in clap with library types (bad arguments exit 2). Pass each
  `-c` value (`ConfigOverride` in `crates/verona-cli/src/args.rs`) to
  `Loader::overrides` once.
- Use `EndpointParser` for HTTP endpoint flags and `OverrideParser` for
  `-c`, in the same file, so clap prints no rejected value.
- Build one Tokio runtime per process. Unit tests that drive a command
  inject theirs. Add no `Handle::block_on`.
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
- Keep `tui` offline until explicit live setup. Keep diagnostics off screen.

## Types

- Convert `--permission-mode`'s `PermissionMode` mirror (for clap help in
  `crates/verona-cli/src/args.rs`) to `verona_types::PermissionMode` via `From`.

## Tests

- Run binary scenarios, ACP included, in `crates/verona-cli/tests/run.rs`.
  Check `--help` in `crates/verona-cli/src/snapshots/`.
- Take temporary directories from `tempfile`.
- `bazel test //crates/verona-cli/...`
- `bazel build --config=lint //crates/verona-cli/...`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).
