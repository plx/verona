# Platform support

| Environment | Support | CI coverage |
| --- | --- | --- |
| macOS | First tier | The `macos-latest` jobs build all targets, run the workspace tests and run Clippy on the workspace with its default features. |
| Linux | First tier | The `ubuntu-latest` job builds all targets and runs the workspace tests. Linux also runs Clippy, rustdoc, formatting, hooks and the minimum supported Rust check. Clippy and rustdoc also cover the optional cloud transports with every feature, and Clippy covers `verona-syntax` with no features and with each grammar alone, and `verona-script` with no features. |
| Windows with WSL | Run the Linux build inside a WSL distribution. Use the distribution's Rust toolchain and shell. | The Linux job exercises the Unix implementation. WSL host integration has no dedicated runner. |
| Native Windows | Outside the initial support matrix | No job builds or lints Windows-only code, such as `cfg(windows)` and `cfg(not(unix))` items, so review it by hand. The gaps below track the work needed for native support. |

The test matrix runs on pull requests and pushes to the main branch. Contributors can run the same workspace tests locally with `cargo test --workspace --locked`. [CI workflow](../.github/workflows/ci.yml)

## Platform-dependent behavior

- **Shell selection.** On macOS and Linux, the local execution environment uses `SHELL` when it names an existing POSIX-style shell by absolute path. The fallbacks are `/bin/bash` and `/bin/sh`. Both CI jobs exercise shell selection and run commands with arguments, working directories, environment variables and captured output. [Local execution environment](../crates/verona-exec/src/local.rs)
- **Process lifetime.** The Unix process manager starts the command in its own session and signals its process group on timeout or cancellation. The tests cover descendants, cleanup during the grace period, and dropping a running command. A descendant that leaves the process group can outlive it. [Process manager and tests](../crates/verona-exec/src/process.rs)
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
