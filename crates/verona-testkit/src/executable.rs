//! Writing a program that a test then runs (#1196).
//!
//! A test must not write such a file itself, for example with
//! [`std::fs::write`]. Tests in one process run on several threads. While one
//! thread has the file open for writing, another can fork a child, and that
//! child holds a copy of the descriptor until it calls `exec`. Closing the file
//! in the test does not close the copy. Linux refuses to run a file that any
//! process has open for writing, so the test then fails with `ETXTBSY`, "Text
//! file busy".
//!
//! [`write_executable`] has a child process write the file, so no descriptor
//! open for writing ever exists in the test process for a fork to copy.

use std::{
    fs, io,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Stdio},
};

/// Write `source`, a script with its `#!` line, to `path` and let only its
/// owner read, write and run it. An existing file is replaced.
///
/// The file can be run as soon as this returns, whatever other threads fork.
///
/// # Errors
///
/// If `/bin/sh` cannot be started or cannot write the file, or if the file's
/// mode cannot be set.
#[expect(
    clippy::disallowed_methods,
    reason = "the shell writes one file and exits without starting another process, so there is no process tree for verona_process::run to end"
)]
pub fn write_executable(path: &Path, source: &str) -> io::Result<()> {
    // The source is an argument and not standard input: a pipe's write end
    // could itself be copied by a fork and keep the shell waiting for the end
    // of its input.
    let status = Command::new("/bin/sh")
        .args(["-c", r#"printf %s "$2" > "$1""#, "write_executable"])
        .arg(path)
        .arg(source)
        .stdin(Stdio::null())
        .status()?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "the shell that writes the file failed: {status}"
        )));
    }
    // This changes the mode by path and opens nothing.
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}
