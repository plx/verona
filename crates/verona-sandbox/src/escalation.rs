//! A host-selected directory for an explicitly approved shell retry (#240).

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};

use serde::Serialize;
use verona_exec::shell_tool::ConfinedShell;
use verona_model::id::OperationId;
use verona_permissions::approval::{ApprovalDecision, ApprovalOutcome};
use verona_types::PermissionMode;

use crate::{Sandbox, answers};

/// The precise read/write extension described in the approval and journal.
/// Ordinary shell bindings never contain this extension.
#[derive(Debug, Clone, Serialize)]
pub struct WriteGrant {
    root: PathBuf,
    device: u64,
    inode: u64,
    // Keep the original directory alive across the question. Its inode
    // cannot be recycled if someone removes and recreates the directory.
    #[serde(skip)]
    _directory: Arc<fs::File>,
}

impl WriteGrant {
    /// Canonical directory to display before requesting consent.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    #[cfg(unix)]
    fn current(&self) -> bool {
        use std::os::unix::fs::MetadataExt;
        fs::canonicalize(&self.root).is_ok_and(|path| path == self.root)
            && fs::metadata(&self.root)
                .is_ok_and(|m| m.is_dir() && m.dev() == self.device && m.ino() == self.inode)
    }

    #[cfg(not(unix))]
    fn current(&self) -> bool {
        false
    }
}

impl Sandbox {
    #[cfg(unix)]
    pub(super) fn configure_retry(&mut self, path: &Path) -> io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        if !path.is_absolute() {
            return Err(io::Error::other(
                "sandbox.retry_write_root must be absolute",
            ));
        }
        let root = fs::canonicalize(path)?;
        if !root.is_dir()
            || root.to_str().is_none()
            || root.starts_with(&self.root)
            || self.root.starts_with(&root)
            || self.worker.starts_with(&root)
        {
            return Err(io::Error::other(
                "sandbox.retry_write_root must be a separate directory outside the workspace and must not contain the worker",
            ));
        }
        let directory = fs::File::open(&root)?;
        let meta = directory.metadata()?;
        let grant = WriteGrant {
            root,
            device: meta.dev(),
            inode: meta.ino(),
            _directory: Arc::new(directory),
        };
        if !grant.current() {
            return Err(io::Error::other("the sandbox retry directory changed"));
        }
        self.retry = Some(grant);
        Ok(())
    }

    #[cfg(not(unix))]
    pub(super) fn configure_retry(&mut self, _: &Path) -> io::Result<()> {
        Err(io::Error::other("sandbox retry requires macOS or Linux"))
    }

    /// Offer an extension only for the original confined write profile.
    /// No command output or model-supplied path selects the grant.
    #[must_use]
    pub fn write_offer(
        &self,
        original: &ConfinedShell,
        mode: PermissionMode,
    ) -> Option<&WriteGrant> {
        let grant = self.retry.as_ref()?;
        (mode != PermissionMode::Plan
            && original.root == self.root
            && original.egress.is_none()
            && original.shell.args.len() == 4
            && original.shell == self.bind(Arc::clone(&original.environment), mode).shell
            && grant.current())
        .then_some(grant)
    }

    /// Build a single replacement binding after a live client approves
    /// this exact retry. Headless or timeout defaults have no authority.
    #[must_use]
    pub fn approved_retry(
        &self,
        original: &ConfinedShell,
        mode: PermissionMode,
        id: OperationId,
        answer: &ApprovalOutcome,
    ) -> Option<ConfinedShell> {
        if !answers(answer, id)
            || answer.source.is_fallback()
            || !matches!(answer.decision, ApprovalDecision::AllowOnce)
            || answer.remembered.is_some()
        {
            return None;
        }
        let grant = self.write_offer(original, mode)?;
        let mut retry = original.clone();
        retry.shell.args.extend([
            "--retry-write".into(),
            grant.root.clone().into_os_string(),
            grant.device.to_string().into(),
            grant.inode.to_string().into(),
        ]);
        Some(retry)
    }
}

/// A hint from a completed process, never evidence of authority. The worker
/// reserves exit 125 for setup failure, which must not prompt a wider launch.
#[must_use]
pub fn likely_denial(exit_code: i64, output: &str) -> bool {
    (1..=255).contains(&exit_code)
        && exit_code != 125
        && output.lines().any(|line| {
            let line = line.trim_end();
            line.ends_with("Permission denied") || line.ends_with("Operation not permitted")
        })
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests;
