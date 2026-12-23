//! Host-owned credential storage (#164), and the validated credential name
//! (#775).
//!
//! Verona chooses a backend on the first add in each storage layout. macOS
//! uses Keychain Services and Linux uses Secret Service. A headless Linux
//! host without a session bus or a Secret Service uses an owner-only file
//! store. Any other failure to open the Secret Service is an error and chooses
//! nothing (#791), because the choice is for good. Subsequent processes reopen
//! the same backend, including when a keychain is locked.
//! Empty layouts never initialize the operating system's credential store.

mod files;
#[cfg(any(test, feature = "test-support"))]
mod memory;
mod native;
#[cfg(test)]
mod tests;

use std::{io, path::PathBuf, sync::Arc};

use verona_config::{lock::FileLock, paths::StorageLayout};

use self::{files::Directory, native::Native};
use verona_types::secret::{ExposeSecret, Secret};

/// The backend in which an added credential was saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    /// The platform keychain.
    Keychain,
    /// An owner-only file in a headless Linux storage layout.
    PrivateFile,
}

/// The most bytes a credential name may have.
const MAX_NAME_BYTES: usize = 120;

/// Text that is not a [`CredentialName`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "use a credential name of 1–120 ASCII letters, digits, dots, underscores or hyphens, starting with a letter or digit"
)]
pub struct CredentialNameError;

verona_types::validated_string! {
    /// The name a stored credential or OAuth grant is filed under: 1 to 120
    /// ASCII letters, digits, `.`, `_` or `-`, starting with a letter or
    /// digit. The rule keeps a name printable, usable in a file name and
    /// within what every platform keychain accepts.
    ///
    /// ```
    /// use verona_credentials::keychain::CredentialName;
    ///
    /// let name: CredentialName = "openai".parse()?;
    /// assert_eq!(name.as_str(), "openai");
    /// assert!("openai/compat".parse::<CredentialName>().is_err());
    /// assert!(".hidden".parse::<CredentialName>().is_err());
    /// # Ok::<(), verona_credentials::keychain::CredentialNameError>(())
    /// ```
    pub struct CredentialName(String);
    error = CredentialNameError;
    validate = |name: &str| {
        if (1..=MAX_NAME_BYTES).contains(&name.len())
            && name.as_bytes()[0].is_ascii_alphanumeric()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            Ok(())
        } else {
            Err(CredentialNameError)
        }
    };
}

impl CredentialName {
    /// Names a credential by a BLAKE3 hash, as the MCP token store does for
    /// an issuer and resource. No check can fail: the name is the hash's 64
    /// lowercase hex digits, which are ASCII letters and digits and fit
    /// within 120 bytes.
    pub(crate) fn from_hash(hash: &blake3::Hash) -> Self {
        Self(hash.to_hex().to_string())
    }
}

/// Why the OS keychain did not complete an operation (#791).
///
/// It mirrors the variants of `keyring_core::Error` without their payloads,
/// which can hold the stored value or other user data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeychainFailure {
    /// The platform's own service failed.
    Platform,
    /// The keychain is locked or refused access.
    NoAccess,
    /// The entry does not exist, for an operation that needs one.
    NoEntry,
    /// The stored value is not UTF-8 text.
    BadEncoding,
    /// The stored value is not in the form that the keychain writes.
    BadDataFormat,
    /// The keychain itself is malformed.
    BadStoreFormat,
    /// The service, name or value is over the platform's length limit.
    TooLong,
    /// The keychain refused a parameter.
    Invalid,
    /// More than one entry matches.
    Ambiguous,
    /// There is no keychain here, as on a Linux host without a session bus or
    /// a Secret Service.
    NoStore,
    /// The keychain cannot do this.
    NotSupported,
    /// A search for this store's entries returned one without a service and
    /// name, or one of another service.
    ServiceMismatch,
    /// A failure that this version of Verona does not know.
    Other,
}

