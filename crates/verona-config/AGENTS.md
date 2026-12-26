# Agent notes: verona-config

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns layered configuration, section schemas, ignore lists and patterns,
  storage roots, project identity, the home directory and `EnvSnapshot`
  (`src/env_snapshot.rs`), the variables Verona interprets. Other readers:
  `verona-credentials` (secrets), `verona-telemetry` (logging), and
  code that passes named variables to a child with a cleared environment.
  `verona-instructions` takes its values from its caller.
- Wrap a locked `File` in `FileLock` (`crates/verona-config/src/lock.rs`) at
  once.
- Keep discovered files inside a directory with `PathBoundary`
  (`crates/verona-config/src/boundary.rs`).
- `verona-store` owns the names inside a project directory
  (`crates/verona-store/src/layout.rs`); name none of them here.

## Rules

- Register every section a crate reads in `BUILTIN_SECTIONS` with its
  owner, and read it through its `SectionSpec`.
- `Config::section` keeps rejected values of `CREDENTIALS` and `FREE_FORM`
  sections out of errors for every reader. Omit the `-c` argument from an
  error about the shape of a section or profile, and from a warning or error
  about an unknown key. For another wrong value, use `Source::for_value_at`.
- Only "not found" becomes absence. Propagate `ProjectSource::infer` errors,
  so an unreadable `.git/config` cannot move the project's storage.
- Settings a repository must not control come from `Config::host_settings`,
  and settings that run a command or start a server from
  `Config::execution_settings`. Only the host calls `set_workspace_trusted`.
  Mark a section that holds only such settings `SectionScope::HostOnly`
  or `SectionScope::Trusted`.
- Find personal settings with `ProjectIdentity::for_config_root`, and a data
  directory with `resolve` and the working directory.
- `project_key`, `ProjectSource::project_id` and their hash contexts name
  every user's directories. Keep the ids and keys that tests pin.
- Keep a variable that a host layer names in `credentials.<provider>.env`
  out of the environment layer (`provider_key_vars`). Ignore that list in
  project and checkout-local files, or a repository could switch off a
  user's setting.
- Keep each provider override as a parsed `HttpEndpoint<ApiRoot>` or its
  error. Apply the caller's policy with `EnvSnapshot::base_url` and discard
  rejected values.
- `Debug` of settings or raw environment values shows keys, names and
  sources, never a value.

## Types

- Use `KeyPath` for configuration keys. Parse `-c` once with
  `Override::parse` and pass the result to `Loader::overrides`.
- `ProjectId` names a data directory, `ProjectKey` a personal one.

## Tests

- `crates/verona-config/tests/`, where `reference.rs` checks the section
  table in `docs/configuration.md`.
- `cargo test -p verona-config`
- `cargo clippy -p verona-config --all-targets -- -D warnings`
- `just config-reference` after a section change; review its diff.

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).
