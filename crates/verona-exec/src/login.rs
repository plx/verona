//! Host-approved, per-session Unix login environments (#176).
//!
//! A probe receives a small startup environment and returns only toolchain
//! paths. Session history references a private, immutable capture by digest.
//! A resumed session never evaluates startup code a second time.

mod failure;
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
use verona_types::{Blake3Digest, EnvVarName, Millis};

pub use failure::{LoginCause, LoginError};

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
///
/// A cause is left out of the stored form if there is none, so a snapshot from
/// before #1360 keeps its bytes. A Verona from before then ignores the field.
/// It does not read a new `status`, so never add one.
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
        names: Vec<EnvVarName>,
    },
    /// The probe exceeded the host's time limit.
    TimedOut,
    /// Startup failed, returned invalid data or was interrupted.
    Failed {
        /// Why, or `None` in a snapshot from before #1360.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cause: Option<LoginCause>,
    },
    /// Private storage is missing, invalid or unavailable on this host.
    Unavailable {
        /// Why, or `None` in a snapshot from before #1360.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cause: Option<LoginCause>,
    },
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
    /// Why the session has no captured environment, if that was found out just
    /// now. A session that recorded a failure earlier does not repeat it.
    pub failure: Option<LoginError>,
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
        let bound = |snapshot, variables, failure| {
            let mut environment = local.clone();
            environment.login = Self::Bound(variables);
            Some(LoginBinding {
                snapshot,
                environment: Arc::new(environment),
                failure,
            })
        };
        let (settings, path) = match self {
            Self::Bound(_) => return None,
            Self::Off => {
                previous?;
                return bound(LoginSnapshot::Disabled, Vec::new(), None);
            }
            Self::Pending(settings, path) => (*settings, path),
        };
        let store = private::Store::new(path, session, local.roots().primary());
        let capture = match previous {
            Some(LoginSnapshot::Started) => Err(LoginError::Interrupted),
            Some(LoginSnapshot::Captured { digest, .. }) => store.read(digest).await,
            // The binding that found this out had the failure.
            Some(state) => return bound(state, Vec::new(), None),
            None => match probe(local, secrets, settings).await {
                Ok(bytes) => store.write(bytes).await,
                Err(error) => Err(error),
            },
        };
        match capture.and_then(|(digest, bytes)| bind_capture(digest, &bytes, secrets)) {
            Ok((snapshot, variables)) => bound(snapshot, variables, None),
            Err(error) => bound(error.snapshot(), Vec::new(), Some(error)),
        }
    }
}

fn bind_capture(
    digest: LoginCaptureDigest,
    bytes: &[u8],
    secrets: &SecretEnvironment,
) -> Result<(LoginSnapshot, Variables), LoginError> {
    let captured = decode(bytes, secrets).ok_or(LoginError::OtherVariables)?;
    let names = captured
        .iter()
        .filter(|(_, value)| value.is_some())
        .map(|&(name, _)| name.clone())
        .collect();
    let variables = captured
        .into_iter()
        .map(|(name, value)| (name.as_str().into(), value))
        .collect();
    Ok((LoginSnapshot::Captured { digest, names }, variables))
}

const LIMIT: usize = 128 * 1024;
const MARKER: &[u8] = b"\0verona-login-v1\0";
const PATHS: &[EnvVarName] = &[
    EnvVarName::from_static("PATH"),
    EnvVarName::from_static("CARGO_HOME"),
    EnvVarName::from_static("RUSTUP_HOME"),
    EnvVarName::from_static("GOPATH"),
    EnvVarName::from_static("GOROOT"),
    EnvVarName::from_static("JAVA_HOME"),
    EnvVarName::from_static("VIRTUAL_ENV"),
    EnvVarName::from_static("CONDA_PREFIX"),
    EnvVarName::from_static("PYENV_ROOT"),
    EnvVarName::from_static("NVM_BIN"),
    EnvVarName::from_static("NVM_DIR"),
    EnvVarName::from_static("PNPM_HOME"),
    EnvVarName::from_static("GEM_HOME"),
    EnvVarName::from_static("GEM_PATH"),
    EnvVarName::from_static("SDKMAN_DIR"),
    EnvVarName::from_static("MISE_DATA_DIR"),
];
const STARTUP: &[EnvVarName] = &[
    EnvVarName::from_static("HOME"),
    EnvVarName::from_static("USER"),
    EnvVarName::from_static("LOGNAME"),
    EnvVarName::from_static("SHELL"),
    EnvVarName::from_static("LANG"),
    EnvVarName::from_static("LC_ALL"),
    EnvVarName::from_static("TERM"),
    EnvVarName::from_static("TMPDIR"),
    EnvVarName::from_static("ZDOTDIR"),
    EnvVarName::from_static("XDG_CONFIG_HOME"),
    EnvVarName::from_static("XDG_CACHE_HOME"),
    EnvVarName::from_static("XDG_DATA_HOME"),
];

#[expect(
    clippy::disallowed_methods,
    reason = "copies named parent variables into the login shell's cleared environment, which Verona does not interpret"
)]
#[expect(
    clippy::let_underscore_must_use,
    reason = "fmt::Write for String cannot fail"
)]
async fn probe(
    local: &LocalEnvironment,
    secrets: &SecretEnvironment,
    settings: LoginSettings,
) -> Result<Vec<u8>, LoginError> {
    // Only constant allowlisted names enter the script. Environment values
    // never become shell source or arguments. Preserve embedded newlines,
    // equals signs and non-UTF-8 bytes with NUL-separated fields.
    let mut inner = String::from(
        r"printf '\000verona-login-v1\000'
",
    );
    for name in PATHS {
        if !secrets.contains(name) {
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
    for name in STARTUP.iter().chain(PATHS) {
        if !secrets.contains(name)
            && let Some(value) = std::env::var_os(name)
        {
            spec = spec.env(name.as_str(), value);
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
        .map_err(LoginError::Run)?;
    if output.outcome == Outcome::TimedOut {
        return Err(LoginError::TimedOut(settings.timeout_ms));
    }
    if !output.success() {
        return Err(LoginError::Exit(output.exit));
    }
    let CapturedStreams::Separate { stdout, .. } = output.output else {
        return Err(LoginError::InvalidOutput);
    };
    if stdout.is_truncated() {
        return Err(LoginError::OutputTooLarge);
    }
    let bytes = stdout.to_bytes();
    bytes
        .windows(MARKER.len())
        .position(|window| window == MARKER)
        .map(|start| &bytes[start + MARKER.len()..])
        .filter(|payload| decode(payload, secrets).is_some())
        .map(<[u8]>::to_vec)
        .ok_or(LoginError::InvalidOutput)
}

type Captured = Vec<(&'static EnvVarName, Option<OsString>)>;

fn decode(payload: &[u8], secrets: &SecretEnvironment) -> Option<Captured> {
    let mut fields = payload.split(|byte| *byte == 0);
    let mut variables = Vec::new();
    for name in PATHS {
        if secrets.contains(name) {
            continue;
        }
        if fields.next()? != name.as_str().as_bytes() {
            return None;
        }
        let present = fields.next()?;
        let bytes = fields.next()?;
        let value = match present {
            b"x" => Some(OsString::from_vec(bytes.to_vec())),
            b"" if bytes.is_empty() => None,
            _ => return None,
        };
        variables.push((name, value));
    }
    let valid_path = variables.iter().any(|(name, value)| {
        name.as_str() == "PATH" && value.as_ref().is_some_and(|p| !p.is_empty())
    });
    (valid_path && fields.eq([b"end".as_slice(), b""])).then_some(variables)
}

#[cfg(test)]
mod tests;
