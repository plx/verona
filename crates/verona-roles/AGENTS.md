# Agent notes: verona-roles

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns role definitions (`RoleDef`, `crates/verona-roles/src/role.rs`), the
  built-in roles (`crates/verona-roles/defaults/roles.toml`), preferences
  and data policies (`DataPolicy`, `crates/verona-roles/src/prefs.rs`),
  `load_roles` and the resolver
  (`Resolver::resolve`, `crates/verona-roles/src/resolve.rs`).
- Model facts and provider availability reach the resolver only through
  `ModelCatalog` and `ProviderAvailability`, which the host implements.

## Rules

- `Resolver::resolve` stays pure: no clock, environment, file or network
  read, so the same input gives the same `Resolution` and `Trace`.
- Resolution never degrades silently: an override that cannot serve its
  role is an error, every role down the fallback chain adds its
  requirements, and an unknown model serves only a role without any.
- A data policy only restricts. `load_roles` refuses a project or
  checkout-local value that allows more than the host's layers do. A model
  without a retention record is ruled out, and the reason says so. Give a new
  property a field of `DataPolicy`, a line in `DataPolicy::looser_key` and a
  `SkipReason` that `is_data_policy` covers.
- A change to the built-in roles updates the table in
  [docs/roles.md](../../docs/roles.md#built-in-roles); each model they name
  stays in the bundled catalog, current and fit for its role.
- A configuration error names the key and its file and line, which
  `RolesConfigError::location` returns. Leave the text of a `-c` argument
  and the value of a parameter out of errors, warnings and `Debug`.

## Types

- "Provider" here is the registration key, `ProviderId`, never an adapter
  id. Use `verona_types::{ProviderId, ModelId, RoleId}`.
- Effort is `verona_types::ReasoningEffort` and a role's kind is
  `verona_catalog::model::ModelKind`.

## Tests

- `bazel test //crates/verona-roles/...`;
  `crates/verona-roles/tests/config.rs` loads layered configuration, and
  the tests in
  `crates/verona-roles/src/defaults.rs` check the built-ins against the
  bundled catalog.
- `bazel build --config=lint //crates/verona-roles/...`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).
