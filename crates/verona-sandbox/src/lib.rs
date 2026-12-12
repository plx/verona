//! Host-selected OS confinement for local shell calls (#215).
//!
//! Never install a sandbox in the harness. The independently built nono
//! worker applies an irreversible policy and replaces itself with /bin/sh.
//! Keeping that dependency in its own Cargo workspace also keeps its JSON
//! ordering feature out of provider requests and the client protocol.

pub mod escalation;

use std::{
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use serde::Deserialize;
use verona_exec::{
    env::never_cancel,
    output::{CapturedStreams, OutputLimit},
    process::{self, CommandSpec, Shell},
    shell_tool::{ConfinedShell, SharedEnvironment},
};
use verona_permissions::mode::Mode;

/// Host-only settings. An enabled sandbox always requires a trusted worker.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Apply confinement to every approved local shell call.
    pub enabled: bool,
    /// Absolute path to the separately installed verona-nono worker.
    pub worker: Option<PathBuf>,
    /// Optional additional directory a person may approve for one retry.
    pub retry_write_root: Option<PathBuf>,
}

/// Validated launcher bound to a single workspace, independent of tool arguments.
#[derive(Debug, Clone)]
pub struct Sandbox {
    worker: PathBuf,
    root: PathBuf,
    device: u64,
    inode: u64,
    retry: Option<escalation::WriteGrant>,
}

impl Settings {
    /// Validate the host settings without executing any program.
    ///
    /// # Errors
    ///
    /// Returns an error for an unsupported OS, invalid root or missing worker.
    pub fn configured(&self, workspace: &Path) -> io::Result<Option<Sandbox>> {
        if !self.enabled {
            if self.retry_write_root.is_some() {
                return Err(io::Error::other(
                    "sandbox.retry_write_root requires an enabled sandbox",
                ));
            }
            return Ok(None);
        }
        let worker = self.worker.as_deref().ok_or_else(|| {
            io::Error::other("sandbox.worker must name the absolute path to verona-nono")
        })?;
        let mut sandbox = Sandbox::new(workspace, worker)?;
        if let Some(root) = &self.retry_write_root {
            sandbox.configure_retry(root)?;
        }
        Ok(Some(sandbox))
    }

    /// Probe the configured worker in a clean child before opening a session.
    ///
    /// # Errors
    ///
    /// Returns an error if validation or installation of the OS policy fails.
    pub async fn open(&self, workspace: &Path) -> io::Result<Option<Sandbox>> {
        let Some(sandbox) = self.configured(workspace)? else {
            return Ok(None);
        };
        let probe = CommandSpec::program(&sandbox.worker, ["--verona-nono-v1-probe"])
            .env_clear()
            .cwd("/")
            .limit(OutputLimit::new(512))
            .timeout(Duration::from_secs(5));
        let result = process::run(&probe, never_cancel())
            .await
            .map_err(io::Error::other)?;
        if result.success()
            && let CapturedStreams::Separate { stdout, .. } = result.output
            && stdout.head() == b"verona-nono-v1\n"
        {
            return Ok(Some(sandbox));
        }
        Err(io::Error::other(
            "shell sandbox unavailable: check verona-nono and OS support (macOS Seatbelt or Linux Landlock ABI 3+)",
        ))
    }
}

impl Sandbox {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn new(workspace: &Path, worker: &Path) -> io::Result<Self> {
        use std::{fs, os::unix::fs::MetadataExt};

        let root = fs::canonicalize(workspace)?;
        let meta = fs::metadata(&root)?;
        if !meta.is_dir() || root.parent().is_none() {
            return Err(io::Error::other(
                "sandbox workspace must be a directory below /",
            ));
        }
        if !worker.is_absolute() {
            return Err(io::Error::other("sandbox.worker must be an absolute path"));
        }
        let worker = fs::canonicalize(worker)?;
        if !worker.is_file() || worker.starts_with(&root) {
            return Err(io::Error::other(
                "install the trusted sandbox worker outside the workspace",
            ));
        }
        Ok(Self {
            worker,
            root,
            device: meta.dev(),
            inode: meta.ino(),
            retry: None,
        })
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn new(_: &Path, _: &Path) -> io::Result<Self> {
        Err(io::Error::other(
            "the OS shell sandbox requires macOS or Linux",
        ))
    }

    /// Bind an invocation to the permission mode used to authorize this call.
    /// The normal matcher denies the shell in plan mode. Even if called under
    /// that mode, the worker receives no write grant. Bypass only affects
    /// approval and never broadens the writable root.
    #[must_use]
    pub fn bind(&self, environment: SharedEnvironment, mode: Mode) -> ConfinedShell {
        let option = match mode {
            Mode::Plan => "--verona-nono-v1-read",
            Mode::Default | Mode::AcceptEdits | Mode::Bypass => "--verona-nono-v1-write",
        };
        let args = [
            OsString::from(option),
            self.root.clone().into_os_string(),
            self.device.to_string().into(),
            self.inode.to_string().into(),
        ];
        ConfinedShell {
            environment,
            root: self.root.clone(),
            shell: Shell::new(&self.worker, args),
        }
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests;
