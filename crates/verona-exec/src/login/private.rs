//! Private, immutable Unix toolchain paths, separate from exported objects (#176).
//!
//! Every failure is a [`LoginError`], so a missing file is told apart from one
//! that is not safe to use (#1360).

use rustix::{
    fs::{self, Mode, OFlags},
    io::Errno,
    process::geteuid,
};
use std::{
    fs::{DirBuilder, File},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
};
use verona_model::id::SessionId;
use verona_types::Blake3Digest;

use super::{LIMIT, LoginCaptureDigest, LoginError};

type Capture = (LoginCaptureDigest, Vec<u8>);

pub(super) struct Store {
    path: PathBuf,
    identity: blake3::Hasher,
}

impl Store {
    // The identity hashes the session id's text form. Journaled snapshots
    // name captures by this digest, so these bytes must never change.
    pub(super) fn new(path: &Path, session: SessionId, cwd: &Path) -> Self {
        let mut identity = blake3::Hasher::new();
        identity
            .update(b"verona-login-v1\0")
            .update(session.to_string().as_bytes())
            .update(b"\0")
            .update(cwd.as_os_str().as_encoded_bytes())
            .update(b"\0");
        Self {
            path: path.to_owned(),
            identity,
        }
    }

    fn digest(&self, bytes: &[u8]) -> LoginCaptureDigest {
        let hash = self.identity.clone().update(bytes).finalize();
        LoginCaptureDigest::from(Blake3Digest::from(hash))
    }

    fn directory(&self) -> Result<File, LoginError> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let dir = match fs::open(&self.path, flags, Mode::empty()) {
            Ok(dir) => File::from(dir),
            Err(error @ Errno::NOENT) => return Err(LoginError::MissingFile(error.into())),
            // Which of the two a link gives depends on the system.
            Err(error @ (Errno::LOOP | Errno::NOTDIR)) => {
                return Err(LoginError::UnsafeDirectory(Some(error.into())));
            }
            Err(error) => return Err(failed("open the private login directory")(error)),
        };
        let meta = dir
            .metadata()
            .map_err(failed("check the private login directory"))?;
        if meta.uid() != geteuid().as_raw() || meta.mode() & 0o077 != 0 {
            return Err(LoginError::UnsafeDirectory(None));
        }
        Ok(dir)
    }

    // Commit the digest only after a complete, durable, create-only write.
    // Interrupted writes can never be activated through a journal reference.
    pub(super) async fn write(self, bytes: Vec<u8>) -> Result<Capture, LoginError> {
        tokio::task::spawn_blocking(move || {
            DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(&self.path)
                .map_err(failed("create the private login directory"))?;
            let dir = self.directory()?;
            let digest = self.digest(&bytes);
            let key = digest.as_digest().to_hex();
            let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
            let file = fs::openat(&dir, key.as_str(), flags, Mode::RUSR | Mode::WUSR)
                .map_err(failed("create the private login file"))?;
            let mut file = File::from(file);
            file.write_all(&bytes)
                .and_then(|()| file.sync_all())
                .and_then(|()| dir.sync_all())
                .map_err(failed("write the private login file"))?;
            Ok((digest, bytes))
        })
        .await
        .map_err(LoginError::Unfinished)?
    }

    pub(super) async fn read(self, digest: LoginCaptureDigest) -> Result<Capture, LoginError> {
        tokio::task::spawn_blocking(move || {
            let dir = self.directory()?;
            let key = digest.as_digest().to_hex();
            let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
            let file = match fs::openat(dir, key.as_str(), flags, Mode::empty()) {
                Ok(file) => File::from(file),
                Err(error @ Errno::NOENT) => return Err(LoginError::MissingFile(error.into())),
                Err(error @ Errno::LOOP) => {
                    return Err(LoginError::UnsafeFile(Some(error.into())));
                }
                Err(error) => return Err(failed("open the private login file")(error)),
            };
            let meta = file
                .metadata()
                .map_err(failed("check the private login file"))?;
            if !meta.is_file()
                || meta.nlink() != 1
                || meta.uid() != geteuid().as_raw()
                || meta.mode() & 0o077 != 0
            {
                return Err(LoginError::UnsafeFile(None));
            }
            let mut bytes = Vec::new();
            file.take((LIMIT + 1) as u64)
                .read_to_end(&mut bytes)
                .map_err(failed("read the private login file"))?;
            // A capture is never longer than the limit.
            if bytes.len() > LIMIT || self.digest(&bytes) != digest {
                return Err(LoginError::DigestMismatch);
            }
            Ok((digest, bytes))
        })
        .await
        .map_err(LoginError::Unfinished)?
    }
}

fn failed<E: Into<io::Error>>(operation: &'static str) -> impl FnOnce(E) -> LoginError {
    move |error| LoginError::Io {
        operation,
        source: error.into(),
    }
}