/// Completes the sentence "the OS keychain ...".
impl std::fmt::Display for KeychainFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Platform => "reported a platform failure",
            Self::NoAccess => "is locked or denied access",
            Self::NoEntry => "has no matching entry",
            Self::BadEncoding => "holds a value that is not UTF-8 text",
            Self::BadDataFormat => "holds a malformed value",
            Self::BadStoreFormat => "is malformed",
            Self::TooLong => "does not take a name or value this long",
            Self::Invalid => "refused a parameter as invalid",
            Self::Ambiguous => "has more than one matching entry",
            Self::NoStore => "is not available",
            Self::NotSupported => "does not support this operation",
            Self::ServiceMismatch => "listed an entry that is not one of Verona's",
            Self::Other => "failed in an unknown way",
        })
    }
}

/// Errors never contain a credential value or an underlying keychain message.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// A name read back from the keychain or from a file name is not a
    /// valid [`CredentialName`].
    #[error(transparent)]
    Name(#[from] CredentialNameError),
    /// Empty, whitespace-only and oversized values are rejected.
    #[error("a credential must be nonblank and at most 64 KiB")]
    Value,
    /// Host storage is unavailable or fails its ownership or mode checks.
    #[error("cannot access private credential storage")]
    Files(#[from] io::Error),
    /// The OS keychain did not complete the operation. Its own error may
    /// include user data, so only the kind is kept.
    #[error("the OS keychain {0}")]
    Keychain(KeychainFailure),
}

/// A private store scoped to one Verona home.
#[derive(Clone)]
pub struct CredentialStore {
    directory: PathBuf,
    native: Arc<dyn Native>,
    platform: Platform,
}

#[derive(Clone, Copy)]
enum Platform {
    Native,
    LinuxDesktop,
    LinuxHeadless,
}

impl std::fmt::Debug for CredentialStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialStore")
            .field("directory", &self.directory)
            .finish_non_exhaustive()
    }
}

