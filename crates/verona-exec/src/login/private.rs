//! Private, immutable Unix toolchain paths, separate from exported objects (#176).

use rustix::{
    fs::{self, Mode, OFlags},
    process::geteuid,
};
use std::{
    fs::{DirBuilder, File},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
};
use verona_model::id::SessionId;
use verona_types::Blake3Digest;

use super::{LIMIT, LoginCaptureDigest};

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

    fn directory(&self) -> Option<File> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let dir = File::from(fs::open(&self.path, flags, Mode::empty()).ok()?);
        let meta = dir.metadata().ok()?;
        if meta.uid() != geteuid().as_raw() || meta.mode() & 0o077 != 0 {
            return None;
        }
        Some(dir)
    }

    // Commit the digest only after a complete, durable, create-only write.
    // Interrupted writes can never be activated through a journal reference.
    pub(super) async fn write(self, bytes: Vec<u8>) -> Option<(LoginCaptureDigest, Vec<u8>)> {
        tokio::task::spawn_blocking(move || {
            DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(&self.path)
                .ok()?;
            let dir = self.directory()?;
            let digest = self.digest(&bytes);
            let key = digest.as_digest().to_hex();
            let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
            let mut file =
                File::from(fs::openat(&dir, key.as_str(), flags, Mode::RUSR | Mode::WUSR).ok()?);
            file.write_all(&bytes).ok()?;
            file.sync_all().ok()?;
            dir.sync_all().ok()?;
            Some((digest, bytes))
        })
        .await
        .ok()?
    }

    pub(super) async fn read(
        self,
        digest: LoginCaptureDigest,
    ) -> Option<(LoginCaptureDigest, Vec<u8>)> {
        tokio::task::spawn_blocking(move || {
            let key = digest.as_digest().to_hex();
            let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
            let file =
                File::from(fs::openat(self.directory()?, key.as_str(), flags, Mode::empty()).ok()?);
            let meta = file.metadata().ok()?;
            if !meta.is_file()
                || meta.nlink() != 1
                || meta.uid() != geteuid().as_raw()
                || meta.mode() & 0o077 != 0
            {
                return None;
            }
            let mut bytes = Vec::new();
            file.take((LIMIT + 1) as u64).read_to_end(&mut bytes).ok()?;
            (bytes.len() <= LIMIT && self.digest(&bytes) == digest).then_some((digest, bytes))
        })
        .await
        .ok()?
    }
}
