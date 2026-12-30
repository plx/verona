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
- A data policy rules out a model before the model is chosen, for a
  preference, its `policy_substitute` and a session override alike. A
  checkout's value may only be stricter (`check_data_policies`,
  `src/config.rs`), an unknown value is an error, and a model without a record
  is never allowed silently. The skip reason names the setting.
  `anthropic_alone_serves_every_role_with_zero_data_retention`
  (`src/defaults.rs`) keeps the built-in preferences usable. (#1258)
- A `Resolution` has the id that `ModelCatalog::model_id` gives for the name in
  a preference or an override, and every check is about that id. An alias of
  the catalog therefore never reaches a provider, avoids a data policy or
  approves a model in `zero_retention_models`. (#1391)
- A change to `defaults/roles.toml` updates the built-in roles table in
  [docs/roles.md](../../docs/roles.md#built-in-roles). Every model it names
  stays in the bundled catalog, not deprecated and fit for its role (tests
  in `src/defaults.rs`).
- A configuration error names the key and the file and line that set it, and a
  reference that is only suspicious is a `RolesWarning` (`src/config.rs`).
  `RolesConfigError::location` returns that location, and `Error::source`
  stays the underlying error. Errors show a name through `Escaped::line`, so
  that a line break in it cannot add a line (#1262).
- A role's or preference's `params` can hold a token. Errors and warnings take
  their source through `locate` (`src/config.rs`), which drops the text of a
  `-c` argument. `UnknownFallback` also leaves out the name it rejects,
  because an argument that is not valid TOML is one string, `params`
  included. `ParamValue` (`src/prefs.rs`) leaves the value out of `Debug` for
  every type that holds `Params`. (#1267)
- Effort is `verona_types::ReasoningEffort`, and a role's kind is
  `verona_catalog::model::ModelKind`: no copy here.
- "Provider" here always means the registration key, `ProviderId`, never an
  adapter id. ([GLOSSARY.md](../../GLOSSARY.md#provider))
