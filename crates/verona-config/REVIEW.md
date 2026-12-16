# Review notes: verona-config

Apply the [root checklist](../../REVIEW.md) first. These items are specific
to `verona-config`.

- Every section that a crate reads is in `BUILTIN_SECTIONS`, or registered
  with `Schema::register`, with its owner and summary, and is read through
  its `SectionSpec`. `just config-reference` regenerates the table in
  `docs/configuration.md`. Today `sandbox` and `credentials` are read but
  not registered, and owners name sections with string literals
  ({{KEY:config-sections}}). ([GLOSSARY.md](GLOSSARY.md))
- Callers keep the `ConfigError::Invalid` that `Config::section` returns,
  which names the key, the file and the line. Today six callers replace it
  with fixed text ({{KEY:error-collapse}}).
- A setting that a repository must never control, such as a credential
  helper, a provider endpoint or `instructions.external_imports`, is read
  from `Config::host_settings`. A setting that runs a command or starts a
  server, such as hooks, MCP servers and language servers, is read from
  `Config::execution_settings`, which drops the `project` and `local`
  layers until the host trusts the workspace. Only the host calls
  `set_workspace_trusted`; no file can set it.
  ([GLOSSARY.md](GLOSSARY.md))
- A change to `project_key`, `ProjectSource::project_id` or the hash
  contexts they use moves every user's state, data and personal-settings
  directories, and new ids stop matching the ones journaled in
  `session.project_assigned`. The values pinned in `project_key_is_stable`
  stay, or the PR says how existing directories move.
  ([GLOSSARY.md](../../GLOSSARY.md#session-project-and-workspace))
- An I/O error other than "not found" while deriving project identity is
  reported, never read as absence. Today `ProjectSource::infer` reads an
  unreadable `.git/config` as no origin, which changes the project id
  ({{KEY:false-facts}}).
- The root passed to `Loader::project_root` or `ProjectIdentity::resolve`
  is the config root, not the working directory; PR #487 fixed a lookup
  that used the working directory. {{KEY:config-paths}} adds `ConfigRoot`
  so the compiler checks it. ([GLOSSARY.md](../../GLOSSARY.md#paths))
- A linked worktree gets its main checkout's personal file only after the
  back-link check in the `personal` module docs, so a crafted `.git` file
  cannot read another project's settings. Storage stays owner-only:
  `create_dir` makes directories `0o700`, and `ensure_personal_file`
  creates the personal file `0o600`.
- A `VERONA_*` variable that Verona reads directly is in
  `RESERVED_ENV_VARS` (`src/layer.rs`); any other `VERONA_*` name sets a
  configuration key. The home directory comes from one resolver in
  `verona_config::paths`. Today it is resolved four ways in four crates
  ({{KEY:env-home}}).
