# Review notes: verona-credentials

Apply the [root checklist](../../REVIEW.md) first. These items are specific
to `verona-credentials`.

- Errors and `KeySource` name where a key came from, never the key. A keyring
  error drops its payload, which can hold the secret (`BadEncoding`), and keeps
  its kind in `KeychainFailure`. `failure_kind` (`src/keychain/native.rs`) maps each
  variant, and an update of `keyring-core` can add one.
  ([GLOSSARY.md](../../GLOSSARY.md#secrets))
- `CredentialError::without_paths` gives what a client of `verona serve` reads
  (#1440). A new variant or `KeySource` there shows no path, and no text of a
  system's error.
- The resolution order in the module docs of `src/resolve.rs` holds. A
  blank value counts as absent, and a configured source that fails stops
  the chain with an error instead of falling through. A new source adds a
  `KeySource` variant.
- A key stays in `verona_types::secret::Secret` until a request header or a
  child's environment. `non_blank` wraps an exact copy of what a source gave
  and zeroes the original: wrapping the original could shrink its buffer and
  leave the old bytes unwiped. The OAuth `Record` holds both tokens in
  `Secret`. Only its field serializers expose them to the vault. The OAuth
  client takes an owned string at refresh.
- Stored names stay byte-identical, or every stored credential is lost:
  the keychain service `org.verona.credentials.<BLAKE3 of the canonical
  directory>` (`Directory::open`), the `backend` markers `keychain-v1` and
  `linux-files-v1`, the file name `key.<hex>`, the native vault names
  `oauth`, `mcp-grants` and `mcp-clients`, and the OAuth `Record` JSON.
- The backend recorded at the first `add` never changes, and a locked keychain
  is an error, not a reason to use files. `add` writes `linux-files-v1` only on
  a headless Linux host where nothing listens on the session bus or no program
  provides the Secret Service. Any other failure of the probe is an error.
  `lacks_secret_service` (`src/keychain/native/linux.rs`) downcasts the errors
  of `secret-service` and `zbus`, so both stay at the versions that
  `zbus-secret-service-keyring-store` uses. Keep the Secret Service password
  content type `application/octet-stream`, as in the original store.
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
- OAuth endpoints use `HttpEndpoint<OAuthUrl>`. Require HTTPS off loopback,
  permit a query and reject user info and fragments. Requests go through
  `BlockingHttpClient`'s shared policy, follow no redirects, time out after
  20 s and read at most 1 MiB, and errors copy no response text. The HTTP
  client's error can hold a URL, so `TransportFailure` keeps only its kind. A
  helper runs without a shell through `verona_process::run`, in its own process
  group, and the group is killed when the helper exits or its timeout passes.
- Test-only API, such as `CredentialStore::simulated` and the in-memory
  keychain, stays behind `cfg(any(test, feature = "test-support"))`.
