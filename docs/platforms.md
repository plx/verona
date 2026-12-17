# Platform support

| Environment | Support | CI coverage |
| --- | --- | --- |
| macOS | First tier | The `macos-latest` job builds all targets and runs the workspace tests. |
| Linux | First tier | The `ubuntu-latest` job builds all targets and runs the workspace tests. Linux also runs Clippy, rustdoc, formatting, hooks, the minimum supported Rust check, the `compile_fail` error code check on a pinned nightly, and on pull requests and merge-queue groups the duplicate-code check. |
| Windows with WSL | Run the Linux build inside a WSL distribution. Use the distribution's Rust toolchain and shell. | The Linux job exercises the Unix implementation. WSL host integration has no dedicated runner. |
| Native Windows | Outside the initial support matrix | The gaps below track the work needed for native support. |

The test matrix runs on pull requests, merge-queue groups and pushes to the main branch. Contributors can run the same workspace tests locally with `cargo test --workspace --locked`. [CI workflow](../.github/workflows/ci.yml)

## Platform-dependent behavior

- **Shell selection.** On macOS and Linux, the local execution environment uses `SHELL` when it names an existing POSIX-style shell by absolute path. The fallbacks are `/bin/bash` and `/bin/sh`. Both CI jobs exercise shell selection and run commands with arguments, working directories, environment variables and captured output. [Local execution environment](../crates/verona-exec/src/local.rs)
- **Process lifetime.** The Unix process manager starts each command in its own session, which detaches it from the terminal, and signals its process group on timeout or cancellation. The language-server installer runs through it, so an installation that times out stops together with everything it started. MCP stdio servers and language servers instead lead a new process group in Verona's session. Verona kills the group when it stops, replaces or drops a server, including after the server has exited on its own. Starting a session needs a `pre_exec` hook, which makes the Rust standard library start the process with `fork`, and on macOS a forked child can abort before it starts the program ([#676](https://github.com/plx/verona/issues/676)). A process group keeps the `posix_spawn` path. Because the servers stay attached to Verona's terminal, pressing Ctrl-C does not signal them directly. Verona stops them when it shuts down. Credential helpers and the Monty worker's version check also run as a new process group, and Verona kills the group when the command exits or its deadline passes: the helper's timeout, or 10 seconds for the version check. Background processes a helper leaves behind are killed even when it succeeds. Git for file checkpoints and session worktrees runs the same way, without a timeout. It cannot use a session: on macOS Verona starts Git through `/usr/bin/env` so that the standard library keeps `posix_spawn` instead of `fork`, and a process group keeps that path. The tests cover descendants, cleanup during the grace period, dropping a running command, a credential helper's grandchild, and stopping a server or installer that has started a background process. A descendant that leaves the process group can outlive it. If it keeps the output of a credential helper, the version check or Git open, Verona reads it for at most 500 ms after the command ends, then closes the pipe, so its later writes fail. [Process trees](../crates/verona-process/src/lib.rs) · [Process manager and tests](../crates/verona-exec/src/process.rs) · [MCP stdio servers](../crates/verona-mcp/src/connection.rs) · [Language servers and installer](../crates/verona-lsp/src/manager.rs) · [Credential helpers](../crates/verona-credentials/src/resolve.rs) · [Checkpoint Git](../crates/verona-checkpoint/src/git.rs)
- **Paths.** The file tools resolve paths under the configured workspace roots. Tests cover a root reached through a symlink, writes through links, refused escapes and preservation of Unix file permissions. Protected path globs default to case-insensitive matching on macOS and case-sensitive matching on Linux. Configuration and state follow the macOS Library directories or Linux XDG directories. Set `VERONA_HOME` to choose an explicit root. [Local file operations](../crates/verona-exec/src/local.rs) · [Path policy](../crates/verona-permissions/src/paths.rs) · [Storage layout](../crates/verona-config/src/paths.rs)
- **Terminal I/O.** The headless process runner captures standard output and error through pipes. Standard input is either closed to input or supplied as bytes. Tests on both first-tier platforms check the child sees non-terminal descriptors. Interactive PTYs and terminal rendering are tracked separately. [Process I/O](../crates/verona-exec/src/process.rs) · [PTY roadmap](https://github.com/plx/verona/issues/228)

## Native Windows gaps

Native promotion needs a Windows CI job that builds the workspace and exercises the following behavior on the host.

| Area | What needs native coverage |
| --- | --- |
| Command execution | Shell selection from `COMSPEC`, argument quoting, exit status and stdout/stderr capture. |
| Process cleanup | Job-object inheritance, descendant cleanup, timeout, cancellation and dropping a running command. |
| File and storage paths | Drive and UNC roots, case handling, links and junctions, atomic replacement and the known-folder storage layout. |
| Interactive terminals | Windows console and pseudoterminal behavior when PTY support lands. |
