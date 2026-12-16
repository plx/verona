# Review notes: verona-credentials

Apply the [root checklist](../../REVIEW.md) first. These items are specific
to `verona-credentials`.

- Errors and `KeySource` name where a key came from, never the key. A
  keyring error drops its payload, which can hold the secret
  (`BadEncoding`), and keeps its kind. Today every keyring error except "no
  entry" becomes `StoreError::Keychain` (`src/keychain/native.rs`)
  ({{KEY:error-collapse}}). ([GLOSSARY.md](../../GLOSSARY.md#secrets))
- The resolution order in the module docs of `src/resolve.rs` holds. A
  blank value counts as absent, and a configured source that fails stops
  the chain with an error instead of falling through. A new source adds a
  `KeySource` variant.
- A key stays in `ApiKey` from where it enters until a request header or a
  child's environment. A copy made while trimming is zeroed (`non_blank`).
  Today the OAuth `Record` holds its tokens as `String`, zeroed only in its
  `Drop`, and callers copy keys into the provider `Secret`
  ({{KEY:secrets}}).
- Stored names stay byte-identical, or every stored credential is lost:
  the keychain service `org.verona.credentials.<BLAKE3 of the canonical
  directory>` (`Directory::open`), the `backend` markers `keychain-v1` and
  `linux-files-v1`, the file name `key.<hex>`, the native vault names
  `oauth`, `mcp-grants` and `mcp-clients`, and the OAuth `Record` JSON.
- The backend recorded at the first `add` never changes, and a locked
  keychain is an error, not a reason to use files. Today `add` writes
  `linux-files-v1` when the Secret Service probe fails for any reason
  ({{KEY:error-collapse}}).
- The file backend opens with `NOFOLLOW` and refuses a directory or file
  that another user owns or that has group or other mode bits, and a file
  with more than one link (`Directory::open`, `validate_file` in
  `src/keychain/files.rs`).
- Every public operation can block: `resolve` reads files and runs
  helpers, the store calls the keychain and takes file locks, and OAuth
  uses reqwest's blocking client, which panics if built on a runtime
  worker. Async callers use `spawn_blocking`, as
  `crates/verona-core/src/loop.rs` and `crates/verona-mcp/src/authorization.rs`
  do. Today `OAuthAccount::access_token` refreshes on a scoped thread, so
  on a worker it stalls instead of panicking.
- OAuth endpoints pass `http::endpoint`: HTTPS, or HTTP to a loopback
  address only, with no user info or fragment. Requests follow no
  redirects, time out after 20 s and read at most 1 MiB, and errors copy no
  response text ({{KEY:http-clients}} moves the client onto the shared
  policy). A helper runs without a shell, in its own process group, and is
  killed as a group at its timeout ({{KEY:process-primitive}}).
- Test-only API, such as `CredentialStore::simulated` and the in-memory
  keychain, stays behind `cfg(any(test, feature = "test-support"))`.
  {{KEY:dead-api}} applies the same pattern to `verona-decision`.
