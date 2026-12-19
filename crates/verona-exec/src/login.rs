//! Host-approved, per-session Unix login environments (#176).
//!
//! A probe receives a small startup environment and returns only toolchain
//! paths. Session history references a private, immutable capture by digest.
//! A resumed session never evaluates startup code a second time.

mod private;

use std::{
    ffi::OsString,
    fmt::{self, Write as _},
    os::unix::ffi::OsStringExt,
    path::{Path, PathBuf},
    sync::Arc,
};

use serde::{Deserialize, Serialize};
use verona_credentials::environment::SecretEnvironment;
use verona_model::id::SessionId;
use verona_types::{Blake3Digest, Millis};

use crate::{
    env::{Environment, never_cancel},
    local::LocalEnvironment,
    output::{CapturedStreams, OutputLimit},
    process::{CommandSpec, Outcome},
};

/// Settings supplied by the host only. Manager execution requires a separate
/// opt-in because project configuration can run code.
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LoginSettings {
    /// Evaluate login startup files once for a trusted session.
    pub enabled: bool,
    /// Use installed mise toolchains without automatic installation.
    pub mise: bool,
    /// Use direnv's existing directory authorization.
    pub direnv: bool,
    /// Timeout for the entire login tree, from 1 to 65,535 milliseconds.
    /// Defaults to 3000.
    pub timeout_ms: Millis<1, 65_535>,
}

impl Default for LoginSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            mise: false,
            direnv: false,
            timeout_ms: const { Millis::new(3000).expect("3 seconds is in range") },
        }
    }
}

/// Identifies one private login capture for a session and working directory.
///
/// BLAKE3 covers the version prefix, session id text, encoded directory and
/// capture payload, separated by NUL bytes. The journal and the private file
/// name use the same bare form, 64 lowercase hex digits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct LoginCaptureDigest(Blake3Digest);

impl LoginCaptureDigest {
    /// The digest that names the private file.
    #[must_use]
    pub const fn as_digest(&self) -> &Blake3Digest {
        &self.0
    }
}

impl From<Blake3Digest> for LoginCaptureDigest {
    fn from(digest: Blake3Digest) -> Self {
        Self(digest)
    }
}

impl From<LoginCaptureDigest> for Blake3Digest {
    fn from(capture: LoginCaptureDigest) -> Self {
        capture.0
    }
}

/// Replayable login observation. No values or startup output are serialized.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum LoginSnapshot {
    /// The probe was authorized. A crash here prevents a second execution.
    Started,
    /// A usable private capture is available on this host.
    Captured {
        /// BLAKE3 of the capture bound to this session and working directory.
        digest: LoginCaptureDigest,
        /// Toolchain variable names present in the capture.
        names: Vec<String>,
    },
    /// The probe exceeded the host's time limit.
    TimedOut,
    /// Startup failed, returned invalid data or was interrupted.
    Failed,
    /// Private storage is missing, invalid or unavailable on this host.
    Unavailable,
    /// Trust or host approval was withdrawn.
    Disabled,
}

/// A session-specific environment and the fact required to apply it.
#[derive(Debug)]
pub struct LoginBinding {
    /// The environment for this session's tools.
    pub environment: Arc<dyn Environment>,
    /// The redacted record for the journal.
    pub snapshot: LoginSnapshot,
}

type Variables = Vec<(OsString, Option<OsString>)>;

#[derive(Clone, Default)]
pub(crate) enum Login {
    #[default]
    Off,
    Pending(LoginSettings, PathBuf),
    Bound(Variables),
}

impl fmt::Debug for Login {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Off => "Off",
            Self::Pending(..) => "Pending",
            Self::Bound(_) => "Bound",
        })
    }
}

impl LocalEnvironment {
    /// Configure session login for a trusted checkout. Supply only host
    /// settings and the project's private data directory, never a path from
    /// the checkout. The probe waits for the session writer's authorization.
    #[must_use]
    pub fn with_login_environment(
        mut self,
        settings: LoginSettings,
        trusted: bool,
        project_data: &Path,
    ) -> Self {
        self.login = if settings.enabled && trusted {
            Login::Pending(settings, project_data.join("login"))
        } else {
            Login::Off
        };
        self
    }
}

impl Login {
    pub(crate) fn enabled(&self) -> bool {
        matches!(self, Self::Pending(..))
    }

    pub(crate) fn apply(&self, spec: &mut CommandSpec) {
        if !spec.env_clear
            && let Self::Bound(variables) = self
        {
            // Caller overrides come after login, credential scrubbing last.
            spec.env.splice(..0, variables.iter().cloned());
        }
    }

    pub(crate) async fn bind(
        &self,
        local: &LocalEnvironment,
        secrets: &SecretEnvironment,
        session: SessionId,
        previous: Option<LoginSnapshot>,
    ) -> Option<LoginBinding> {
        let (snapshot, variables) = match self {
            Self::Bound(_) => return None,
            Self::Off => (previous.map(|_| LoginSnapshot::Disabled)?, Vec::new()),
            Self::Pending(settings, path) => {
                let store = private::Store::new(path, session, local.roots().primary());
                match previous {
                    Some(LoginSnapshot::Started) => (LoginSnapshot::Failed, Vec::new()),
                    Some(LoginSnapshot::Captured { digest, .. }) => {
                        bind_capture(store.read(digest).await, secrets)
                    }
                    Some(state) => (state, Vec::new()),
                    None => match probe(local, secrets, *settings).await {
                        Ok(bytes) => bind_capture(store.write(bytes).await, secrets),
                        Err(state) => (state, Vec::new()),
                    },
                }
            }
        };
        let mut environment = local.clone();
        environment.login = Self::Bound(variables);
        Some(LoginBinding {
            snapshot,
            environment: Arc::new(environment),
        })
    }
}

