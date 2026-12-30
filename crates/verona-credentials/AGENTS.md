# Agent notes: verona-credentials

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns key resolution (`CredentialResolver`), the credential variable
  names (`DEFAULT_ENV_VARS`), the credential store and keychain, OAuth
  grants, and `SecretEnvironment`. Other crates get keys from it.
- Depends only on `verona-config`, `verona-process`, `verona-provider` (for
  `BlockingHttpClient`) and `verona-types`, and `verona-exec` depends on it,
  so it cannot call `verona-exec`. Run child processes with
  `verona_process::run`, as `run_helper`
  (`crates/verona-credentials/src/resolve.rs`) does.
- The home directory is `verona-config`'s: `CredentialResolver::new` gets
  it from `verona_config::paths::home_dir`, and `with_env` takes it as an
  argument. `expand_home` uses that home, never `HOME`.
- Pass original and trimmed credentials to the host as `&Secret` in
  `SecretEnvironment::visit_values`. Leave matching to
  `verona_types::secret::Scrubber`.

## Rules

- Remove `verona_types::LOG_PRIVATE_ENV_VAR` in `SecretEnvironment::scrub`
  after child overrides. Keep its value out of credential lookups and
  `SecretEnvironment::visit_values`.
- Keep tokens in `Secret` until vault I/O or the OAuth client's transport
  boundary. Errors and `KeySource` name where a key came from, never the
  key or a keyring payload.
- Every public operation can block: async callers use `spawn_blocking`.
  `OAuthAccount::access_token` refreshes on a scoped thread, so a call on
  a runtime worker blocks that worker instead of panicking.
- Stored names (keychain service, `backend` markers, `key.<hex>`, vault
  names, the OAuth `Record` JSON) never change, or stored keys are lost.
- Use `HttpEndpoint<OAuthUrl>` in `crates/verona-credentials/src/oauth.rs`.
  Write `as_str()` into `Record.token_url`. Keep the issuer spelling in
  `Target` (`crates/verona-credentials/src/oauth/mcp.rs`) exact.
- A keyring error keeps its kind, `KeychainFailure`, and loses its payload.
  Only a missing Secret Service picks the file backend.
- Test helpers (`CredentialStore::simulated`, the memory keychain) stay
  behind `cfg(any(test, feature = "test-support"))`.
- Read the time from the account's `Clock` (`OAuthAccount::with_clock`,
  `TokenStore::with_clock`), never from `SystemTime`.

## Types

- Use `verona_types::secret::Secret` for keys and tokens. Providers are
  registration keys, `verona_types::ProviderId`. Credential names are
  `CredentialName`
  (`crates/verona-credentials/src/keychain.rs`), and variable names
  `verona_types::EnvVarName`.

## Tests

- Unit tests sit in `src/`, with `wiremock` OAuth servers; there is no
  `tests/` directory.
- `bazel test //crates/verona-credentials/...`
- `bazel build --config=lint //crates/verona-credentials/...`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).
