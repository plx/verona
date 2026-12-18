//! Content-addressed object store (#71).
//!
//! Immutable payloads are stored once and addressed by the blake3 digest of
//! their bytes. Storing the same bytes twice keeps one copy. Every read hashes
//! the payload again and fails with [`ObjectError::Corrupt`] if the bytes no
//! longer match their address, because some objects (script-runtime snapshots
//! among them) come back from places that are not authenticated.
//!
//! [`ObjectStore`] is the interface. Two backends implement it:
//!
//! - [`MemoryObjectStore`] keeps objects in a map, for tests and ephemeral
//!   sessions.
//! - [`FsObjectStore`] keeps one file per object under a root directory. A
//!   write goes to a temporary file that is synced and then linked into
//!   place, so an object is durable before [`ObjectStore::put`] returns. The
//!   spec requires this before an event that references the object commits.
//!   Project storage has used this layout for all sizes since #71. Existing
//!   large objects already have their final digest paths (#152).
//!
//! The digest covers the payload bytes only. The media type is metadata, and
//! the first `put` of a payload decides it: a later `put` of the same bytes
//! under another media type returns the stored metadata unchanged.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use tempfile::TempPath;

use crate::layout::staging_dir;

/// The blake3 digest of an object's bytes, which is also its address.
///
/// Displays and parses as 64 lowercase hexadecimal characters, and serializes
/// as that string.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Digest([u8; Digest::LEN]);

impl Digest {
    /// Length of a digest in bytes.
    pub const LEN: usize = blake3::OUT_LEN;

    /// Computes the digest of `bytes`.
    #[must_use]
    pub fn of(bytes: &[u8]) -> Self {
        Self(*blake3::hash(bytes).as_bytes())
    }

    /// Wraps raw digest bytes.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; Self::LEN]) -> Self {
        Self(bytes)
    }

    /// Returns the raw digest bytes.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; Self::LEN] {
        &self.0
    }

    /// Returns the digest as 64 lowercase hexadecimal characters.
    #[must_use]
    pub fn to_hex(&self) -> String {
        blake3::Hash::from_bytes(self.0).to_hex().to_string()
    }
}

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Digest({self})")
    }
}

/// The error returned when a string is not a valid [`Digest`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid digest {input:?}: expected 64 lowercase hexadecimal characters")]
pub struct ParseDigestError {
    input: String,
}

impl FromStr for Digest {
    type Err = ParseDigestError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let invalid = || ParseDigestError {
            input: s.to_owned(),
        };
        if s.len() != Self::LEN * 2 || !s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(invalid());
        }
        blake3::Hash::from_hex(s)
            .map(|hash| Self(*hash.as_bytes()))
            .map_err(|_| invalid())
    }
}

impl Serialize for Digest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for Digest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = Cow::<'de, str>::deserialize(deserializer)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// The media type of an object, such as `text/plain; charset=utf-8`.
///
/// A valid media type has a non-empty type and subtype separated by `/`,
/// optionally followed by parameters, and contains only printable ASCII and
/// spaces, and is at most [`MediaType::MAX_LEN`] bytes long. The value is
/// kept as given; it is not normalized.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MediaType(Cow<'static, str>);

impl MediaType {
    /// `application/octet-stream`, for bytes of no particular type.
    pub const OCTET_STREAM: Self = Self(Cow::Borrowed("application/octet-stream"));
    /// `application/json`.
    pub const JSON: Self = Self(Cow::Borrowed("application/json"));
    /// `text/plain; charset=utf-8`.
    pub const TEXT_UTF8: Self = Self(Cow::Borrowed("text/plain; charset=utf-8"));

    /// The longest media type accepted, in bytes.
    pub const MAX_LEN: usize = 1024;

    /// Validates and wraps a media type.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidMediaType`] if `value` is not of the form
    /// `type/subtype` with optional parameters, or contains characters other
    /// than printable ASCII and spaces, or is longer than
    /// [`MediaType::MAX_LEN`] bytes.
    pub fn new(value: impl Into<String>) -> Result<Self, InvalidMediaType> {
        let value = value.into();
        let essence = value.split(';').next().unwrap_or_default().trim();
        let valid_chars = value.bytes().all(|b| b == b' ' || b.is_ascii_graphic());
        let valid_essence = essence
            .split_once('/')
            .is_some_and(|(ty, sub)| is_token(ty) && is_token(sub));
        if value.len() <= Self::MAX_LEN && valid_chars && valid_essence {
            Ok(Self(Cow::Owned(value)))
        } else {
            Err(InvalidMediaType { value })
        }
    }

