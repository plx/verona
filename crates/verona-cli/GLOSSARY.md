# Glossary: verona-cli

Shared terms, including the config root, and the Types table are in the
[root glossary](../../GLOSSARY.md); this file adds this crate's words.

## Terms

- **Exit code**: `Exit` (`crates/verona-cli/src/main.rs`): 0 success, also
  for `--help` and `--version`; 1 failure; 2 usage error; 130 interrupted; 3
  is reserved. `EXIT_CODES_HELP` repeats the table, and a test checks that
  the two agree. A failed command prints `verona <command>: {error:#}`,
  which repeats a cause that an error's message already includes
  ({{KEY:error-display}}).
- **Run status**: the `status` field of `verona run --output-format json`, a
  `&str`: `completed`, `incomplete` (a command ended without a validated
  scope result), `interrupted`, `stopped`, `budget_limit`,
  `iteration_limit` or `failed` (`render_result`,
  `crates/verona-cli/src/run.rs`). It is derived from the
  [loop stop](../verona-core/GLOSSARY.md), and counts a stop sequence as
  `completed` ({{KEY:turn-completion}}).
- **Headless**: `verona run` builds its engine without interactive
  approvals (`engine`, `crates/verona-cli/src/run/setup.rs`), so a call
  that would ask gets the approval fallback. `verona serve` turns them on
  (`server_engine`).
- **Serve modes**: `verona serve` speaks the session protocol on stdio (the
  default) or on a same-user Unix socket (`--socket`), or ACP on stdio
  (`--acp`) (`crates/verona-cli/src/serve.rs`). `Host` builds one `Engine`
  on first use and implements `WireEngine` and the ACP `SessionHost`
  (`crates/verona-cli/src/serve/acp.rs`).
- **Host settings**: `settings::load` (`crates/verona-cli/src/settings.rs`)
  returns the configuration and `Config::host_settings`, the same layers
  without `project` and `local`. Credentials, `chat_completions`
  registrations and `instructions.external_imports` are read from the host
  settings only, so a checkout cannot set them.
- **Built-in provider**: one of `SUPPORTED`
  (`crates/verona-cli/src/settings/providers.rs`): `anthropic`, `openai` and
  `google`. `adapter` reads its base URL from `ANTHROPIC_BASE_URL`,
  `OPENAI_BASE_URL` or `GEMINI_BASE_URL`, but `verona doctor` builds the
  variable name from the provider name and names `GOOGLE_BASE_URL`
  (`crates/verona-cli/src/doctor.rs`). {{KEY:doctor-fixes}} adds one table
  for both.
- **Chat Completions registration**: a `[chat_completions.<name>]` table in
  the host settings (`crates/verona-cli/src/settings/providers/chat.rs`)
  adds a provider `<name>` with a base URL, an optional `LocalServer`
  `profile`, headers, auth and per-model limits, and adds its models to the
  catalog. `<name>` cannot be a built-in provider or `priority`.
- **Profile**: three things. A configuration profile, `[profiles.<name>]`
  ([config glossary](../verona-config/GLOSSARY.md)); the `profile` of a
  Chat Completions registration, a `LocalServer` kind; and a child agent
  profile, an agent definition from Verona or, when enabled, a Claude
  subagent, that a child session can run as
  (`crates/verona-cli/src/run/profiles.rs`).
- **Log level**: `LoggingArgs::level` (`crates/verona-cli/src/args.rs`):
  `--log-level`, else `error` for `-q`, else `warn` raised one step per
  `-v`. `install_logging` (`crates/verona-cli/src/run/setup.rs`) passes it
  as the filter when a flag is given or neither `VERONA_LOG` nor `RUST_LOG`
  is set. So `-v` means `info` here, while telemetry's `Verbosity`, which
  the CLI does not use, maps one `-v` to `debug`. `--log-format text` is
  telemetry's `LogFormat::Human`.
