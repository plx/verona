//! Host-selected OS confinement for local shell calls (#215).
//!
//! Never install a sandbox in the harness. The independently built nono
//! worker applies an irreversible policy and replaces itself with /bin/sh.
//! Keeping that dependency in its own Cargo workspace also keeps its JSON
//! ordering feature out of provider requests and the client protocol.

pub mod escalation;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod proxy;

use std::{
    collections::BTreeMap,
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
use verona_model::id::OperationId;
use verona_permissions::approval::ApprovalOutcome;
use verona_types::PermissionMode;

/// A host rule for one exact domain on a single sandboxed command (#239).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum NetworkRule {
    /// Permit the proxy when ordinary shell permission also allows execution.
    Allow,
    /// Require an explicit interactive decision for this command and domain.
    Ask,
    /// Never expose the proxy. The default for every unlisted domain.
    Deny,
}

/// Host-only settings. An enabled sandbox always requires a trusted worker.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Apply confinement to every approved local shell call.
    pub enabled: bool,
    /// Absolute path to the separately installed verona-nono worker.
    pub worker: Option<PathBuf>,
    /// Exact lowercase DNS names. No patterns, subdomain inheritance or ambient access.
    pub network: BTreeMap<String, NetworkRule>,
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
    network: BTreeMap<String, NetworkRule>,
    retry: Option<escalation::WriteGrant>,
}

impl Settings {
    /// Validate the host settings without executing any program.
    ///
    /// # Errors
    ///
    /// Returns an error for an unsupported OS, invalid root or missing worker.
    pub fn configured(&self, workspace: &Path) -> io::Result<Option<Sandbox>> {
        if !self.enabled && !self.network.is_empty() {
            return Err(io::Error::other("sandbox.network requires sandbox.enabled"));
        }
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
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if !self.network.keys().all(|name| proxy::valid_domain(name)) {
            return Err(io::Error::other(
                "sandbox.network requires exact lowercase DNS names",
            ));
        }
        if !self.network.is_empty() && Path::new("/tmp").canonicalize()?.starts_with(&sandbox.root)
        {
            return Err(io::Error::other(
                "sandbox.network requires /tmp outside the workspace",
            ));
        }
        sandbox.network.clone_from(&self.network);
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
        let probe = CommandSpec::program(&sandbox.worker, ["--verona-nono-v2-probe"])
            .env_clear()
            .cwd("/")
            .limit(OutputLimit::new(512))
            .timeout(Duration::from_secs(5));
        let result = process::run(&probe, never_cancel())
            .await
            .map_err(io::Error::other)?;
        if result.success()
            && let CapturedStreams::Separate { stdout, .. } = result.output
            && stdout.head() == b"verona-nono-v2\n"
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
            network: BTreeMap::new(),
            retry: None,
        })
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn new(_: &Path, _: &Path) -> io::Result<Self> {
        Err(io::Error::other(
            "the OS shell sandbox requires macOS or Linux",
        ))
    }

    /// Attach a single permitted domain to an authorized shell invocation.
    /// An ask rule always requires a positive, non-fallback answer.
    #[must_use]
    pub fn bind_egress(
        &self,
        environment: SharedEnvironment,
        mode: PermissionMode,
        domain: &str,
        operation: OperationId,
        approval: Option<&ApprovalOutcome>,
    ) -> ConfinedShell {
        let mut binding = self.bind(environment, mode);
        let allowed = match (self.network_rule(domain), approval) {
            (NetworkRule::Deny, _) | (NetworkRule::Ask, None) => false,
            (NetworkRule::Allow, None) => true,
            (_, Some(answer)) => {
                answers(answer, operation)
                    && matches!(
                        answer.decision,
                        verona_permissions::approval::ApprovalDecision::AllowOnce
                    )
                    && answer.remembered.is_none()
                    && !answer.source.is_fallback()
            }
        };
        if allowed && mode != PermissionMode::Plan {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                binding.egress = Some(std::sync::Arc::new(proxy::Proxy::new(domain, operation)));
            }
        }
        binding
    }

    /// Whether to advertise the optional egress argument in new epochs.
    #[must_use]
    pub fn supports_egress(&self) -> bool {
        self.network.values().any(|rule| *rule != NetworkRule::Deny)
    }

    /// Look up a single exact domain. Shell allow rules do not override this policy.
    #[must_use]
    pub fn network_rule(&self, domain: &str) -> NetworkRule {
        self.network
            .get(domain)
            .copied()
            .unwrap_or(NetworkRule::Deny)
    }

    /// Bind an invocation to the permission mode used to authorize this call.
    /// The normal matcher denies the shell in plan mode. Even if called under
    /// that mode, the worker receives no write grant. Bypass only affects
    /// approval and never broadens the writable root.
    #[must_use]
    pub fn bind(&self, environment: SharedEnvironment, mode: PermissionMode) -> ConfinedShell {
        let option = match mode {
            PermissionMode::Plan => "--verona-nono-v2-read",
            PermissionMode::Default | PermissionMode::AcceptEdits | PermissionMode::Bypass => {
                "--verona-nono-v2-write"
            }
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
            egress: None,
        }
    }
}

/// Whether `answer` is the approval for `operation`. The engine asks with
/// the operation's text as the approval id, so an answer to any other
/// question, including one for another operation, grants nothing.
fn answers(answer: &ApprovalOutcome, operation: OperationId) -> bool {
    answer.id.as_str() == operation.to_string()
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests;