    /// Returns the media type as a string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn is_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$&-^_.+".contains(&b))
}

impl fmt::Display for MediaType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for MediaType {
    type Err = InvalidMediaType;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl Serialize for MediaType {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for MediaType {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::new(s).map_err(serde::de::Error::custom)
    }
}

/// The error returned when a string is not a valid [`MediaType`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid media type {value:?}")]
pub struct InvalidMediaType {
    value: String,
}

/// What the store knows about an object besides its bytes.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ObjectMeta {
    /// The blake3 digest of the bytes, and the object's address.
    pub digest: Digest,
    /// The media type given when the bytes were first stored.
    pub media_type: MediaType,
    /// The size of the bytes.
    pub size: u64,
}

/// An object read back from a store, already checked against its digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Object {
    /// The object's metadata.
    pub meta: ObjectMeta,
    /// The object's bytes.
    pub bytes: Vec<u8>,
}

/// The result of [`ObjectStore::put`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PutOutcome {
    /// The stored object's metadata. When the bytes were already present this
    /// is the metadata recorded by the first `put`.
    pub meta: ObjectMeta,
    /// Whether this call stored the bytes, as opposed to finding them already
    /// present.
    pub created: bool,
}

/// Why a stored object failed verification.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Corruption {
    /// The bytes hash to a different digest.
    #[error("bytes hash to {actual}")]
    DigestMismatch {
        /// The digest the stored bytes actually have.
        actual: Digest,
    },
    /// The recorded size differs from the number of stored bytes.
    #[error("recorded size {recorded} but {actual} bytes stored")]
    SizeMismatch {
        /// The size in the object's metadata.
        recorded: u64,
        /// The number of bytes found.
        actual: u64,
    },
    /// The stored record could not be parsed.
    #[error("malformed record: {0}")]
    Malformed(String),
}

/// An error from an [`ObjectStore`].
#[derive(Debug, thiserror::Error)]
pub enum ObjectError {
    /// No object has this digest.
    #[error("object {0} not found")]
    NotFound(Digest),
    /// The stored object no longer matches its digest.
    #[error("object {digest} is corrupt: {corruption}")]
    Corrupt {
        /// The address that was read.
        digest: Digest,
        /// What was wrong with it.
        corruption: Corruption,
    },
    /// The backend failed to read or write.
    #[error("object store I/O failed: {0}")]
    Io(#[from] io::Error),
}

/// A store of immutable objects addressed by the blake3 digest of their
/// bytes.
///
/// Implementations deduplicate, record the media type and size, and verify
/// the digest on every [`get`](Self::get).
pub trait ObjectStore: Send + Sync {
    /// Stores `bytes` under their digest, unless they are already present.
    ///
    /// When `put` returns, the object is durable to the extent the backend
    /// offers durability.
    ///
    /// # Errors
    ///
    /// Returns [`ObjectError::Io`] if the backend fails to write, or
    /// [`ObjectError::Corrupt`] if the existing record for these bytes cannot
    /// be read.
    fn put(&self, media_type: &MediaType, bytes: &[u8]) -> Result<PutOutcome, ObjectError>;

    /// Reads an object and checks its bytes against `digest`.
    ///
    /// # Errors
    ///
    /// Returns [`ObjectError::NotFound`] if there is no such object,
    /// [`ObjectError::Corrupt`] if its bytes do not match, or
    /// [`ObjectError::Io`] if the backend fails to read.
    fn get(&self, digest: &Digest) -> Result<Object, ObjectError>;

    /// Reads an object's metadata without reading or verifying its bytes.
    ///
    /// # Errors
    ///
    /// Returns [`ObjectError::NotFound`] if there is no such object,
    /// [`ObjectError::Corrupt`] if its record is malformed, or
    /// [`ObjectError::Io`] if the backend fails to read.
    fn meta(&self, digest: &Digest) -> Result<ObjectMeta, ObjectError>;

    /// Reports whether an object with this digest is present, without
    /// verifying it.
    ///
    /// # Errors
    ///
    /// Returns [`ObjectError::Io`] if the backend fails to check.
    fn exists(&self, digest: &Digest) -> Result<bool, ObjectError>;
}

impl<S: ObjectStore + ?Sized> ObjectStore for Arc<S> {
    fn put(&self, media_type: &MediaType, bytes: &[u8]) -> Result<PutOutcome, ObjectError> {
        (**self).put(media_type, bytes)
    }

    fn get(&self, digest: &Digest) -> Result<Object, ObjectError> {
        (**self).get(digest)
    }

