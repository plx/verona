# Configuration reference

Verona merges configuration from lowest to highest precedence.

1. Built-in defaults.
2. The user configuration file.
3. The tracked project file, `.verona/config.toml`.
4. Your personal configuration for this project, stored outside the checkout and shared by its worktrees.
5. The checkout-local file, `.verona/config.local.toml`.
6. Configuration from `VERONA_*` environment variables.
7. Command-line overrides.

Tables merge recursively by key. For other values, including arrays, the value from the higher layer wins. Missing files are skipped. The loader records which layer set each value. Unknown top-level keys produce warnings and remain available to callers. A known section must be a TOML table.

## Built-in sections

<!-- BEGIN generated configuration sections -->

| TOML section | Owning crate | Purpose |
| --- | --- | --- |
| `[roles]` | `verona-roles` | Role definitions and per-role preferences. |
| `[providers]` | `verona-roles` | Provider settings, per-provider role preferences and provider priority. |
| `[permissions]` | `verona-permissions` | Permission rules, modes and approvals. |
| `[checks]` | `verona-core` | Check commands to run after file edits. |

<!-- END generated configuration sections -->

For role definitions, model names and provider priority examples, see the [model roles guide](roles.md).

## Checks after edits

Set a command in your user configuration, personal project configuration, environment, or CLI overrides to run it once after a batch of successful file edits. The command runs in the workspace under the session's shell permissions. Tracked and checkout-local configuration cannot provide this command.

```toml
[checks]
after_edit = "cargo test --quiet"
```

A nonzero exit opens a repair scope with the check output. Later edits rerun the same command. An exit code of zero closes the repair scope and leaves a one-line result in the conversation. Inspect the scope outcome to see the recorded command and result. The command setting supplies standing approval for its repair scope in manual mode. In auto lifecycle mode, the engine records a request for reviewer intervention. With no command configured, edits proceed normally.

## Environment and storage

A double underscore separates nested configuration keys. For example, `VERONA_PROVIDERS__ANTHROPIC__ROLES__MAIN__EFFORT=high` sets `providers.anthropic.roles.main.effort`.

`VERONA_HOME` relocates the configuration, data, state, cache and log roots together. `VERONA_LOG` controls logging. The loader reserves both names. The platform table in the storage module gives the default paths for each root. [Storage layout](../crates/verona-config/src/paths.rs)
