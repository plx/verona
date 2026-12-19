# Agent notes: verona-credentials

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns key resolution (`CredentialResolver`), the credential variable
  names (`DEFAULT_ENV_VARS`), the credential store and keychain, OAuth
  grants, and `SecretEnvironment`. Other crates get keys from it.
- Depends only on `verona-config`, `verona-process` and `verona-types`,
  and `verona-exec` depends on it, so it cannot call `verona-exec`. Run
  child processes with `verona_process::run`, as `run_helper`
  (`crates/verona-credentials/src/resolve.rs`) does.
- The home directory is `verona-config`'s: `CredentialResolver::new` gets
  it from `verona_config::paths::home_dir`, and `with_env` takes it as an
  argument. `expand_home` uses that home, never `HOME`.
- One secret scrubber. Today `Redactor` and `redact`
  (`crates/verona-credentials/src/secret.rs`) have no caller, and
  production scrubs with `verona-telemetry`'s `SecretList` (#755).

## Rules

- Never format a secret or copy it into a `String`. Errors and `KeySource`
  name where a key came from, never the key or a keyring payload. Today
  the OAuth `Record` holds tokens as `String`, and callers copy keys into
  the provider `Secret` (#755).
- Every public operation can block: async callers use `spawn_blocking`.
  `OAuthAccount::access_token` refreshes on a scoped thread, so a call on
  a runtime worker blocks that worker instead of panicking.
- Stored names (keychain service, `backend` markers, `key.<hex>`, vault
  names, the OAuth `Record` JSON) never change, or stored keys are lost.
- Use `HttpEndpoint<OAuthUrl>` in `crates/verona-credentials/src/oauth.rs`.
  Write `as_str()` into `Record.token_url`. Keep the issuer spelling in
  `Target` (`crates/verona-credentials/src/oauth/mcp.rs`) exact.
- A keyring error keeps its kind. Today every kind but "no entry" becomes
  `StoreError::Keychain`, and a failed probe picks the file backend (#791).
- Test helpers (`CredentialStore::simulated`, the memory keychain) stay
  behind `cfg(any(test, feature = "test-support"))`.
- Read the time from the account's `Clock` (`OAuthAccount::with_clock`,
  `TokenStore::with_clock`), never from `SystemTime`.

## Types

- Secrets are `ApiKey` until #755. Providers are registration keys,
  `verona_types::ProviderId`. Credential names are `CredentialName`
  (`crates/verona-credentials/src/keychain.rs`), and variable names
  `String` until #769.

## Tests

- Unit tests sit in `src/`, with `wiremock` OAuth servers; there is no
  `tests/` directory.
- `cargo test -p verona-credentials`
- `cargo clippy -p verona-credentials --all-targets -- -D warnings`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).
