# Agent notes: verona-config

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns layered configuration, the section schema, storage roots, project
  identity, the home directory and the snapshot of the process
  environment that Verona interprets. Other readers: `verona-credentials`
  (secrets), `verona-telemetry` (`VERONA_LOG`, `VERONA_LOG_PRIVATE`,
  `RUST_LOG`, `NO_COLOR`), and code that copies named variables into a child
  whose environment it cleared (checkpoint Git, exec login capture).
  `verona-instructions` takes its values from its caller. The snapshot
  is `EnvSnapshot` (`src/env_snapshot.rs`).
- `verona-store` owns the names inside a project directory
  (`crates/verona-store/src/layout.rs`); name none of them here.

## Rules

- Register every section a crate reads in `BUILTIN_SECTIONS`
  (`crates/verona-config/src/schema.rs`) with its owner, and read it
  through its `SectionSpec`.
- In `crates/verona-config/src/load.rs`, redact rejected credential values
  in `Config::section` for every reader. Omit the original `-c` argument
  from every section shape error in `Config::section_table` and from every
  warning or error about an unknown key. For a wrong value, take the source
  through `Source::for_value_at` (`crates/verona-config/src/layer.rs`).
- Only "not found" becomes absence. Propagate `ProjectSource::infer`
  errors (`crates/verona-config/src/paths.rs`) so an unreadable
  `.git/config` cannot silently move the project's storage.
- Settings a repository must not control come from `Config::host_settings`,
  and settings that run a command or start a server from
  `Config::execution_settings`. Only the host calls `set_workspace_trusted`.
  Mark a section that holds only such settings `SectionScope::HostOnly`
  or `SectionScope::Trusted`.
- `Loader::project_root` and `ProjectIdentity::resolve` take the config
  root, never the working directory (PR #487).
- `project_key`, `ProjectSource::project_id` and their hash contexts name
  every user's directories; `project_key_is_stable` pins them.
- Keep a variable that a host layer names in `credentials.<provider>.env`
  out of the environment layer (`provider_key_vars` in
  `crates/verona-config/src/load.rs`). Ignore that list in project and
  checkout-local files, or a repository could switch off a user's setting.
- Keep each provider override as a parsed `HttpEndpoint<ApiRoot>` or its
  error in `crates/verona-config/src/env_snapshot.rs`. Apply the caller's
  policy with `EnvSnapshot::base_url` and discard rejected values.

## Types

- Use `KeyPath` for configuration keys. Parse `-c` once with
  `Override::parse` (`crates/verona-config/src/layer.rs`) and pass
  the result to `Loader::overrides`.
- Project id and key are `String` until #784. #770 adds `ConfigRoot` and
  `AbsolutePath`.

## Tests

- `crates/verona-config/tests/`, where `reference.rs` checks the section
  table in `docs/configuration.md`.
- `cargo test -p verona-config`
- `cargo clippy -p verona-config --all-targets -- -D warnings`
- `just config-reference` after a section change; review its diff.

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).
