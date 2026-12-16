# Review notes: verona-cli

Apply the [root checklist](../../REVIEW.md) first. These items cover the
`verona` binary: its arguments and output, how it loads host and project
settings, and what it runs and serves.

- A setting that names a credential, a provider endpoint, a
  `chat_completions` registration or `instructions.external_imports` is
  read from the host view (`Config::host_settings`), never from the merged
  configuration, so a checkout cannot set it (`settings::load`,
  `instruction_settings`, `src/settings.rs`). A setting that starts a
  process or runs code goes through `Config::execution_settings`, which
  leaves out the project layers until `verona trust`, as verona-mcp,
  verona-hooks and verona-lsp do.
- One `SecretList`, built in `provider_logging` (`src/run/setup.rs`),
  scrubs the log sinks and tool output (`SchedulerConfig::secrets`). A new
  credential source the CLI resolves, such as a helper, a variable or a
  header, adds its values there with `add_credential`.
- `verona serve` on stdio, and with `--acp`, owns standard output for
  protocol frames. Nothing on those paths writes to stdout; diagnostics go
  to standard error or `--log-file`.
  ([protocol reference](../../docs/protocol.md#out-of-process-clients))
- `anyhow` is allowed here and in no library crate. Errors reach
  `dispatch` (`src/main.rs`) as `anyhow::Error` with their chain, and
  `dispatch` prints them once with `{error:#}`. Nothing on the
  way flattens a cause into text with `anyhow!("{e}")`, `.to_string()` or
  `format!`, and a `.context(..)` message names only its own step. Today
  `dispatch` flattens the doctor's error with `anyhow!("{e}")`, which drops
  its causes ({{KEY:error-display}}).
- `Exit`, the table in the crate docs and `EXIT_CODES_HELP` (`src/main.rs`)
  change together; `exit_codes_match_the_table` and `tests/exit_codes.rs`
  check them. The `status` values of `--output-format json` and their exit
  codes (`render_result`, `src/run.rs`) are documented in the
  [user guide](../../docs/user-guide.md), so a change updates it. Today
  `status` counts a stop sequence as `completed` ({{KEY:turn-completion}}).
- An argument with a rule parses into its type through clap (`FromStr` or a
  `value_parser`, as `ConfigOverride` in `src/args.rs` does), so a bad
  value exits with code 2 before any work starts. Today `-c` keys are split
  by hand instead of parsed as a `KeyPath` ({{KEY:config-override-keypath}}),
  and `--otel-traces-endpoint` is a `String` checked only when an engine is
  built, so `serve` starts and then fails every session open
  ({{KEY:otel-endpoint}}).
- `verona doctor` checks through the parsers and tables the commands use,
  not copies of them. Today `check_manifest` (`src/doctor.rs`) and
  `mcp_names` (`src/doctor/layouts.rs`) parse MCP manifests with their own
  1 MiB limits, and `check_credentials` names `GOOGLE_BASE_URL` where
  `src/settings/providers.rs` reads `GEMINI_BASE_URL`
  ({{KEY:doctor-fixes}}).
- A command builds at most one Tokio runtime, and nothing inside it blocks
  on async work with `block_in_place` or `Handle::block_on`. Today six
  sites build their own (`src/commands.rs`, `decision_eval`,
  `src/models.rs` twice, `src/serve.rs`, `src/run.rs`), and `server_engine`
  (`src/run/setup.rs`) calls `block_in_place`, which panics on a
  current-thread runtime ({{KEY:async-cli}}).
