# Glossary: verona-credentials

Shared terms, including [secrets](../../GLOSSARY.md#secrets) and the
provider [registration key](../../GLOSSARY.md#provider), and the Types table
are in the [root glossary](../../GLOSSARY.md).

## Terms

- **Resolution chain**: `CredentialResolver`
  (`crates/verona-credentials/src/resolve.rs`) looks for a provider's key in
  an override, environment variables, a key file, a helper, the credential
  store, then an OAuth account, and takes the first non-blank value. A
  configured source that fails stops the chain. The provider is its
  registration key, passed as `&str`.
- **Key source**: `KeySource`, where a key came from, never the key.
  `ResolvedKey` pairs it with the `ApiKey`. Errors name sources only.
- **Credentials section**: `CredentialsConfig`, the `[credentials]` table, one
  `ProviderCredentials` (`env`, `file`, `helper`, `helper_timeout_secs`) per
  registration key. `DEFAULT_ENV_VARS` holds the default variable names, such
  as `GEMINI_API_KEY` for `google`. It is a registered section, which the CLI
  reads from host settings with `Config::get_section`.
- **Helper**: a program whose standard output is the key, run without a shell,
  in its own process group through `verona_process::run`, and killed with its
  group when it exits or its timeout passes (`run_helper`).
- **Credential store and backend**: `CredentialStore`
  (`crates/verona-credentials/src/keychain.rs`), host-owned storage under
  `<data>/credentials`. Its `Backend` is chosen at the first add and
  recorded in a `backend` file: the OS keychain, or owner-only files on
  headless Linux without Secret Service.
- **Credential name**: `CredentialName`
  (`crates/verona-credentials/src/keychain.rs`), the name a stored
  credential or OAuth grant is filed under: 1 to 120 ASCII letters, digits,
  `.`, `_` or `-`, starting with a letter or digit. The resolver uses the
  registration key, and skips the store and OAuth steps for a key that is
  not a valid name. MCP grants and registrations use a BLAKE3 hash
  (`CredentialName::from_hash`).
- **Native vault**: a sibling of `credentials` that always uses the OS
  keychain (`CredentialStore::native_vault`): `oauth` for OAuth accounts,
  and `mcp-grants` and `mcp-clients` for MCP servers.
- **OAuth account and grant**: an `OAuthAccount`
  (`crates/verona-credentials/src/oauth.rs`) names one keychain record that
  holds a grant: the tokens plus the client and token endpoint that issued
  them. `access_token` refreshes before expiry, one refresh at a time across
  processes. `OAuthClient` is the host's public client registration. Its
  `HttpEndpoint<OAuthUrl>` writes the normalized URL text into the grant. This
  grant is not a journal grant; see
  [grant](../../GLOSSARY.md#other-words-with-more-than-one-meaning).
- **MCP grant target**: `Target`
  (`crates/verona-credentials/src/oauth/mcp.rs`), an issuer and a canonical
  resource URL. `TokenStore` keeps one grant per target, so server aliases
  for the same resource share it. `ClientMetadata` is the host's client ID
  metadata document.
- **Secret environment**: `SecretEnvironment`, the credential variable
  names removed from child processes; see the
  [verona-exec glossary](../verona-exec/GLOSSARY.md).
- **Redactor**: `Redactor` (`crates/verona-credentials/src/secret.rs`)
  replaces known keys in text with `[REDACTED]`. No code outside that file
  calls it. #755 keeps one scrubber.
