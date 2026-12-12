# Confining a command on macOS and Linux

For [#215](https://github.com/plx/verona/issues/215), try
[nono 0.83.0](https://docs.rs/nono/0.83.0/nono/) in a small, single-use child
of Verona's process manager. It passed on both machines and in the
unprivileged Linux container. It has a published Rust API and needs no second
CLI installation. Keep the policy, child lifetime, cancellation, and user
approval in Verona. A missing backend or a failure to apply the policy must
stop the launch. [The optional shell worker](../../../../docs/user-guide.md#confine-the-local-shell)
uses this route. The comparison remains a separate, manual example.

## What ran

[The supervisor](check.py) creates a new working directory, a sibling directory
containing a readable file, a synthetic home, and a listening IPv4 loopback
socket for each run. It passes no provider keys or user configuration.
[The same executable](src/main.rs) runs directly, under nono, and under
`codex sandbox`. It writes and rereads a file inside the root, reads a file
and tries to create another in the sibling, and connects to the listener.
The supervisor checks the bytes and the actual connection from outside the
child. A timeout, refused connection, startup failure, or missing command fails
the run.

Observed December 12, 2026, with the locked test workspace and
[Codex CLI 0.177.3](https://github.com/openai/codex/releases/tag/rust-v0.177.3).

| Host and wrapper | Root write and read | Sibling read | Sibling write | Loopback TCP |
| --- | --- | --- | --- | --- |
| Both hosts, control | OK | Allowed | Allowed | Connected |
| macOS 27.2.1 arm64, nono | OK | Denied | Denied | Denied |
| macOS 27.2.1 arm64, Codex | OK | Denied | Denied | Denied |
| Debian 12 arm64, nono | OK | Denied | Denied | Denied |
| Debian 12 arm64, Codex | OK | Hidden | Hidden | Denied |

Debian ran as an unprivileged user in an isolated OrbStack machine with
Linux 7.2.12. “Denied” means the OS reported a permission error. “Hidden”
means Linux omitted the sibling directory from the command's filesystem.
We require the directory itself to be absent inside and verify that its input
still exists and its output is absent outside. These are narrow checks of one
workload. They do not establish general isolation, UDP or IPv6 behavior,
domain filtering, or compatibility with developer toolchains.

Two Linux launch failures were informative. The standalone release executable
needed a separate Bubblewrap installation. The packaged CLI included it, but
an unprivileged Docker container could not create the required namespace.
nono passed the same checks there. We kept the container restrictions in
place and used the separate Debian machine for the complete comparison.
Codex also needed read access to its own executable for the Linux launcher.

## Tradeoffs

| Question | nono as a library | Codex sandbox crates via the packaged CLI |
| --- | --- | --- |
| Integration | Pin the pre-1.0 crate. Build an explicit capability set and call `Sandbox::apply_auto` once in the child before `exec`. The parent keeps its own permissions. | Pin the CLI and its resources together. The prototype uses the [permission profile](https://learn.chatgpt.com/docs/permissions) interface to exercise the shipped crates. Directly importing [codex-sandboxing](https://github.com/openai/codex/blob/rust-v0.177.3/codex-rs/sandboxing/Cargo.toml) would couple Verona to the upstream workspace and its protocol types. |
| Platform | Seatbelt on macOS, Landlock with kernel-dependent network support on Linux. Check support and propagate install errors. | Seatbelt on macOS and [Bubblewrap and seccomp on Linux](https://github.com/openai/codex/tree/rust-v0.177.3/codex-rs/linux-sandbox). The CLI also supports Windows. Native Windows and WSL were outside this test. |
| Network | `block_network` covers this fixture. `proxy_only` constrains ports and does not supply the domain policy or proxy server. Validate that only the intended proxy is reachable on each OS before allowing any egress. | The upstream [network proxy](https://github.com/openai/codex/blob/rust-v0.177.3/codex-rs/network-proxy/README.md) already offers HTTP and SOCKS listeners and domain policy. Adapting it would still require connecting decisions to Verona's approval flow. No proxy was enabled here. |
| Maintenance | Maintain the system-read profile, kernel checks, helper packaging and regression suite. Revisit the dependency audit before production adoption. | Maintain versioned launcher and policy translation, Linux resources, and startup diagnostics, or track the upstream workspace directly. Avoid inheriting the user's Codex config. |

The proxy is the strongest reason to revisit this recommendation for
[#239](https://github.com/plx/verona/issues/239). Before enabling network
access, exercise allowed and disallowed hosts through a real proxy and test
that direct connections remain denied. Keep escalation under
[#240](https://github.com/plx/verona/issues/240).

## Reproduce

Use Python 3, Rust, and the native Codex executable on each platform. On Linux
keep the distribution's `bin`, `codex-package.json`, and `codex-resources`
together. The tested Linux layout came from the
[official arm64 package](https://www.npmjs.com/package/@openai/codex/v/0.177.3-linux-arm64).
Run these commands from this directory. Set `CODEX_BIN` to the absolute path
of the native executable, including when a Node launcher is on `PATH`.

```sh
"$CODEX_BIN" --version
cargo build --manifest-path ../../nono/Cargo.toml --example comparison --locked --target-dir target
python3 check.py target/debug/examples/comparison --codex "$CODEX_BIN"
cd ../../nono
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo deny --config ../../../deny.toml --locked check advisories bans licenses
```

The separate workspace keeps nono's `serde_json/preserve_order` out of the
harness. Its schema generator uses
[`version-ranges` 0.1.3](https://crates.io/crates/version-ranges/0.1.3)
through `typify`, `typespace` and `codespace` at build time. Only this
worker workspace grants that exact package a
[license exception](../../nono/deny.exceptions.toml) for
[MPL-2.0](https://www.mozilla.org/en-US/MPL/2.0/FAQ/). No fixture binary
or third-party sources ship with Verona. CI audits this lockfile alongside
the main and ACP workspaces. Running the OS comparison is a manual check
because it requires the external CLI and a suitable host.
