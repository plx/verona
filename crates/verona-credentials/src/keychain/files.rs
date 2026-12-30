//! Owner-only, descriptor-relative file operations for credential storage (#164).

use std::{
    fs::{DirBuilder, File},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::Path,
};

use rustix::{
    fs::{self, AtFlags, Mode, OFlags},
    io::Errno,
    process::geteuid,
};

use verona_config::lock::FileLock;

use super::{CredentialName, CredentialNameError, MAX_CREDENTIAL_BYTES, StoreError};

pub(super) struct Directory {
    /// The open directory. Every operation resolves names against it.
    pub(super) lock: FileLock,
    service: String,
}

impl Directory {
    pub(super) fn create(path: &Path) -> io::Result<Self> {
        DirBuilder::new().mode(0o700).recursive(true).create(path)?;
        Self::open(path)?.ok_or_else(|| io::Error::other("credential directory disappeared"))
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "every credential store operation can block, so async callers run it in spawn_blocking"
    )]
    pub(super) fn open(path: &Path) -> io::Result<Option<Self>> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let fd = match fs::open(path, flags, Mode::empty()) {
            Ok(fd) => File::from(fd),
            Err(Errno::NOENT) => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        let meta = fd.metadata()?;
        if meta.uid() != geteuid().as_raw() || meta.mode() & 0o077 != 0 {
            return Err(denied());
        }
        // Serialize initial backend selection and atomic file replacements across processes.
        fd.lock()?;
        let lock = FileLock::new(fd);
        let canonical = path.canonicalize()?;
        let digest = blake3::hash(canonical.as_os_str().as_encoded_bytes());
        Ok(Some(Self {
            lock,
            service: format!("org.verona.credentials.{digest}"),
        }))
    }

    pub(super) fn service(&self) -> &str {
        &self.service
    }

    pub(super) fn account_lock(&self, name: &CredentialName) -> io::Result<File> {
        let flags =
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
        let name = format!("lock.{}", hex::encode(name.as_str()));
        let file = File::from(fs::openat(
            self.lock.file(),
            name,
            flags,
            Mode::RUSR | Mode::WUSR,
        )?);
        validate_file(&file)?;
        Ok(file)
    }

    pub(super) fn read(&self, name: &str) -> io::Result<Option<String>> {
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
        let file = match fs::openat(self.lock.file(), name, flags, Mode::empty()) {
            Ok(fd) => File::from(fd),
            Err(Errno::NOENT) => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        validate_file(&file)?;
        let mut value = String::new();
        file.take((MAX_CREDENTIAL_BYTES + 1) as u64)
            .read_to_string(&mut value)?;
        if value.len() > MAX_CREDENTIAL_BYTES {
            return Err(io::Error::other("oversized credential record"));
        }
        Ok(Some(value))
    }

    pub(super) fn write(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        // A process may have exited between writing the private file and renaming it.
        // The directory lock makes the staging name exclusive to this transaction.
        const STAGING: &str = ".pending";
        self.remove(STAGING)?;
        let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
        let mut file = File::from(fs::openat(
            self.lock.file(),
            STAGING,
            flags,
            Mode::RUSR | Mode::WUSR,
        )?);
        let result = (|| -> io::Result<()> {
            file.write_all(bytes)?;
            file.sync_all()?;
            fs::renameat(self.lock.file(), STAGING, self.lock.file(), name)?;
            self.lock.file().sync_all()
        })();
        if result.is_err() {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "the failure to write is the one to report, and the next write removes the file first"
            )]
            let _ = self.remove(STAGING);
        }
        result
    }

    pub(super) fn remove(&self, name: &str) -> io::Result<bool> {
        match fs::unlinkat(self.lock.file(), name, AtFlags::empty()) {
            Ok(()) => {
                self.lock.file().sync_all()?;
                Ok(true)
            }
            Err(Errno::NOENT) => Ok(false),
            Err(err) => Err(err.into()),
        }
    }

    /// The names encoded in `key.<hex>` file names. A file name that does
    /// not decode to a valid [`CredentialName`] is [`StoreError::Name`].
    pub(super) fn names(&self) -> Result<Vec<CredentialName>, StoreError> {
        let mut names = Vec::new();
        for entry in fs::Dir::read_from(self.lock.file()).map_err(io::Error::from)? {
            let entry = entry.map_err(io::Error::from)?;
            if let Some(raw) = entry.file_name().to_bytes().strip_prefix(b"key.") {
                #[expect(
                    clippy::map_err_ignore,
                    reason = "text that is not hex holds no valid name either, so it fails the same way"
                )]
                let bytes = hex::decode(raw).map_err(|_| CredentialNameError)?;
                #[expect(
                    clippy::map_err_ignore,
                    reason = "bytes that are not UTF-8 are no valid name either, so they fail the same way"
                )]
                let name = String::from_utf8(bytes).map_err(|_| CredentialNameError)?;
                names.push(CredentialName::new(name)?);
            }
        }
        Ok(names)
    }
}

fn validate_file(file: &File) -> io::Result<()> {
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.uid() != geteuid().as_raw()
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
    {
        return Err(denied());
    }
    Ok(())
}

fn denied() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "credentials require owner-only files and directories",
    )
}