impl CredentialStore {
    /// Selects the host-owned credential directory without opening the credential store.
    #[must_use]
    #[expect(
        clippy::disallowed_methods,
        reason = "verona-credentials owns the variables that choose the credential store"
    )]
    pub fn new(layout: &StorageLayout) -> Self {
        let set = |name| std::env::var_os(name).is_some_and(|value| !value.is_empty());
        let platform = if !cfg!(target_os = "linux") {
            Platform::Native
        } else if set("DISPLAY") || set("WAYLAND_DISPLAY") {
            Platform::LinuxDesktop
        } else {
            Platform::LinuxHeadless
        };
        Self {
            directory: layout.data_dir().join("credentials"),
            native: Arc::new(native::System),
            platform,
        }
    }

    /// Creates an isolated in-memory native keychain for integration tests. All
    /// path metadata and locks still use the supplied temporary layout.
    #[must_use]
    #[cfg(any(test, feature = "test-support"))]
    pub fn simulated(layout: &StorageLayout) -> Self {
        Self {
            native: Arc::new(memory::Memory::default()),
            ..Self::new(layout)
        }
    }

    /// Each host-owned OAuth namespace uses native keychain storage.
    pub(crate) fn native_vault(&self, namespace: &'static str) -> Self {
        Self {
            directory: self.directory.with_file_name(namespace),
            platform: Platform::Native,
            ..self.clone()
        }
    }

    /// Serializes a read/refresh/replace sequence for one credential across processes.
    #[expect(
        clippy::disallowed_methods,
        reason = "every credential store operation can block, so async callers run it in spawn_blocking"
    )]
    pub(crate) fn account_lock(&self, name: &CredentialName) -> Result<FileLock, StoreError> {
        let file = Directory::create(&self.directory)?.account_lock(name)?;
        file.lock()?;
        Ok(FileLock::new(file))
    }

    pub(crate) fn same_location(&self, other: &Self) -> bool {
        self.directory == other.directory
    }

    /// Adds or replaces a credential. Leading and trailing whitespace is trimmed.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid value, insecure storage, or an
    /// unavailable backend. If the first add on a headless Linux host cannot
    /// tell whether there is a Secret Service, it returns that error and
    /// chooses no backend.
    pub fn add(&self, name: &CredentialName, key: &Secret) -> Result<Backend, StoreError> {
        let value = key.expose_secret().trim();
        if value.is_empty() || value.len() > MAX_CREDENTIAL_BYTES {
            return Err(StoreError::Value);
        }
        let dir = Directory::create(&self.directory)?;
        let backend = match self.backend(&dir)? {
            Some(backend) => backend,
            None if matches!(self.platform, Platform::LinuxHeadless)
                && !self.native.service_available()? =>
            {
                dir.write("backend", b"linux-files-v1")?;
                Backend::PrivateFile
            }
            None => {
                dir.write("backend", b"keychain-v1")?;
                Backend::Keychain
            }
        };
        match backend {
            Backend::PrivateFile => dir.write(&filename(name), value.as_bytes())?,
            Backend::Keychain => {
                let trimmed =
                    (value.len() != key.expose_secret().len()).then(|| Secret::from(value));
                self.native
                    .set(dir.service(), name, trimmed.as_ref().unwrap_or(key))?;
            }
        }
        Ok(backend)
    }

    /// Looks up one credential. Reading an unprovisioned store has no side effects.
    ///
    /// # Errors
    ///
    /// Returns an error on insecure files or a backend failure.
    pub fn get(&self, name: &CredentialName) -> Result<Option<Secret>, StoreError> {
        let Some(dir) = Directory::open(&self.directory)? else {
            return Ok(None);
        };
        match self.backend(&dir)? {
            None => Ok(None),
            Some(Backend::PrivateFile) => Ok(dir.read(&filename(name))?.map(Secret::new)),
            Some(Backend::Keychain) => self.native.get(dir.service(), name),
        }
    }

    /// Lists sorted names using filenames or keychain metadata.
    ///
    /// # Errors
    ///
    /// Returns an error if the directory or keychain metadata cannot be read,
    /// and [`StoreError::Name`] if a stored name is not a valid
    /// [`CredentialName`].
    pub fn list(&self) -> Result<Vec<CredentialName>, StoreError> {
        let Some(dir) = Directory::open(&self.directory)? else {
            return Ok(Vec::new());
        };
        let mut names = match self.backend(&dir)? {
            None => Vec::new(),
            Some(Backend::Keychain) => self.native.names(dir.service())?,
            Some(Backend::PrivateFile) => dir.names()?,
        };
        names.sort_unstable();
        names.dedup();
        Ok(names)
    }

    /// Removes a credential and reports whether it existed.
    ///
    /// # Errors
    ///
    /// Returns an error for a backend failure.
    pub fn remove(&self, name: &CredentialName) -> Result<bool, StoreError> {
        let Some(dir) = Directory::open(&self.directory)? else {
            return Ok(false);
        };
        match self.backend(&dir)? {
            None => Ok(false),
            Some(Backend::Keychain) => self.native.remove(dir.service(), name),
            Some(Backend::PrivateFile) => Ok(dir.remove(&filename(name))?),
        }
    }

    fn backend(&self, dir: &Directory) -> Result<Option<Backend>, StoreError> {
        match dir.read("backend")?.as_deref() {
            None => Ok(None),
            Some("keychain-v1") => Ok(Some(Backend::Keychain)),
            Some("linux-files-v1") if !matches!(self.platform, Platform::Native) => {
                Ok(Some(Backend::PrivateFile))
            }
            Some(_) => Err(io::Error::other("unsupported credential backend").into()),
        }
    }
}

/// Maximum trimmed UTF-8 credential length accepted by this store, in bytes.
pub const MAX_CREDENTIAL_BYTES: usize = 64 * 1024;

fn filename(name: &CredentialName) -> String {
    format!("key.{}", hex::encode(name.as_str()))
}