    fn meta(&self, digest: &Digest) -> Result<ObjectMeta, ObjectError> {
        (**self).meta(digest)
    }

    fn exists(&self, digest: &Digest) -> Result<bool, ObjectError> {
        (**self).exists(digest)
    }
}

/// Checks `bytes` against the digest and size in `meta`.
fn verify(meta: &ObjectMeta, bytes: &[u8]) -> Result<(), ObjectError> {
    let corrupt = |corruption| ObjectError::Corrupt {
        digest: meta.digest,
        corruption,
    };
    let actual_size = len_u64(bytes);
    if actual_size != meta.size {
        return Err(corrupt(Corruption::SizeMismatch {
            recorded: meta.size,
            actual: actual_size,
        }));
    }
    let actual = Digest::of(bytes);
    if actual != meta.digest {
        return Err(corrupt(Corruption::DigestMismatch { actual }));
    }
    Ok(())
}

fn len_u64(bytes: &[u8]) -> u64 {
    u64::try_from(bytes.len()).unwrap_or(u64::MAX)
}

/// The map behind [`MemoryObjectStore`].
type MemoryMap = HashMap<Digest, (ObjectMeta, Arc<[u8]>)>;

/// An [`ObjectStore`] that keeps objects in memory.
#[derive(Debug, Default)]
pub struct MemoryObjectStore {
    objects: Mutex<MemoryMap>,
}

impl MemoryObjectStore {
    /// Creates an empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the number of distinct objects stored.
    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// Reports whether the store holds no objects.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, MemoryMap> {
        // Every critical section leaves the map consistent, so a poisoned
        // lock is safe to keep using.
        self.objects.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl ObjectStore for MemoryObjectStore {
    fn put(&self, media_type: &MediaType, bytes: &[u8]) -> Result<PutOutcome, ObjectError> {
        let digest = Digest::of(bytes);
        let mut objects = self.lock();
        if let Some((meta, _)) = objects.get(&digest) {
            return Ok(PutOutcome {
                meta: meta.clone(),
                created: false,
            });
        }
        let meta = ObjectMeta {
            digest,
            media_type: media_type.clone(),
            size: len_u64(bytes),
        };
        objects.insert(digest, (meta.clone(), Arc::from(bytes)));
        Ok(PutOutcome {
            meta,
            created: true,
        })
    }

    fn get(&self, digest: &Digest) -> Result<Object, ObjectError> {
        let (meta, bytes) = self
            .lock()
            .get(digest)
            .cloned()
            .ok_or(ObjectError::NotFound(*digest))?;
        verify(&meta, &bytes)?;
        Ok(Object {
            meta,
            bytes: bytes.to_vec(),
        })
    }

    fn meta(&self, digest: &Digest) -> Result<ObjectMeta, ObjectError> {
        self.lock()
            .get(digest)
            .map(|(meta, _)| meta.clone())
            .ok_or(ObjectError::NotFound(*digest))
    }

    fn exists(&self, digest: &Digest) -> Result<bool, ObjectError> {
        Ok(self.lock().contains_key(digest))
    }
}

/// The first line of every object file written by [`FsObjectStore`].
const FILE_MAGIC: &str = "verona-object 1";

/// An [`ObjectStore`] that keeps one file per object under a root directory.
///
/// An object with digest `abcd…` lives at `<root>/ab/cd…`. Each file holds a
/// short header (a version line and the media type line) followed by the
/// payload bytes. Writes go to `<root>/tmp/` first, are synced, and are then
/// linked into place without replacing an existing file, so a crash leaves
/// either the whole object or none of it, plus at worst a stray temporary
/// file. The shard directory and the root are synced too, so the object's
/// directory entries are durable when `put` returns.
#[derive(Debug)]
pub struct FsObjectStore {
    root: PathBuf,
}

impl FsObjectStore {
    /// Opens a store rooted at `root`, creating the directory if needed.
    ///
    /// A newly created root is synced into its parent directory, so objects
    /// written to it stay reachable after a crash.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the root or its temporary directory cannot be
    /// created or synced.
    pub fn open(root: impl Into<PathBuf>) -> io::Result<Self> {
        let root = root.into();
        let created = !root.try_exists()?;
        fs::create_dir_all(staging_dir(&root))?;
        if created && let Some(parent) = root.parent().filter(|p| !p.as_os_str().is_empty()) {
            sync_dir(parent)?;
        }
        sync_dir(&root)?;
        Ok(Self { root })
    }

