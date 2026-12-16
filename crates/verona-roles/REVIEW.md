# Review notes: verona-roles

Apply the [root checklist](../../REVIEW.md) first. These items cover role
definitions, provider preferences and the resolver.

- `Resolver::resolve` (`src/resolve.rs`) stays a pure function: provider
  availability and model facts arrive only through `ProviderAvailability`
  and `ModelCatalog`, with no clock, environment, file or network read, so
  the same inputs give the same `Resolution` and `Trace`.
- Resolution never degrades silently: a session override that cannot
  serve its role is an error, the requirements of every role down the
  fallback chain apply, and a model the catalog does not know serves only
  a role with no requirements.
- A change to `defaults/roles.toml` updates the built-in roles table in
  [docs/roles.md](../../docs/roles.md#built-in-roles). Every model it names
  stays in the bundled catalog, not deprecated and fit for its role (tests
  in `src/defaults.rs`).
- A configuration error names the key and the file and line that set it,
  and a reference that is only suspicious is a `RolesWarning`
  (`src/config.rs`). Today `RolesConfigError::source` returns that
  location and hides `Error::source` on the concrete type
  ({{KEY:lint-3}}).
- `Effort` (`src/prefs.rs`) keeps the seven levels, in order, of
  `ReasoningEffort` (`crates/verona-provider/src/request.rs`) and the
  protocol's `Effort` (`crates/verona-protocol/src/command.rs`). A level
  added to one is added to all three and to the conversions in
  `crates/verona-core/src/roles.rs` and `stream.rs`.
- "Provider" here always means the registration key, `ProviderId`, never
  an adapter id. Today `ProviderId` and `ModelId` in `src/prefs.rs` copy
  the catalog's ({{KEY:shared-ids}}).
  ([GLOSSARY.md](../../GLOSSARY.md#provider))
