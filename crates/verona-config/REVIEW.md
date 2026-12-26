# Review notes: verona-config

Apply the [root checklist](../../REVIEW.md) first. These items are specific
to `verona-config`.

- Every section that a crate reads is in `BUILTIN_SECTIONS`, or registered with
  `Schema::register`, with its owner and summary, and is read through its
  `SectionSpec`. `just config-reference` regenerates the table in
  `docs/configuration.md`. ([GLOSSARY.md](GLOSSARY.md))
- An unknown key in a section gets a message. An owner that decodes the
  section refuses it. An owner that looks up single keys lists them in
  `SectionSpec::known_keys` (`src/schema.rs`), so that the loader warns, or
  refuses the rest itself, as `check_keys` does for `[permissions]`
  (`crates/verona-permissions/src/section.rs`). The test
  `no_section_accepts_an_unknown_key_without_a_message`
  (`crates/verona-cli/tests/config/sections.rs`) checks each section.
- Callers keep the `ConfigError::Invalid` that `Config::section` returns, which
  names the key, the file and the line. Use `ConfigError::redact_value` for
  sensitive input.
- An error about a section in `FREE_FORM` (`src/schema.rs`) names the key,
  its source and what was expected, never the rejected value or the `-c`
  argument. `Config::section` does this for every reader. A new section with a
  table that takes any value is added there, or its owner keeps the values out
  itself. A type read from one refuses a value with
  `serde::de::Error::invalid_value`. Any other message of its own becomes
  "invalid value", which does not say what was expected. (#1267)
- A client of `verona serve` reads `ConfigError::without_paths`, which has no
  path and no value. A reader that builds an error with `Config::invalid` and
  quotes the value in it adds `ConfigError::quoting_value`. A new variant, and
  one of `PathsError`, needs a case in the tests of `without_paths` in
  `tests/escape.rs`. (#1476)
- An error that names a missing field gives the key of the table that lacks
  it. `deserialize_at` (`src/load.rs`) finds the key by the error's span, so
  it renders the section as an inline table, where each table has its own.
- A message shows text from a file, a variable or an argument through
  `Escaped` (`crates/verona-types/src/escape.rs`), and TOML that a person
  reads goes through `escape_toml` (`src/escape.rs`), which keeps the
  values. Use `Escaped::line` for a key, a path or an argument, so that a
  line break in it cannot add a line to the message. The fields of
  `ConfigError`, `WarningKind` and `Origin` hold the original text, except
  that `deserialize_at` (`src/load.rs`) already escapes `message` when the
  key or value at fault holds a line break. A new variant needs a case in
  `tests/escape.rs`.
- A setting that a repository must never control, such as a credential
  helper, a provider endpoint or `instructions.external_imports`, is read
  from `Config::host_settings`. A setting that runs a command or starts a
  server, such as hooks, MCP servers and language servers, is read from
  `Config::execution_settings`, which drops the `project` and `local`
  layers until the host trusts the workspace. Only the host calls
  `set_workspace_trusted`; no file can set it.
  ([GLOSSARY.md](GLOSSARY.md))
- A checkout can add to the lists of ignore files but never take a file off
  one, in either of its files, trusted or not. Read them through
  `src/ignore_files.rs`, never with `Config::get` or `Config::section`, which
  return the highest layer's list alone.
- `IgnorePatterns` (`src/ignore_patterns.rs`) decides for the file tools and for
  file checkpoints. Code that keeps paths away asks it for every `Reading`, the
  `ignore` crate's and Git's, and a path is excluded when either one excludes
  it. Ignoring case only adds matches. A line that neither reading can use as
  written stays invalid. The message of an `IgnorePatternsError` can reach the
  model, so only its source quotes a pattern.
- A change to `project_key`, `ProjectSource::project_id` or the hash
  contexts they use moves every user's data and personal-settings
  directories and trust records, and new ids stop matching the ones journaled
  in `session.project_assigned`. The values pinned in `project_key_is_stable`
  and `project_ids_are_stable_and_separate_sources` stay, or the PR says how
  existing directories move.
  ([GLOSSARY.md](../../GLOSSARY.md#session-project-and-workspace))
- `ProjectSource::infer` (`src/paths.rs`) reports I/O errors other than
  "not found". An unreadable `.git/config` must preserve the error so the
  caller cannot select another project id by accident.
- `Override::parse` (`src/layer.rs`) keeps the parsed `KeyPath` even when
  a quoted key contains `=`. `Loader::overrides` accepts those parsed
  values in order. A later override of the same key wins.
- A type that holds settings or raw environment values, such as `Loader`,
  `Override`, `LayerData` or `Config`, has a hand-written `Debug` that shows
  keys, variable names and sources, never a value. A test that checks what
  one of them holds reads the values, not its `Debug` output. `EnvSnapshot`
  derives `Debug`, because it holds only paths and checked endpoints, which
  reject a user name, password or query.
- A lookup of project settings takes a `ConfigRoot`, as `Loader::project_root`
  and `ProjectIdentity::for_config_root` do; PR #487 fixed a lookup that used
  the working directory. `ProjectIdentity::resolve` takes any path, so check
  that a caller wants the project's data directory and passes the working
  directory. ([GLOSSARY.md](../../GLOSSARY.md#paths))
- `PathBoundary` (`src/boundary.rs`) decides which commands and skills
  Verona loads. It judges only where a path ends, so it does not replace the
  permission policy for a path that a tool names. A caller opens a file by
  the path that `locate` returned, not the one it asked about. A dangling
  link is an error, except as the directory where a search starts: there it
  counts as no directory.
- A linked worktree gets its main checkout's personal file only after the
  back-link check in the `personal` module docs, so a crafted `.git` file
  cannot read another project's settings. Storage stays owner-only:
  `create_dir` makes directories `0o700`, and `ensure_personal_file`
  creates the personal file `0o600`.
- A `VERONA_*` variable that Verona reads directly or sets for a child
  process is in `RESERVED_ENV_VARS` (`src/layer.rs`), which `R7.reserved`
  of the conventions test checks. A variable that a host layer names as a
  provider key stays out of the environment layer (`provider_key_vars` in
  `src/load.rs`). Any other `VERONA_*` name sets a configuration key. The
  home directory comes from one resolver in `verona_config::paths`, and the
  other variables Verona interprets from one `EnvSnapshot`.