    /// Addresses an existing store without creating or syncing directories.
    /// Reading a missing object still returns the usual object-store error.
    #[must_use]
    pub fn existing(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Reads and verifies an existing object without initializing any store
    /// directories. Suits read-only clients such as the session inspector.
    ///
    /// # Errors
    ///
    /// As for [`ObjectStore::get`].
    pub fn read_existing(root: &Path, digest: &Digest) -> Result<Object, ObjectError> {
        Self::existing(root).get(digest)
    }

    /// Returns the root directory.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the path where the object with `digest` is stored.
    #[must_use]
    pub fn object_path(&self, digest: &Digest) -> PathBuf {
        let hex = digest.to_hex();
        let (shard, rest) = hex.split_at(2);
        self.root.join(shard).join(rest)
    }

    /// Creates a temporary file under `<root>/tmp/`, removed when the
    /// returned path is dropped.
    ///
    /// The name is random, and the file is created only if no file has that
    /// name; otherwise another name is tried. So a concurrent writer, in this
    /// process or another, never shares the file, and a file that a crashed
    /// writer left behind never blocks a write. The file has the permissions
    /// `File::create` would give it, and the object it becomes keeps them.
    fn temp_file(&self) -> io::Result<(File, TempPath)> {
        let temp = tempfile::Builder::new()
            .prefix("")
            .suffix(".tmp")
            .make_in(staging_dir(&self.root), |path| {
                OpenOptions::new().write(true).create_new(true).open(path)
            })?;
        Ok(temp.into_parts())
    }

    /// Opens an object file and parses its header, leaving the reader at the
    /// first payload byte.
    fn open_object(&self, digest: &Digest) -> Result<(ObjectMeta, BufReader<File>), ObjectError> {
        let file = match File::open(self.object_path(digest)) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(ObjectError::NotFound(*digest));
            }
            Err(err) => return Err(err.into()),
        };
        let file_len = file.metadata()?.len();
        let mut reader = BufReader::new(file);
        let malformed = |reason: &str| ObjectError::Corrupt {
            digest: *digest,
            corruption: Corruption::Malformed(reason.to_owned()),
        };
        let mut header_len = 0u64;
        let mut read_line = |reader: &mut BufReader<File>| -> Result<String, ObjectError> {
            let mut line = Vec::new();
            // Header lines are bounded by the media type limit; cap the read
            // so a damaged file cannot make us buffer the whole payload
            // looking for a newline.
            let limit = u64::try_from(MediaType::MAX_LEN + 1).unwrap_or(u64::MAX);
            let n = reader.by_ref().take(limit).read_until(b'\n', &mut line)?;
            header_len += u64::try_from(n).unwrap_or(u64::MAX);
            if line.pop() != Some(b'\n') {
                return Err(malformed("unterminated header line"));
            }
            String::from_utf8(line).map_err(|_| malformed("header is not UTF-8"))
        };
        if read_line(&mut reader)? != FILE_MAGIC {
            return Err(malformed("unknown header"));
        }
        let media_type =
            MediaType::new(read_line(&mut reader)?).map_err(|_| malformed("invalid media type"))?;
        let meta = ObjectMeta {
            digest: *digest,
            media_type,
            size: file_len.saturating_sub(header_len),
        };
        Ok((meta, reader))
    }

    /// Writes a new object file. Returns `false`, leaving the existing file
    /// alone, if another writer published the same digest first.
    fn write_new(
        &self,
        meta: &ObjectMeta,
        write_payload: impl FnOnce(&mut File) -> io::Result<()>,
    ) -> io::Result<bool> {
        let final_path = self.object_path(&meta.digest);
        let shard = final_path
            .parent()
            .ok_or_else(|| io::Error::other("object path has no parent"))?;
        fs::create_dir_all(shard)?;

        // Dropping `temp_path` removes the temporary file, however this ends.
        let (mut file, temp_path) = self.temp_file()?;
        writeln!(file, "{FILE_MAGIC}")?;
        writeln!(file, "{}", meta.media_type)?;
        write_payload(&mut file)?;
        file.sync_all()?;
        drop(file);
        // A hard link publishes the file atomically and, unlike a rename,
        // fails instead of replacing a file another writer published first.
        // That writer's metadata wins.
        match fs::hard_link(&temp_path, &final_path) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(err) => Err(err),
        }
    }
}

/// Syncs a directory so a rename into it survives a crash.
#[cfg(unix)]
fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

/// Directories cannot be opened for syncing on this platform.
#[cfg(not(unix))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "keeps the signature of the Unix version"
)]
fn sync_dir(_dir: &Path) -> io::Result<()> {
    Ok(())
}

