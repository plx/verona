//! Passive local observation collection and offline evaluation export (#550).

use anyhow::{Result, ensure};
use clap::{Args, Subcommand};
use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};
use verona_config::lock::FileLock;

// Compile only the source adapter, keeping the simulation and mock-server
// dependencies of the testkit library out of normal CLI builds.
#[path = "../../verona-testkit/decision-import/mod.rs"]
mod adapter;

#[derive(Debug, Args)]
pub(crate) struct ImportArgs {
    #[command(subcommand)]
    operation: Operation,
}

#[derive(Debug, Subcommand)]
enum Operation {
    /// Read one hook from stdin. Silent and inactive unless file and version are set.
    Capture {
        /// Private local file for redacted observations.
        #[arg(long)]
        file: Option<PathBuf>,
        /// Installed Claude Code version. Supported version is 2.1.331.
        #[arg(long)]
        claude_version: Option<String>,
    },
    /// Write a private evaluation corpus to stdout and coverage counts to stderr.
    Export {
        /// Redacted observations written by capture.
        #[arg(long)]
        file: PathBuf,
        /// Optional typed annotations for authority, retry links and reviewer evidence.
        #[arg(long)]
        notes: Option<PathBuf>,
    },
}

const MIB: u64 = 1024 * 1024;
const FILE_LIMIT: u64 = 16 * MIB;

fn limited(source: impl Read, limit: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    source.take(limit + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= limit,
        "observation input exceeds size limit"
    );
    Ok(bytes)
}

fn collect(path: &Path) -> Result<()> {
    let input = limited(io::stdin().lock(), MIB)?;
    let row = adapter::project(&input)?;
    if let Ok(metadata) = path.symlink_metadata() {
        ensure!(metadata.is_file(), "expected a local observation file");
    }
    let mut options = OpenOptions::new();
    options.create(true).read(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            file.metadata()?.permissions().mode() & 0o777 == 0o600,
            "expected a private file"
        );
    }
    append(file, row.len() as u64, |mut file| file.write_all(&row))
}

#[expect(
    clippy::disallowed_methods,
    reason = "the decision-import command has no async runtime"
)]
fn append(file: File, size: u64, write: impl FnOnce(&File) -> io::Result<()>) -> Result<()> {
    file.lock()?;
    let lock = FileLock::new(file);
    let mut file = lock.file();
    let mut prior = file.metadata()?.len();
    ensure!(prior <= FILE_LIMIT, "observation file full");
    if prior != 0 {
        file.seek(SeekFrom::End(-1))?;
        let mut last = [0];
        file.read_exact(&mut last)?;
        if last[0] != b'\n' {
            file.rewind()?;
            let records = limited(file, FILE_LIMIT)?;
            prior = adapter::committed(&records)?.len() as u64;
            file.set_len(prior)?;
        }
    }
    ensure!(
        prior.saturating_add(size) <= FILE_LIMIT,
        "observation file full"
    );
    // Keep the exclusive lock through rollback. If a process exits before
    // rollback, readers and the next writer recognize the unfinished tail.
    if let Err(error) = write(file) {
        file.set_len(prior)?;
        return Err(error.into());
    }
    Ok(())
}

#[expect(
    clippy::disallowed_methods,
    reason = "the decision-import command has no async runtime"
)]
pub(crate) fn run(args: &ImportArgs, out: &mut impl Write) -> Result<()> {
    match &args.operation {
        Operation::Capture {
            file,
            claude_version,
        } => {
            if let Some(path) = file
                && claude_version.as_deref() == Some(adapter::VERSION)
            {
                #[expect(
                    clippy::let_underscore_must_use,
                    reason = "output or a nonzero exit can affect a host's hook flow"
                )]
                let _ = collect(path);
            }
        }
        Operation::Export { file, notes } => {
            let log = File::open(file)?;
            log.lock_shared()?;
            let records = limited(FileLock::new(log).file(), FILE_LIMIT)?;
            let notes = notes
                .as_ref()
                .map(|p| limited(File::open(p)?, MIB))
                .transpose()?;
            let (corpus, report) = adapter::import(&records, notes.as_deref())?;
            serde_json::to_writer_pretty(&mut *out, &corpus)?;
            writeln!(out)?;
            writeln!(io::stderr().lock(), "{}", serde_json::to_string(&report)?)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs::TryLockError;

    use super::*;

    #[test]
    fn failed_append_rolls_back_while_locked() {
        let mut file = tempfile::tempfile().unwrap();
        let original = b"committed\n";
        file.write_all(original).unwrap();
        let result = append(file.try_clone().unwrap(), 12, |mut file| {
            file.write_all(b"partial")?;
            Err(io::Error::other("synthetic write failure"))
        });
        assert!(result.is_err());
        file.rewind().unwrap();
        assert_eq!(limited(file, MIB).unwrap(), original);
    }

    #[test]
    fn an_inherited_descriptor_cannot_delay_the_next_append() {
        let observations = tempfile::NamedTempFile::new().unwrap();
        let file = observations.reopen().unwrap();
        // Model a launch between fork and exec without depending on its timing.
        let inherited = file.try_clone().unwrap();
        let next = observations.reopen().unwrap();
        append(file, 4, |mut file| {
            assert!(matches!(next.try_lock(), Err(TryLockError::WouldBlock)));
            file.write_all(b"row\n")
        })
        .unwrap();
        next.try_lock().unwrap();
        drop(inherited);
    }
}