fn bind_capture(
    capture: Option<(LoginCaptureDigest, Vec<u8>)>,
    secrets: &SecretEnvironment,
) -> (LoginSnapshot, Variables) {
    if let Some((digest, bytes)) = capture
        && let Some(variables) = decode(&bytes, secrets)
    {
        let names = variables
            .iter()
            .filter(|(_, value)| value.is_some())
            .map(|(key, _)| key.to_string_lossy().into_owned())
            .collect();
        return (LoginSnapshot::Captured { digest, names }, variables);
    }
    (LoginSnapshot::Unavailable, Vec::new())
}

const LIMIT: usize = 128 * 1024;
const MARKER: &[u8] = b"\0verona-login-v1\0";
const PATHS: &[&str] = &[
    "PATH",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "GOPATH",
    "GOROOT",
    "JAVA_HOME",
    "VIRTUAL_ENV",
    "CONDA_PREFIX",
    "PYENV_ROOT",
    "NVM_BIN",
    "NVM_DIR",
    "PNPM_HOME",
    "GEM_HOME",
    "GEM_PATH",
    "SDKMAN_DIR",
    "MISE_DATA_DIR",
];
const STARTUP: &[&str] = &[
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LC_ALL",
    "TERM",
    "TMPDIR",
    "ZDOTDIR",
    "XDG_CONFIG_HOME",
    "XDG_CACHE_HOME",
    "XDG_DATA_HOME",
];

#[expect(
    clippy::disallowed_methods,
    reason = "copies named parent variables into the login shell's cleared environment, which Verona does not interpret"
)]
async fn probe(
    local: &LocalEnvironment,
    secrets: &SecretEnvironment,
    settings: LoginSettings,
) -> Result<Vec<u8>, LoginSnapshot> {
    // Only constant allowlisted names enter the script. Environment values
    // never become shell source or arguments. Preserve embedded newlines,
    // equals signs and non-UTF-8 bytes with NUL-separated fields.
    let mut inner = String::from(
        r"printf '\000verona-login-v1\000'
",
    );
    for name in PATHS {
        if !secrets.names().any(|secret| secret == *name) {
            let _ = writeln!(
                inner,
                r#"printf '%s\000' '{name}' "${{{name}+x}}" "${{{name}-}}""#
            );
        }
    }
    inner.push_str(r"printf 'end\000'");
    let mut outer = String::from("exec ");
    if settings.mise {
        outer.push_str("mise exec -- ");
    }
    if settings.direnv {
        outer.push_str("direnv exec . ");
    }
    outer.push_str(r#"/bin/sh -c "$1""#);
    let mut spec = CommandSpec::program(
        local.shell().program,
        ["-lc", &outer, "verona-login", &inner],
    )
    .env_clear()
    .timeout(settings.timeout_ms.duration())
    .limit(OutputLimit::new(LIMIT));
    // Copies these parent variables into the probe's cleared environment as
    // they are. Verona does not interpret them, so they do not come from the
    // host's environment snapshot.
    for &name in STARTUP.iter().chain(PATHS) {
        if !secrets.names().any(|secret| secret == name)
            && let Some(value) = std::env::var_os(name)
        {
            spec = spec.env(name, value);
        }
    }
    if settings.mise {
        spec = spec
            .env("MISE_AUTO_INSTALL", "false")
            .env("MISE_OFFLINE", "true");
    }
    let output = local
        .run(spec, never_cancel())
        .await
        .map_err(|_| LoginSnapshot::Failed)?;
    if output.outcome == Outcome::TimedOut {
        return Err(LoginSnapshot::TimedOut);
    }
    if output.success()
        && let CapturedStreams::Separate { stdout, .. } = output.output
        && !stdout.is_truncated()
    {
        let bytes = stdout.to_bytes();
        if let Some(start) = bytes
            .windows(MARKER.len())
            .position(|window| window == MARKER)
        {
            let payload = &bytes[start + MARKER.len()..];
            if decode(payload, secrets).is_some() {
                return Ok(payload.to_vec());
            }
        }
    }
    Err(LoginSnapshot::Failed)
}

fn decode(payload: &[u8], secrets: &SecretEnvironment) -> Option<Variables> {
    let mut fields = payload.split(|byte| *byte == 0);
    let mut variables = Vec::new();
    for &name in PATHS {
        if secrets.names().any(|secret| secret == name) {
            continue;
        }
        if fields.next()? != name.as_bytes() {
            return None;
        }
        let present = fields.next()?;
        let bytes = fields.next()?;
        let value = match present {
            b"x" => Some(OsString::from_vec(bytes.to_vec())),
            b"" if bytes.is_empty() => None,
            _ => return None,
        };
        variables.push((OsString::from(name), value));
    }
    let valid_path = variables
        .iter()
        .any(|(key, value)| key == "PATH" && value.as_ref().is_some_and(|p| !p.is_empty()));
    (valid_path && fields.eq([b"end".as_slice(), b""])).then_some(variables)
}

#[cfg(test)]
mod tests;
