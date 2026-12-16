# Agent notes: verona-roles

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns role definitions (`RoleDef`, `crates/verona-roles/src/role.rs`), the
  built-in roles (`crates/verona-roles/defaults/roles.toml`), preferences
  (`crates/verona-roles/src/prefs.rs`), `load_roles` and the resolver
  (`Resolver::resolve`, `crates/verona-roles/src/resolve.rs`).
- Model facts and provider availability reach the resolver only through
  `ModelCatalog` and `ProviderAvailability`, which the host implements.

## Rules

- `Resolver::resolve` stays pure: no clock, environment, file or network
  read, so the same input gives the same `Resolution` and `Trace`.
- Resolution never degrades silently: an override that cannot serve its
  role is an error, every role down the fallback chain adds its
  requirements, and an unknown model serves only a role without any.
- A change to the built-in roles updates the table in
  [docs/roles.md](../../docs/roles.md#built-in-roles); each model they name
  stays in the bundled catalog, current and fit for its role.
- `Effort` has the same seven levels as `ReasoningEffort` and the protocol's
  `Effort`. Today they are three enums that `verona-core` converts by hand,
  so a new level goes into all three (#777).
- A configuration error names the key and its file and line. Today
  `RolesConfigError::source` hides `Error::source` on the concrete type
  (#723).

## Types

- "Provider" here is the registration key, `ProviderId`, never an adapter
  id. Use `verona_types::{ProviderId, ModelId, RoleId}`, not the deprecated
  aliases in `prefs` and `role` (#759). `RoleKind` twins the catalog's
  `ModelKind` (#777).

## Tests

- `cargo test -p verona-roles`; `crates/verona-roles/tests/config.rs`
  loads layered configuration, and the tests in
  `crates/verona-roles/src/defaults.rs` check the built-ins against the
  bundled catalog.
- `cargo clippy -p verona-roles --all-targets -- -D warnings`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).