impl ObjectStore for FsObjectStore {
    fn put(&self, media_type: &MediaType, bytes: &[u8]) -> Result<PutOutcome, ObjectError> {
        let digest = Digest::of(bytes);
        let outcome = match self.meta(&digest) {
            Ok(meta) => PutOutcome {
                meta,
                created: false,
            },
            Err(ObjectError::NotFound(_)) => {
                let meta = ObjectMeta {
                    digest,
                    media_type: media_type.clone(),
                    size: len_u64(bytes),
                };
                let created = self.write_new(&meta, |file| file.write_all(bytes))?;
                PutOutcome {
                    meta: if created { meta } else { self.meta(&digest)? },
                    created,
                }
            }
            Err(err) => return Err(err),
        };
        // Even an existing entry may have been linked by a writer that stopped
        // before it synced the directories. Make it safe to journal the digest.
        let path = self.object_path(&digest);
        sync_dir(
            path.parent()
                .ok_or_else(|| io::Error::other("object path has no parent"))?,
        )?;
        sync_dir(&self.root)?;
        Ok(outcome)
    }

    fn get(&self, digest: &Digest) -> Result<Object, ObjectError> {
        let (meta, mut reader) = self.open_object(digest)?;
        let mut bytes = Vec::with_capacity(usize::try_from(meta.size).unwrap_or(0));
        reader.read_to_end(&mut bytes)?;
        verify(&meta, &bytes)?;
        Ok(Object { meta, bytes })
    }

    fn meta(&self, digest: &Digest) -> Result<ObjectMeta, ObjectError> {
        self.open_object(digest).map(|(meta, _)| meta)
    }

