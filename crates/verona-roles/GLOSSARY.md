# Glossary: verona-roles

Shared terms, including role name, provider registration key and model id, and
the Types table are in the [root glossary](../../GLOSSARY.md).

In this crate "provider" always means the registration key, `ProviderId`.

## Terms

- **Role definition**: `RoleDef` (`crates/verona-roles/src/role.rs`): a
  description, a kind, requirements, an optional fallback and default params.
  The built-in roles (`main`, `child`, `compaction`, `utility`, `summarizer`,
  `title` and `classifier`) are data in
  `crates/verona-roles/defaults/roles.toml`, loaded as the lowest
  configuration layer (`crates/verona-roles/src/defaults.rs`). `main` is only
  a convention.
- **Role kind**: the kind of model a role needs, `RoleDef.kind`
  (`crates/verona-roles/src/role.rs`), `llm` or `decision`. Its type is the
  catalog's `ModelKind` (`crates/verona-catalog/src/model.rs`), so the
  resolver compares a role's kind with a model's directly.
- **Requirements**: `RoleRequirements` (`crates/verona-roles/src/role.rs`):
  tools, vision, reasoning and a minimum context window. A model must meet the
  union of the requirements of every role on the way down the fallback chain.
  A model the catalog does not know can serve only a role with no
  requirements.
- **Fallback chain**: the roles reached through `RoleDef.fallback`. The
  resolver moves to the fallback only when every provider for a role is
  skipped; meeting a role twice is a cycle error. A higher layer can redirect
  a fallback but not remove it.
- **Preference**: `RolePreference` (`crates/verona-roles/src/prefs.rs`), one
  provider's model, effort and params for one role. `ProviderPreferences`
  holds them by role, with a `default` for roles it does not list;
  `PreferenceSource` records which applied.
- **Data policy**: `DataPolicy` (`crates/verona-roles/src/prefs.rs`), what a
  provider may do with the data of the user's organization, configured at
  `[providers.<name>.data_policy]`. Its one property is `RetentionPolicy`,
  `standard` or `zero`, with the models that the organization may use without
  retention. A preference's `policy_substitute` is the model used instead of
  one that the policy rules out. It is not a permission policy.
- **Provider priority**: `ProviderPriority`
  (`crates/verona-roles/src/prefs.rs`), the order in which providers are
  tried, `global` or per role. It is configured at `[providers.priority]`, so
  `priority` (`PRIORITY_KEY`, `crates/verona-roles/src/defaults.rs`) cannot
  name a provider. Only listed providers are tried.
- **Session override**: `SessionOverride`
  (`crates/verona-roles/src/prefs.rs`), a runtime pin of a role to a provider
  and model. A pin that cannot serve the role is an error, never a silent
  fallback.
- **Params and settings**: `Params` (`crates/verona-roles/src/prefs.rs`) maps
  parameter names to `ParamValue`s. Layers replace values key by key, a table
  value whole: the chain's role defaults, then the preference, then the
  session override. `Settings` is the effort and merged params handed to the
  adapter; `model_config` (`crates/verona-core/src/roles.rs`) writes params it
  does not recognize into the extras under the key the adapter's wire dialect
  reads (`WireDialect::extras_key`).
- **Effort**: `ReasoningEffort` (`crates/verona-types/src/effort.rs`), the
  same type a canonical request carries, so `verona-core` passes a resolved
  effort on unchanged. The protocol's `Effort`
  (`crates/verona-protocol/src/command.rs`) is the client's mirror and
  converts with `From`.
- **Resolution**: `Resolution` (`crates/verona-roles/src/resolve.rs`), the
  provider, model and settings `Resolver::resolve` chose, with a `Trace` of
  every step and `SkipReason`. `served_by` names the role whose preference was
  used, which differs from `role` after a fallback.
- **Availability and model info**: `ProviderAvailability` and `ModelCatalog`
  (`crates/verona-roles/src/resolve.rs`) are what the resolver asks a host.
  `ModelInfo` there is the resolver's view of a model, not the catalog's
  `Model`. `ModelCatalog::model_id` turns an alias into the model's id, which is
  what a `Resolution` has.
