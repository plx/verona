//! Private, single-use staging for a frozen executable (#1591).

use std::fmt;
use std::fs::{self, Metadata, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tempfile::TempDir;
use tokio::sync::{Semaphore, SemaphorePermit};
use verona_types::ByteSize;

use crate::process::PipeError;

// Bound disk use across sessions even when an embedding host supplies a
// program directly, independently of any limit at package capture.
const STAGE_LIMIT: ByteSize = ByteSize::from_mib(8);
static SLOTS: Semaphore = Semaphore::const_new(4);

/// An isolated copy of one captured helper and an empty working directory.
/// The sandbox binds both identities before taking control.
pub struct StagedHelper {
    directory: TempDir,
    program: PathBuf,
    file: Metadata,
    cwd: PathBuf,
    working: Metadata,
    // Drop last. Even an aborted call owns its slot while removing files.
    _permit: SemaphorePermit<'static>,
}

impl fmt::Debug for StagedHelper {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("StagedHelper(..)")
    }
}

impl StagedHelper {
    /// Install the host's captured bytes outside a canonical workspace.
    /// No input from the model chooses a path or a filename.
    ///
    /// # Errors
    ///
    /// Refuse an empty program or one over 8 MiB, placement in the
    /// workspace, unavailable capacity or a failed filesystem operation.
    pub async fn prepare(workspace: &Path, bytes: Arc<[u8]>) -> Result<Self, PipeError> {
        if !workspace.is_absolute()
            || bytes.is_empty()
            || ByteSize::from_len(bytes.len()) > STAGE_LIMIT
        {
            return Err(PipeError::Refused);
        }
        let workspace = workspace.to_owned();
        let permit = SLOTS.try_acquire().map_err(|_busy| PipeError::Refused)?;
        tokio::task::spawn_blocking(move || Self::stage(&workspace, &bytes, permit))
            .await
            // The panic payload and filesystem error can include private paths.
            .map_err(|_stopped| PipeError::Setup(io::ErrorKind::Other))?
            .map_err(|error| PipeError::Setup(error.kind()))
    }

    fn stage(workspace: &Path, bytes: &[u8], permit: SemaphorePermit<'static>) -> io::Result<Self> {
        let directory = tempfile::Builder::new()
            .prefix("verona-helper-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir()?;
        let root = directory.path().canonicalize()?;
        if root.starts_with(workspace) || workspace.starts_with(&root) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let program = root.join("program");
        let file = {
            let mut file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o500)
                .open(&program)?;
            file.write_all(bytes)?;
            file.metadata()?
        };
        let cwd = root.join("work");
        fs::create_dir(&cwd)?;
        let working = fs::metadata(&cwd)?;
        Ok(Self {
            directory,
            program,
            file,
            cwd,
            working,
            _permit: permit,
        })
    }

    /// The absolute program and identity recorded through the creating handle.
    #[must_use]
    pub fn executable(&self) -> (&Path, &Metadata) {
        (&self.program, &self.file)
    }

    /// The empty directory and its identity.
    #[must_use]
    pub fn working_directory(&self) -> (&Path, &Metadata) {
        (&self.cwd, &self.working)
    }

    /// Remove private files after the process tree has been reaped.
    /// Dropping the owner is also a cleanup backstop.
    ///
    /// # Errors
    ///
    /// Report a failure to remove the staged files, without a path.
    pub async fn close(self) -> Result<(), PipeError> {
        // Keep the permit inside the cleanup task if its caller is dropped.
        tokio::task::spawn_blocking(move || self.remove())
            .await
            // The panic payload and filesystem error can include private paths.
            .map_err(|_stopped| PipeError::Cleanup(io::ErrorKind::Other))?
            .map_err(|error| PipeError::Cleanup(error.kind()))
    }

    fn remove(self) -> io::Result<()> {
        self.directory.close()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn staging_caps_bytes_and_calls_until_cleanup() {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap();
        let oversized = vec![0; STAGE_LIMIT.to_usize().unwrap() + 1];
        assert!(matches!(
            StagedHelper::prepare(&root, oversized.into()).await,
            Err(PipeError::Refused)
        ));
        let bytes: Arc<[u8]> = Arc::from(b"fixed".as_slice());
        let prepare = || StagedHelper::prepare(&root, Arc::clone(&bytes));
        let mut stages = Vec::new();
        for _ in 0..4 {
            stages.push(prepare().await.unwrap());
        }
        assert!(matches!(prepare().await, Err(PipeError::Refused)));
        let first = stages.pop().unwrap();
        let program = first.executable().0.to_owned();
        assert_eq!(fs::read(&program).unwrap(), b"fixed");
        first.close().await.unwrap();
        assert!(!program.try_exists().unwrap());
        prepare().await.unwrap().close().await.unwrap();
        for stage in stages {
            stage.close().await.unwrap();
        }
    }
}
