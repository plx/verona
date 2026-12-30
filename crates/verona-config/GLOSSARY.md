# Glossary: verona-config

Shared terms and the Types table are in the
[root glossary](../../GLOSSARY.md); this file adds this crate's words.

## Terms

- **Package inventory** holds the exact files read at registration, under
  logical package names. `PackageInventory` (`crates/verona-config/src/packages.rs`)
  keeps the original directory separately for provenance. Each root's
  `PackageProvenance` records the selected boundary, candidates and policy.
  Restoration checks the same manifest rules against stored bytes.
- **Resource binding** gives a native alias one public target of the
  requested kind. `ResourceBindings` (`crates/verona-config/src/resources.rs`)
  extends the selected parent's aliases with fresh names. Only references
  from a declaration in the same package can reach its private exports.

- **Layer**: one source of configuration, `Layer`
  (`crates/verona-config/src/layer.rs`), lowest precedence first: `default`,
  `user`, `project`, `personal`, `local`, `env` and `flags`. The personal
  file, `<config>/projects/<key>/config.toml`, is one person's settings for
  a project and all its worktrees; the local file,
  `.verona/config.local.toml`, is for one checkout. `LayerData` is what one
  layer contributes. The journal records a coarser layer; see
  [Layer](../../GLOSSARY.md#other-words-with-more-than-one-meaning).
- **Source, origin and provenance**: a `Source` is a value's `Layer` and its
  `Origin`: built in, a file and position, an environment variable or a
  flag (`crates/verona-config/src/layer.rs`). `Provenance`
  (`crates/verona-config/src/load.rs`) is the effective source and the
  sources it overrode. This origin is not a repository's origin URL
  (`ProjectSource::Origin`, `crates/verona-config/src/paths.rs`).
- **Key path**: `KeyPath` (`crates/verona-config/src/layer.rs`), a TOML dotted
  key such as `roles."my role".model`. A `VERONA_*` variable outside
  `RESERVED_ENV_VARS` sets the key its lowercased name spells, with `__`
  between segments, unless a host layer names it in a provider's
  `credentials.<provider>.env` list. The CLI parses each `-c` argument as an `Override`
  (`ConfigOverride` in `crates/verona-cli/src/args.rs`). The override
  carries its parsed `KeyPath` to `Loader::overrides`, even for quoted keys
  containing `=`.
- **Section**: a top-level table that one crate owns, registered as a
  `SectionSpec` in `BUILTIN_SECTIONS` or with `Schema::register`
  (`crates/verona-config/src/schema.rs`). An unknown top-level key only warns,
  and so does an unknown key in a table that `SectionSpec::known_keys` lists.
  Owners read a section by its spec with `Config::section`, or with
  `Config::get_section` when the type implements the `Section` trait, as
  `CredentialsConfig` does. `SectionSpec::key` names a key under a section.
  Its `SectionScope` says which layers it takes effect from: `Any`,
  `Trusted` (the project and local files only in a trusted checkout) or
  `HostOnly`.
- **Ignore file list**: `visibility.ignore_files` or
  `checkpoints.ignore_files`, which `ignore_files::visibility` and
  `ignore_files::checkpoints` (`crates/verona-config/src/ignore_files.rs`)
  read for `verona-tools-fs` and `verona-checkpoint`. Unlike other arrays, a
  list in the project or local file adds to the lower layers' list instead of
  replacing it. `Config::get` still returns the highest layer's value alone.
  `IgnorePatterns` (`crates/verona-config/src/ignore_patterns.rs`) matches the
  lines of one such file for both crates.
- **Reading** (of an ignore file): `Reading`
  (`crates/verona-config/src/ignore_patterns.rs`), one of the two ways to
  understand its lines, as the `ignore` crate does or as Git does. `{a,b}` is
  `a` or `b` for the crate and a name with braces for Git. A path is excluded
  when either reading excludes it.
- **Profile**: a table under `[profiles.<name>]` that a layer applies after
  its own keys. A `profile=<name>` flag, `Loader::profile` or
  `VERONA_PROFILE` selects it, in that order of precedence
  (`crates/verona-config/src/load.rs`).
- **Workspace trust**: the host's decision, `Config::set_workspace_trusted`;
  no file can set it. Untrusted, `Config::execution_settings` drops the
  `project` and `local` layers, so hooks, MCP servers and language servers
  come from host-owned layers only (`crates/verona-config/src/load.rs`).
- **Storage roots**: `<config>`, `<data>`, `<state>`, `<cache>` and
  `<logs>`, held by `StorageLayout` (`crates/verona-config/src/paths.rs`).
  `VERONA_HOME` puts all five under one directory.
- **Project identity**: `ProjectIdentity`
  (`crates/verona-config/src/personal.rs`), the path the project root has in
  its repository's main checkout. Its `key`, a
  [project key](../../GLOSSARY.md#session-project-and-workspace), names the
  personal file, so a linked worktree shares its main checkout's file.
- **Project source**: `ProjectSource` (`crates/verona-config/src/paths.rs`),
  what the project id is derived from: `Origin`, `RepositoryRoot` or
  `WorkingDirectory`. For a repository with no `.git/config`,
  `ProjectSource::infer` uses the repository root. If the file exists
  but cannot be read, it returns `PathsError::Io`.
- **Path boundary**: `PathBoundary` (`crates/verona-config/src/boundary.rs`),
  a directory that a discovered file must stay inside once every link is
  followed. `verona-commands` and `verona-skills` check what they load with
  it. `Located` says where a path leads: inside, outside or nowhere. The
  boundary and the paths inside and outside it are each a `CanonicalPath`
  (`crates/verona-config/src/canonical.rs`), and only this crate makes one.
  Before opening a definition, discovery also asks the host's
  [discovery gate](../../GLOSSARY.md#paths) about the route to that path.
- **Project root**: the directory whose `.verona/` holds the project and
  local files (`Loader::project_root`, `crates/verona-config/src/load.rs`).
  It is a `ConfigRoot`, the [config root](../../GLOSSARY.md#paths).
