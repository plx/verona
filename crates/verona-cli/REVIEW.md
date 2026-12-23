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
- A new built-in section has an entry in the
  [validation examples](tests/config/sections.rs). Which layers and
  platforms activate the example? Check one accepted and one rejected
  setting through `config validate --json` and the same offline reader
  used at startup, or explain exactly what needs a running session.
  Keep private values out of the diagnostic.
- One `SecretList`, shared by `process_logging` (`src/run/setup.rs`),
  scrubs the log sinks and tool output (`SchedulerConfig::secrets`). A new
  credential source the CLI resolves, such as a helper, a variable or a
  header, adds its values there with `add_credential`.
- Check private logging in a terminal and on redirected stderr, with
  and without the CLI feature. Exercise quiet mode and both formats.
  The fixed disclosure warning in `warn_disclosure` (`src/run/setup.rs`)
  must reach stderr before any private value, even with logging off.
  Keep ordinary diagnostics on [the checked path](../../docs/logging.md).
  Start services strict before workers and preserve the single scrubber
  through failed engine builds. Check early Unix client disconnects and
  automatic discovery with file and quiet logging. Keep explicit command
  reports separate and let the listener accept clients during log setup.
- `verona serve` on stdio, and with `--acp`, owns standard output for
  protocol frames. Nothing on those paths writes to stdout; diagnostics go
  to standard error or `--log-file`.
  ([protocol reference](../../docs/protocol.md#out-of-process-clients))
- `anyhow` is allowed here and in no library crate. Errors reach `dispatch`
  (`src/main.rs`) as `anyhow::Error` with their chain, and `dispatch` prints
  them once with `{error:#}`. Nothing on the way flattens a cause into text
  with `anyhow!("{e}")`, `.to_string()` or `format!`, and a `.context(..)`
  message names only its own step.
- An error, a configuration value or a diagnostic can quote an untrusted
  checkout. `dispatch`, `render_result` (`src/run.rs`), `verona config` and
  `verona doctor` print such text through `Escaped` or `escape_toml`. JSON
  from `config` and `doctor` goes through `write_json` (`src/config.rs`),
  whose escapes read back as the original characters. `config watch` needs
  neither, because it prints only key paths and errors from
  `verona-config`. The tests in `tests/config/escapes.rs` check both forms.
- `Exit`, the table in the crate docs and `EXIT_CODES_HELP` (`src/main.rs`)
  change together; `exit_codes_match_the_table` and `tests/exit_codes.rs` check
  them. The `status` values of `--output-format json` and their exit codes
  (`render_result`, `src/run.rs`) are documented in the
  [user guide](../../docs/user-guide.md), so a change updates it.
  A stop sequence ends a turn through `StopReason::ends_turn`. The CLI
  handles it as `LoopStop::EndTurn`, including the incomplete command check.
- An argument with a rule parses into its type through clap (`FromStr` or a
  `value_parser`, as `ConfigOverride` in `src/args.rs` does), so a bad value
  exits with code 2 before any work starts. Clap's own error quotes the
  value, so a flag that can hold a secret uses `EndpointParser` or
  `OverrideParser` (`src/args.rs`). `ConfigOverride` aliases
  `verona_config::layer::Override`. `settings::loader` passes it to
  `Loader::overrides` without splitting or reparsing quoted keys.
- `verona doctor` uses the same parsers and tables as startup.
  `settings::sandbox` checks the launcher offline. Only startup runs
  `Sandbox::probe`. `settings::shell` reads login settings only on Unix
  without a sandbox, even if login capture is off.
  `Checkout::load` (`src/run/setup.rs`), `config validate` and `doctor` check
  the permission rules with `settings::validate_permissions`. A session gets
  the rules that it returns, with the directories that it used.
  `check_credentials` takes the variable name from `BuiltinProvider::base_url_var`.
  `layouts::check` (`src/doctor/layouts.rs`) calls `Servers::inspect` once.
  The report has one `server.<name>` check per merged declaration, preserves
  checkout approval warnings and never starts a server or prints its values.
- A process builds at most one Tokio runtime through the
  [CLI runtime](src/runtime.rs). Every entry point uses `build` and
  `claim`. Nothing inside the runtime blocks on async work with
  `block_in_place` or `Handle::block_on`. Unit tests that drive commands
  supply their own runtime, as in `decision_eval::run_with`.
- A command that resolves provider credentials runs under `runtime::run`,
  `runtime::offline` or `runtime::serve`, so that Ctrl-C kills a running
  helper. Tokio then keeps the signal, so in `run` and `offline` each later
  wait up to the turn goes through `Interrupt`
  ([tests](tests/run/interrupt.rs)). Work that can refresh a token uses
  `Interrupt::resolving`, which waits for it. A wait on the terminal comes
  before the runtime (#1181).
- `assemble` (`src/run/setup.rs`) builds the preamble of a new session for
  every command, also when the command resumes a session. That session
  replays its own preamble. `Loaded::startup_model` selects the model of a new
  session for the same reason. Each new child gets a preamble for the model that it
  starts on (`child_preamble`). `Prompts::load` reads what the preambles have
  in common, once for each command. A file, Git or clock read in
  `Prompts::preamble` would give two children on one model different prompts,
  and the provider's cache would miss. The contract of `--output-schema` goes to
  `EngineBuilder::output_contract` and not into the setup, so no child gets
  it. ([tests](tests/run/child_setup.rs))
- `verona serve` keeps one engine (`BuildCell`, `src/serve.rs`). If no provider
  can serve `main`, that engine is set up for a recorded session and must never
  start a new one, or resume one that recorded no model: it would run on the
  model of another session. `ServerEngine::opens` (`src/run/setup.rs`) decides
  this for each open. `EngineBuilder::build_replacing` keeps the active sessions
  when a later open needs another engine. ([tests](tests/run/serve_resume.rs))
