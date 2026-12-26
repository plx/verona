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
  [validation examples](tests/config/sections.rs), and one in
  `settings::offline::SETTINGS` (`src/settings/offline.rs`), the list that
  `config validate` and `doctor` go through. A key with a reader of its own
  has an entry too. Which layers and platforms activate the example? Check
  one accepted and one rejected setting through `config validate --json` and
  the same offline reader used at startup, or explain exactly what needs a
  running session. Keep private values out of the diagnostic.
- A command that needs the catalog of a new session gets it from
  `settings::catalog::load` (`src/settings/catalog.rs`), which puts the host's
  `chat_completions` models and the user's `models.json` on the saved or the
  bundled one. No other code calls `CatalogCache::load`, or the commands
  disagree. No setting names that file. `LoadError` has no path in its message,
  because a client of `verona serve` can get it. A command adds the path with
  `LoadError::with_file`. ([tests](tests/run/model_overrides.rs), #1391)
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
- Text from a checkout, a provider or a recorded session is printed through
  `Escaped` or `escape_toml`: a name, a path or a row with `Escaped::line`,
  and text with a layout of its own with `Escaped::block`, or with `lines`
  (`src/output.rs`) if its lines can end with `\r\n`. JSON goes through
  `write_json` or `write_json_pretty` in the same file, whose escapes read
  back as the original characters. Only the model's answer and the request in
  `inspect invocation` keep their bytes in a file or a pipe
  (`Output::write_original`). `config watch` needs none of these, because it
  prints only key paths and errors from `verona-config`. A new view has a test
  with `tests/fixtures/hostile.rs`, as text and as JSON.
- In the text and JSON formats, `render_event` (`src/run.rs`) prints each
  notice, live or recorded, on standard error and never on standard output.
  A run that ends with the text of a notice that it printed does not print it
  again ([tests](tests/run/notices.rs)).
- A command keeps its exit code and its output if nobody reads standard error.
  `tell` (`src/output.rs`) writes a message there and ignores a failure.
  `eprintln!` would panic. `clippy::print_stderr` rejects it, and nothing in
  `src` needs an exception. Only text that the command cannot do without, such
  as the question of `verona trust` or the report of `decision-import export`,
  ends it with an error ([tests](tests/exit_codes.rs)).
- A command that cannot write its answer to standard output returns the
  error, as `writeln!` with `?` does. `println!` would panic.
  `clippy::print_stdout` rejects it, and nothing in `src` needs an exception.
  If the command has changed something by then, `shown_after` (`src/output.rs`)
  adds that to the error, without any part of a credential. `verona run` names
  the session. A command that changed nothing this time does not claim it
  ([tests](tests/exit_codes.rs), [runs](tests/run/unread_output.rs), #1489,
  #1498).
- If a step fails after another step has changed something or has failed, the
  command tells both. `credentials remove` says that the key is gone if the
  grant stays. `Driven` (`src/run.rs`) holds why a turn failed beside the error
  of its output, and `stopped` (`src/serve.rs`) joins the errors of a server
  and of its sessions (#1507).
- `Exit`, the table in the crate docs and `EXIT_CODES_HELP` (`src/main.rs`)
  change together; `exit_codes_match_the_table` and `tests/exit_codes.rs` check
  them. The `status` values of `--output-format json` and their exit codes
  (`Ended`, `src/run.rs`) are documented in the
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
  the rules that it returns, with the directories that it used. All three read
  the skill allowances with `settings::skill_grants`.
  `invalid::check` (`src/doctor/invalid.rs`) adds a failed check for each
  invalid setting in `settings::offline::SETTINGS`, and the other checks leave
  such an error to it. It shows a reader's error only if that cannot hold a
  value (`Failure::shows_error`). An error type that wraps `ConfigError` has a
  case in `loader_error`, or the check cannot name the key.
  `check_credentials` takes the variable name from `BuiltinProvider::base_url_var`.
  Startup and `doctor` find the instruction files of a new session with
  `settings::start_instructions` and the settings from `settings::reads`, so
  that both leave out the same ones.
  `settings::ProjectFiles` gives startup, doctor and `verona commands` the
  same read check for skills, commands and agent profiles (#1392).
  `layouts::check` (`src/doctor/layouts.rs`) and `config validate` get the
  servers from `settings::inspect_mcp_servers`, so both report the same entries
  without a server (#1512).
  The report has one `server.<name>` check per merged declaration and never
  starts a server or prints its values. A declaration that stops a session
  fails its check, and so does Claude's state file. One that only a checkout
  without approval supplies is a warning (`unapproved`, `src/doctor.rs`), also
  if it is invalid, because no session reads it (#1472). If the approval would
  make a server of the user invalid, a second check of the same name has that
  warning, and the first one still says what the server is now (#1517).
  `agents::check` (`src/doctor/agents.rs`) finds agent files with the
  function that startup uses, `profiles::discover`
  (`src/run/profiles.rs`), so each file in a startup warning has a check.
  `Found::unused` names the files that another one with the same name hides,
  and startup says nothing about them. `profiles::discover` also chooses the
  directories, from the working directory up to the config root.
  Doctor prints a field's name and never its value.
- A process builds at most one Tokio runtime through the
  [CLI runtime](src/runtime.rs). Every entry point uses `build` and
  `claim`. Nothing inside the runtime blocks on async work with
  `block_in_place` or `Handle::block_on`. Unit tests that drive commands
  supply their own runtime, as in `decision_eval::run_with`.
- `build` also gives SIGCHLD a handler, in case the launcher ignored the
  signal. A command that starts a process, also through a library, therefore
  has a runtime by then ([tests](tests/run/ignored_sigchld.rs), #1540).
- `main` calls `init::finish` as its last step, for every command. A thread
  that `runtime::serve` left behind can still log, and the exit would cut its
  line. Nothing ends the process another way, such as `std::process::exit`.
  ([tests](src/main.rs), #1538)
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
  session for the same reason. Each new session gets a preamble for the model that
  it starts on (`session_preamble`). That can be another model for a child, or
  when a client of `verona serve` starts a session with a model or role control.
  The prompt of a child with a tool list describes only the tools on that list.
  `Prompts::load` reads what the preambles have in common, once for each
  command. A file, Git or clock read in `Prompts::preamble` would give two
  sessions on one model with the same tools different prompts, and the
  provider's cache would miss. The contract of `--output-schema` goes to
  `EngineBuilder::output_contract` and not into the setup, so no child gets
  it. ([tests](tests/run/child_setup.rs))
- `verona serve` keeps one engine (`BuildCell`, `src/serve.rs`). If no provider
  can serve `main`, that engine is set up for a recorded session and must never
  start a new one, or resume one that recorded no model: it would run on the
  model of another session. `ServerEngine::opens` (`src/run/setup.rs`) decides
  this for each open. `EngineBuilder::build_replacing` keeps the active sessions
  when a later open needs another engine. ([tests](tests/run/serve_resume.rs))
- Code that needs the data directory of a project takes `&ProjectDataPaths`,
  never a `&Path`, and finds the files in it with `verona_store::layout`. It
  takes no path of the object store beside it, which could be another
  project's. (#784)
- If the project's store cannot be opened, or no provider can serve the
  session, a client of `verona serve` gets the reason without a path.
  `Loaded::server_model` (`src/run/setup.rs`) resolves with
  `HeadlessProviders::with_client_reasons`, and the errors of `verona-store`
  leave the path out. Any other command names the file itself, as `open_store`
  in the same file does. (#1443)
- Any other error of the setup reaches a client through `describe`
  (`src/run/client_error.rs`), which leaves out paths and the values of
  settings. It shows an error that it does not know as it is, and a `match`
  there names each variant, so that a new one needs a decision. A change that
  adds an error to the setup, or a path or value to the message of one, adds
  an arm and a test there. The context of an error that shows a `Source` is a
  type with that source, such as `SettingPlace` (`src/settings.rs`), never a
  `String`. The server logs the path as a private field. (#1476)
