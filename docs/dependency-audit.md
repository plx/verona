# Dependency audit

The Linux dependency audit checks the locked workspace with all workspace features, dev dependencies and target-specific dependencies. Install the same tool version used in CI and run the audit from the workspace root.

```sh
cargo install cargo-deny --version '=0.22.3' --locked
just audit
```

The audit fetches RustSec’s advisory database. A vulnerability affecting a resolved version fails the job. Update or replace the affected crate, then rerun the audit. The bans check rejects wildcard versions for registry dependencies and reports duplicate crate versions with their dependency chains. Workspace path dependencies can omit a version. It also rejects `anyhow` in every workspace crate except `verona-cli`, because a library crate returns its own error types. If a third-party dependency starts to use `anyhow`, add that crate to `wrappers` in the configuration. [RustSec](https://rustsec.org/advisories/) · [Audit configuration](../deny.toml)

## License review

A dependency must offer a license expression satisfied by the allowlist or a named exception. For an `OR` expression, one allowed alternative suffices. Each part of an `AND` expression must be covered. Code copied or ported into Verona still follows the attribution rules in the working agreement. [License configuration](https://embarkstudios.github.io/cargo-deny/checks/licenses/cfg.html) · [Working agreement](../AGENTS.md)

| Dependency or group | What to review |
| --- | --- |
| `ar_archive_writer` | Uses Apache-2.0 with LLVM-exception. The exception in the audit applies only to this crate. [LLVM exception](https://spdx.org/licenses/LLVM-exception.html) |
| `doctest-file` 1.1.1 and `recvmsg` 1.0.0 | These dependencies of `interprocess` use the BSD Zero Clause License. The exceptions cover the locked versions. [BSD Zero Clause License](https://spdx.org/licenses/0BSD.html) |
| `notify` 9.0.0 | The native filesystem watcher uses CC0-1.0. The exception covers this exact package version. [CC0](https://spdx.org/licenses/CC0-1.0.html) |
| `webpki-root-certs` | Contains trust-anchor data under CDLA-Permissive-2.0. Its audit exception applies only to this package. [Data license](https://spdx.org/licenses/CDLA-Permissive-2.0.html) |
| `xxhash-rust` 0.8.21 | The watcher depends on this implementation under the Boost Software License. The exception covers this exact package version. [Boost Software License](https://www.boost.org/LICENSE_1_0.txt) |
| ICU data, `unicode-ident` and related crates | Unicode-3.0 covers Unicode data and software. Some crates combine it with additional licenses. [Unicode license](https://spdx.org/licenses/Unicode-3.0.html) |
| `aws-lc-sys`, `ring` and `encoding_rs` | The package metadata lists multiple required licenses. Check the package notices for the native or generated material when preparing a distribution. |
| `winx` 0.36.5 | The Windows dependency of `cap-primitives` via `monty-fs` carries Apache-2.0 with the LLVM exception. The exception covers this locked version only. [LLVM exception](https://spdx.org/licenses/LLVM-exception.html) |
| Monty 1.7.0 | Verona links the MIT-licensed pool, protocol and type crates. The [separate worker wheel](https://pypi.org/project/pydantic-monty-runtime/1.7.0/) supplies its own notices for MIT, [Python-2.0.1](https://spdx.org/licenses/Python-2.0.1.html) and Apache-2.0, including the changes to bundled CPython modules. Keep the full wheel notices with any redistributed worker. Bazel downloads it for Verona's tests. [Project license decision](https://github.com/plx/verona/issues/121) |

The [isolated shell worker](../crates/verona-sandbox/nono/Cargo.toml)
links [nono 0.83.0](https://docs.rs/nono/0.83.0/nono/) and has its own
lockfile. Its build-time schema generator uses `version-ranges` 0.1.3.
The [MPL-2.0 exception](../crates/verona-sandbox/nono/deny.exceptions.toml)
covers that exact version only in this workspace. The worker is installed
separately and is absent from the Verona CLI packages. `just audit` checks
its lockfile too, and that of the
[ACP conformance client](../crates/verona-acp/tests/sdk-client/Cargo.toml).

Run `cargo deny --locked list` to inspect the current inventory. Keep each new license exception scoped to the package that needs it.

## Tools fetched from npm

Bazel downloads two pinned tools from the npm registry. [`MODULE.bazel`](../MODULE.bazel) names each version and checksum. They are not in the Cargo dependency graph, so cargo-deny does not check them. A version bump checks the license again.

| Tool | Where it runs | License |
| --- | --- | --- |
| [`typescript` 6.0.3](https://www.npmjs.com/package/typescript/v/6.0.3) | `//crates/verona-protocol:typescript_test` type-checks a client against the generated protocol bindings. | Apache-2.0 |
| [`jscpd` 5.4.3](https://www.npmjs.com/package/jscpd/v/5.4.3) | CI and `just dupes` look for new copies of code across crates. Bazel downloads only the prebuilt binary, from a per-platform package of the same version, such as `jscpd-linux-x64-gnu`. | MIT, as is every per-platform binary package |
