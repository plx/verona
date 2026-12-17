//! Host-owned credential storage (#164).
//!
//! Verona chooses a backend on the first add in each storage layout. macOS
//! uses Keychain Services and Linux uses Secret Service. A headless Linux
//! host without an available Secret Service uses an owner-only file store. Subsequent
//! processes reopen the same backend, including when a keychain is locked.
//! Empty layouts never initialize the operating system's credential store.

mod files;
#[cfg(any(test, feature = "test-support"))]
mod memory;
mod native;
#[cfg(test)]
mod tests;

use std::{io, path::PathBuf, sync::Arc};

use verona_config::paths::StorageLayout;

use self::{files::Directory, native::Native};
use crate::secret::{ApiKey, ExposeSecret};

/// The backend in which an added credential was saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    /// The platform keychain.
    Keychain,
    /// An owner-only file in a headless Linux storage layout.
    PrivateFile,
}

/// Errors never contain a credential value or an underlying keychain message.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// Names must be printable, usable as filenames, and fit the platform store.
    #[error(
        "use a credential name of 1–120 ASCII letters, digits, dots, underscores or hyphens, starting with a letter or digit"
    )]
    Name,
    /// Empty, whitespace-only and oversized values are rejected.
    #[error("a credential must be nonblank and at most 64 KiB")]
    Value,
    /// Host storage is unavailable or fails its ownership or mode checks.
    #[error("cannot access private credential storage: {0}")]
    Files(#[from] io::Error),
    /// The OS keychain rejected the operation. Its error may include user data.
    #[error("the OS keychain is unavailable, locked, or denied the operation")]
    Keychain,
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
    pub(crate) fn account_lock(&self, name: &str) -> Result<std::fs::File, StoreError> {
        check_name(name)?;
        let file = Directory::create(&self.directory)?.account_lock(name)?;
        file.lock()?;
        Ok(file)
    }

    pub(crate) fn same_location(&self, other: &Self) -> bool {
        self.directory == other.directory
    }

    /// Adds or replaces a credential. Leading and trailing whitespace is trimmed.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid name or value, insecure storage, or
    /// an unavailable backend.
    pub fn add(&self, name: &str, key: &ApiKey) -> Result<Backend, StoreError> {
        check_name(name)?;
        let value = key.expose_secret().trim();
        if value.is_empty() || value.len() > MAX_CREDENTIAL_BYTES {
            return Err(StoreError::Value);
        }
        let dir = Directory::create(&self.directory)?;
        let backend = match self.backend(&dir)? {
            Some(backend) => backend,
            None if matches!(self.platform, Platform::LinuxHeadless)
                && !self.native.service_available() =>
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
            Backend::Keychain => self.native.set(dir.service(), name, value)?,
        }
        Ok(backend)
    }

    /// Looks up one credential. Reading an unprovisioned store has no side effects.
    ///
    /// # Errors
    ///
    /// Returns an error on insecure files or a backend failure.
    pub fn get(&self, name: &str) -> Result<Option<ApiKey>, StoreError> {
        if check_name(name).is_err() {
            return Ok(None);
        }
        let Some(dir) = Directory::open(&self.directory)? else {
            return Ok(None);
        };
        match self.backend(&dir)? {
            None => Ok(None),
            Some(Backend::PrivateFile) => Ok(dir.read(&filename(name))?.map(ApiKey::new)),
            Some(Backend::Keychain) => self.native.get(dir.service(), name),
        }
    }

    /// Lists sorted names using filenames or keychain metadata.
    ///
    /// # Errors
    ///
    /// Returns an error if the directory or keychain metadata cannot be read.
    pub fn list(&self) -> Result<Vec<String>, StoreError> {
        let Some(dir) = Directory::open(&self.directory)? else {
            return Ok(Vec::new());
        };
        let mut names = match self.backend(&dir)? {
            None => Vec::new(),
            Some(Backend::Keychain) => self.native.names(dir.service())?,
            Some(Backend::PrivateFile) => dir.names()?,
        };
        for name in &names {
            check_name(name)?;
        }
        names.sort_unstable();
        names.dedup();
        Ok(names)
    }

    /// Removes a credential and reports whether it existed.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid name or a backend failure.
    pub fn remove(&self, name: &str) -> Result<bool, StoreError> {
        check_name(name)?;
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

fn filename(name: &str) -> String {
    format!("key.{}", hex::encode(name))
}

pub(crate) fn check_name(name: &str) -> Result<(), StoreError> {
    if (1..=120).contains(&name.len())
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        Ok(())
    } else {
        Err(StoreError::Name)
    }
}