    fn exists(&self, digest: &Digest) -> Result<bool, ObjectError> {
        Ok(self.object_path(digest).try_exists()?)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    /// A fresh directory under the system temp dir, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        #[expect(
            clippy::disallowed_methods,
            reason = "the time only makes the test directory's name unique"
        )]
        fn new() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "verona-objects-test-{}-{nanos}-{n}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Deterministic pseudo-random bytes (xorshift), so large-blob tests do
    /// not compress or repeat trivially.
    fn noise(len: usize) -> Vec<u8> {
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut out = Vec::with_capacity(len + 8);
        while out.len() < len {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            out.extend_from_slice(&state.to_le_bytes());
        }
        out.truncate(len);
        out
    }

    fn each_store(test: impl Fn(&dyn ObjectStore)) {
        test(&MemoryObjectStore::new());
        let dir = TempDir::new();
        test(&FsObjectStore::open(dir.0.join("objects")).unwrap());
    }

    #[test]
    fn digest_is_blake3_of_bytes() {
        let digest = Digest::of(b"hello");
        assert_eq!(digest.as_bytes(), blake3::hash(b"hello").as_bytes());
        assert_eq!(
            digest.to_string(),
            "ea8f163db38682925e4491c5e58d4bb3506ef8c14eb78a86e908c5624a67200f"
        );
    }

    #[test]
    fn digest_parses_and_serializes_as_hex() {
        let digest = Digest::of(b"x");
        assert_eq!(digest.to_string().parse::<Digest>().unwrap(), digest);
        let json = serde_json::to_string(&digest).unwrap();
        assert_eq!(json, format!("\"{digest}\""));
        assert_eq!(serde_json::from_str::<Digest>(&json).unwrap(), digest);
        assert!("abc".parse::<Digest>().is_err());
        assert!(digest.to_string().to_uppercase().parse::<Digest>().is_err());
    }

    #[test]
    fn media_type_validation() {
        assert!(MediaType::new("text/plain").is_ok());
        assert!(MediaType::new("application/vnd.verona+json; v=1").is_ok());
        assert!(MediaType::new("text").is_err());
        assert!(MediaType::new("text/").is_err());
        assert!(MediaType::new("/plain").is_err());
        assert!(MediaType::new("text/plain\nx").is_err());
        assert!(MediaType::new("").is_err());
        let longest = format!("text/plain; x={}", "a".repeat(MediaType::MAX_LEN - 14));
        assert_eq!(longest.len(), MediaType::MAX_LEN);
        assert!(MediaType::new(longest).is_ok());
        let too_long = format!("text/plain; x={}", "a".repeat(MediaType::MAX_LEN));
        assert!(MediaType::new(too_long).is_err());
        assert_eq!(MediaType::JSON.as_str(), "application/json");
        assert!(MediaType::new(MediaType::TEXT_UTF8.as_str()).is_ok());
    }

    #[test]
    fn put_get_round_trip_records_metadata() {
        each_store(|store| {
            let put = store.put(&MediaType::TEXT_UTF8, b"hello").unwrap();
            assert!(put.created);
            assert_eq!(put.meta.digest, Digest::of(b"hello"));
            assert_eq!(put.meta.media_type, MediaType::TEXT_UTF8);
            assert_eq!(put.meta.size, 5);

            let object = store.get(&put.meta.digest).unwrap();
            assert_eq!(object.bytes, b"hello");
            assert_eq!(object.meta, put.meta);
            assert_eq!(store.meta(&put.meta.digest).unwrap(), put.meta);
        });
    }

    #[test]
    fn longest_media_type_round_trips() {
        let media_type = MediaType::new(format!(
            "text/plain; x={}",
            "a".repeat(MediaType::MAX_LEN - 14)
        ))
        .unwrap();
        each_store(|store| {
            let put = store.put(&media_type, b"long header").unwrap();
            assert_eq!(
                store.get(&put.meta.digest).unwrap().meta.media_type,
                media_type
            );
            assert!(!store.put(&media_type, b"long header").unwrap().created);
        });
    }

    #[test]
    fn empty_object_round_trips() {
        each_store(|store| {
            let put = store.put(&MediaType::OCTET_STREAM, b"").unwrap();
            assert_eq!(put.meta.size, 0);
            assert_eq!(store.get(&put.meta.digest).unwrap().bytes, Vec::<u8>::new());
        });
    }

    #[test]
    fn identical_bytes_are_stored_once() {
        each_store(|store| {
            let first = store.put(&MediaType::JSON, b"{}").unwrap();
            let second = store.put(&MediaType::OCTET_STREAM, b"{}").unwrap();
            assert!(first.created);
            assert!(!second.created);
            // The first put decides the metadata.
            assert_eq!(second.meta, first.meta);
            assert_eq!(second.meta.media_type, MediaType::JSON);

            let other = store.put(&MediaType::JSON, b"[]").unwrap();
            assert!(other.created);
            assert_ne!(other.meta.digest, first.meta.digest);
        });
    }

    #[test]
    fn memory_store_keeps_one_copy() {
        let store = MemoryObjectStore::new();
        assert!(store.is_empty());
        for _ in 0..3 {
            store.put(&MediaType::OCTET_STREAM, b"same").unwrap();
        }
        assert_eq!(store.len(), 1);
    }

    #[test]
    fn fs_store_keeps_one_file() {
        let dir = TempDir::new();
        let store = FsObjectStore::open(&dir.0).unwrap();
        let mut digest = None;
        for _ in 0..3 {
            digest = Some(
                store
                    .put(&MediaType::OCTET_STREAM, b"same")
                    .unwrap()
                    .meta
                    .digest,
            );
        }
        let path = store.object_path(&digest.unwrap());
        let shard = path.parent().unwrap();
        assert_eq!(fs::read_dir(shard).unwrap().count(), 1);
        assert_eq!(fs::read_dir(staging_dir(&dir.0)).unwrap().count(), 0);
    }

    #[test]
    fn a_stray_temporary_file_neither_blocks_a_write_nor_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsObjectStore::open(dir.path()).unwrap();
        // What a writer that crashed before removing its temporary file
        // leaves behind, here under a name built from this process's id.
        let stray = staging_dir(dir.path()).join(format!("{}-0.tmp", std::process::id()));
        fs::write(&stray, b"left behind").unwrap();
        for bytes in [&b"one"[..], b"two", b"three"] {
            let digest = store
                .put(&MediaType::OCTET_STREAM, bytes)
                .unwrap()
                .meta
                .digest;
            assert_eq!(store.get(&digest).unwrap().bytes, bytes);
        }
        let left: Vec<_> = fs::read_dir(staging_dir(dir.path()))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(left, [stray]);
    }

    #[cfg(unix)]
    #[test]
    fn an_object_file_has_the_permissions_of_a_created_file() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let store = FsObjectStore::open(dir.path()).unwrap();
        let digest = store
            .put(&MediaType::OCTET_STREAM, b"mode")
            .unwrap()
            .meta
            .digest;
        let created = dir.path().join("created");
        File::create(&created).unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode();
        // Not the owner-only mode a `tempfile` file is created with.
        assert_eq!(mode(&store.object_path(&digest)), mode(&created));
    }

    #[test]
    fn exists_and_not_found() {
        each_store(|store| {
            let missing = Digest::of(b"never stored");
            assert!(!store.exists(&missing).unwrap());
            assert!(matches!(store.get(&missing), Err(ObjectError::NotFound(d)) if d == missing));
            assert!(matches!(
                store.meta(&missing),
                Err(ObjectError::NotFound(_))
            ));

            let digest = store
                .put(&MediaType::OCTET_STREAM, b"here")
                .unwrap()
                .meta
                .digest;
            assert!(store.exists(&digest).unwrap());
        });
    }

    #[test]
    fn large_blob_round_trips() {
        let blob = noise(24 * 1024 * 1024 + 7);
        each_store(|store| {
            let put = store.put(&MediaType::OCTET_STREAM, &blob).unwrap();
            assert_eq!(put.meta.size, len_u64(&blob));
            let object = store.get(&put.meta.digest).unwrap();
            assert_eq!(object.bytes.len(), blob.len());
            assert!(object.bytes == blob);
        });
    }

    #[test]
    #[expect(
        clippy::exit,
        reason = "the test reruns itself as a child process that exits to simulate a crash"
    )]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test reruns itself as a child process and passes it the store root and phase in its environment"
    )]
    fn interrupted_large_write_can_be_reopened_and_retried() {
        use std::process::{Command, exit};

        const CHILD_ROOT: &str = "VERONA_TEST_INTERRUPTED_OBJECT_ROOT";
        const PHASE: &str = "VERONA_TEST_INTERRUPTED_OBJECT_PHASE";
        const STOPPED: i32 = 73;
        let bytes = noise(2 * 1024 * 1024 + 7);
        let digest = Digest::of(&bytes);
        if let Some(path) = std::env::var_os(CHILD_ROOT) {
            let store = FsObjectStore::open(path).unwrap();
            let meta = ObjectMeta {
                digest,
                media_type: MediaType::OCTET_STREAM,
                size: len_u64(&bytes),
            };
            let phase = std::env::var(PHASE).unwrap();
            let published = store
                .write_new(&meta, |file| {
                    let (first, rest) = bytes.split_at(bytes.len() / 2);
                    file.write_all(first)?;
                    if phase == "partial" {
                        exit(STOPPED);
                    }
                    file.write_all(rest)
                })
                .unwrap();
            assert!(published);
            // Stop after publication and before put's directory syncs.
            exit(STOPPED);
        }

        for phase in ["partial", "published"] {
            let root = tempfile::tempdir().unwrap();
            let store = FsObjectStore::open(root.path()).unwrap();
            let small = store.put(&MediaType::TEXT_UTF8, b"saved").unwrap().meta;
            let status = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "objects::tests::interrupted_large_write_can_be_reopened_and_retried",
                ])
                .env(CHILD_ROOT, root.path())
                .env(PHASE, phase)
                .status()
                .unwrap();
            assert_eq!(status.code(), Some(STOPPED));
            let reopened = FsObjectStore::open(root.path()).unwrap();
            if phase == "partial" {
                assert!(!reopened.exists(&digest).unwrap());
                assert!(matches!(
                    reopened.get(&digest),
                    Err(ObjectError::NotFound(_))
                ));
            } else {
                assert!(reopened.get(&digest).unwrap().bytes == bytes);
            }
            let retried = reopened.put(&MediaType::JSON, &bytes).unwrap();
            assert_eq!(retried.created, phase == "partial");
            let expected_type = if retried.created {
                MediaType::JSON
            } else {
                MediaType::OCTET_STREAM
            };
            assert_eq!(retried.meta.media_type, expected_type);
            assert!(reopened.get(&digest).unwrap().bytes == bytes);
            assert_eq!(reopened.get(&small.digest).unwrap().bytes, b"saved");
        }
    }

    #[test]
    fn memory_store_detects_corruption() {
        let store = MemoryObjectStore::new();
        let digest = store
            .put(&MediaType::OCTET_STREAM, b"payload")
            .unwrap()
            .meta
            .digest;
        {
            let mut objects = store.lock();
            let entry = objects.get_mut(&digest).unwrap();
            entry.1 = Arc::from(&b"PAYLOAD"[..]);
        }
        match store.get(&digest) {
            Err(ObjectError::Corrupt {
                digest: d,
                corruption: Corruption::DigestMismatch { actual },
            }) => {
                assert_eq!(d, digest);
                assert_eq!(actual, Digest::of(b"PAYLOAD"));
            }
            other => panic!("expected corruption, got {other:?}"),
        }
    }

    #[test]
    fn fs_store_detects_flipped_byte() {
        let dir = TempDir::new();
        let store = FsObjectStore::open(&dir.0).unwrap();
        let digest = store
            .put(&MediaType::TEXT_UTF8, b"payload")
            .unwrap()
            .meta
            .digest;
        let path = store.object_path(&digest);
        let mut raw = fs::read(&path).unwrap();
        let last = raw.len() - 1;
        raw[last] ^= 0x01;
        fs::write(&path, raw).unwrap();

        assert!(matches!(
            store.get(&digest),
            Err(ObjectError::Corrupt {
                corruption: Corruption::DigestMismatch { .. },
                ..
            })
        ));
        // Metadata and existence checks do not read the payload.
        assert!(store.exists(&digest).unwrap());
        assert_eq!(store.meta(&digest).unwrap().size, 7);
    }

    #[test]
    fn fs_store_detects_truncation() {
        let dir = TempDir::new();
        let store = FsObjectStore::open(&dir.0).unwrap();
        let digest = store
            .put(&MediaType::TEXT_UTF8, b"payload")
            .unwrap()
            .meta
            .digest;
        let path = store.object_path(&digest);
        let raw = fs::read(&path).unwrap();
        fs::write(&path, &raw[..raw.len() - 3]).unwrap();
        assert!(matches!(
            store.get(&digest),
            Err(ObjectError::Corrupt { .. })
        ));
    }

    #[test]
    fn fs_store_detects_malformed_header() {
        let dir = TempDir::new();
        let store = FsObjectStore::open(&dir.0).unwrap();
        let digest = store
            .put(&MediaType::TEXT_UTF8, b"payload")
            .unwrap()
            .meta
            .digest;
        fs::write(store.object_path(&digest), b"not an object").unwrap();
        assert!(matches!(
            store.get(&digest),
            Err(ObjectError::Corrupt {
                corruption: Corruption::Malformed(_),
                ..
            })
        ));
        // A put of the same bytes reports the damage instead of trusting it.
        assert!(matches!(
            store.put(&MediaType::TEXT_UTF8, b"payload"),
            Err(ObjectError::Corrupt { .. })
        ));
    }

    #[test]
    fn fs_store_reopens_with_existing_objects() {
        let dir = TempDir::new();
        let digest = FsObjectStore::open(&dir.0)
            .unwrap()
            .put(&MediaType::JSON, b"{\"a\":1}")
            .unwrap()
            .meta
            .digest;
        let reopened = FsObjectStore::open(&dir.0).unwrap();
        let object = reopened.get(&digest).unwrap();
        assert_eq!(object.bytes, b"{\"a\":1}");
        assert_eq!(object.meta.media_type, MediaType::JSON);
    }

    #[test]
    fn racing_puts_agree_on_the_first_metadata() {
        for _ in 0..20 {
            let dir = TempDir::new();
            let store = Arc::new(FsObjectStore::open(&dir.0).unwrap());
            let barrier = Arc::new(std::sync::Barrier::new(8));
            let handles: Vec<_> = (0..8)
                .map(|i| {
                    let store = Arc::clone(&store);
                    let barrier = Arc::clone(&barrier);
                    std::thread::spawn(move || {
                        let media_type =
                            MediaType::new(format!("application/x-writer-{i}")).unwrap();
                        barrier.wait();
                        store.put(&media_type, b"contested").unwrap()
                    })
                })
                .collect();
            let outcomes: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
            assert_eq!(outcomes.iter().filter(|o| o.created).count(), 1);
            let stored = store.meta(&Digest::of(b"contested")).unwrap();
            assert!(outcomes.iter().all(|o| o.meta == stored));
            assert_eq!(fs::read_dir(staging_dir(&dir.0)).unwrap().count(), 0);
        }
    }

    #[test]
    fn stores_are_usable_across_threads() {
        let dir = TempDir::new();
        let store: Arc<dyn ObjectStore> = Arc::new(FsObjectStore::open(&dir.0).unwrap());
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let store = Arc::clone(&store);
                std::thread::spawn(move || {
                    let shared = store.put(&MediaType::OCTET_STREAM, b"shared").unwrap();
                    let own = store
                        .put(&MediaType::OCTET_STREAM, format!("own {i}").as_bytes())
                        .unwrap();
                    (shared.meta.digest, own.meta.digest)
                })
            })
            .collect();
        for handle in handles {
            let (shared, own) = handle.join().unwrap();
            assert_eq!(store.get(&shared).unwrap().bytes, b"shared");
            assert!(store.get(&own).is_ok());
        }
    }
}
