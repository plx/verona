//! Read tracking for the file tools.
//!
//! Owned by #63 (file access layer: encodings, binary detection, ignore
//! rules, read tracking).
//!
//! A [`FileStateTracker`] remembers, for each path, what the agent last saw
//! of the file: its modification time, size and content digest, and which
//! part was read. Tools that change files ask it first
//! ([`FileStateTracker::check_write`]), so that an edit is refused when the
//! agent never read the file or the file changed after it was read.
//!
//! The tracker does no I/O. Tools read files through their execution
//! environment and hand it a [`FileSnapshot`] of what they read.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

/// A BLAKE3 digest of a file's contents, the same hash the object store
/// uses.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct ContentDigest([u8; 32]);

impl ContentDigest {
    /// Hashes `bytes`.
    #[must_use]
    pub fn of(bytes: &[u8]) -> Self {
        Self(*blake3::hash(bytes).as_bytes())
    }

    /// Wraps a digest computed elsewhere.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// The raw digest.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Display for ContentDigest {
    /// Formats the digest as 64 lowercase hex digits.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

impl fmt::Debug for ContentDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ContentDigest({self})")
    }
}

/// What a file looked like at one moment.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FileSnapshot {
    /// The modification time, when the file system reports one.
    pub modified: Option<SystemTime>,
    /// The size in bytes.
    pub len: u64,
    /// A digest of the whole contents.
    pub digest: ContentDigest,
}

impl FileSnapshot {
    /// Takes a snapshot of a file from its whole contents and modification
    /// time.
    #[must_use]
    pub fn new(contents: &[u8], modified: Option<SystemTime>) -> Self {
        Self {
            modified,
            len: contents.len() as u64,
            digest: ContentDigest::of(contents),
        }
    }

    /// Whether two snapshots have the same contents, whatever their
    /// modification times.
    #[must_use]
    pub fn same_contents(&self, other: &Self) -> bool {
        self.len == other.len && self.digest == other.digest
    }

    /// Whether a file's current metadata matches this snapshot. Equal
    /// metadata makes an unchanged file likely but does not prove it, since
    /// modification times can be coarse; compare digests to be sure.
    #[must_use]
    pub fn metadata_matches(&self, modified: Option<SystemTime>, len: u64) -> bool {
        self.len == len && self.modified == modified
    }
}

/// Which part of a file a read returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ReadRange {
    /// The whole file.
    Full,
    /// A paged or rendered document view. It does not authorize a whole-file overwrite.
    DocumentView,
    /// Some lines of the file. A read that happens to return every line
    /// should be recorded as [`ReadRange::Full`].
    Lines {
        /// The first line returned, counted from 1.
        first: usize,
        /// How many lines were returned.
        count: usize,
    },
}

impl ReadRange {
    /// Whether the whole file was read.
    #[must_use]
    pub const fn is_full(self) -> bool {
        matches!(self, Self::Full)
    }
}

/// How the agent came to know a file's contents.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RecordOrigin {
    /// A tool read the file.
    Read,
    /// A tool wrote the file, so the agent knows the whole contents.
    Write,
}

/// What the agent last saw of a file.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ReadRecord {
    /// The file as it was then.
    pub snapshot: FileSnapshot,
    /// Which part the agent saw.
    pub range: ReadRange,
    /// Whether that came from a read or a write.
    pub origin: RecordOrigin,
    /// An external content change has been confirmed since this observation.
    pub stale: bool,
}

/// The result of a successful [`FileStateTracker::check_write`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WriteCheck {
    /// The file does not exist and was never read, so writing creates it.
    NewFile,
    /// The file is unchanged since the agent last saw it. The record says
    /// whether it saw the whole file, which a tool replacing the whole file
    /// may want to require.
    Unchanged(ReadRecord),
}

/// Why a write was refused: the agent's view of the file is missing or out
/// of date. The messages are written for the model.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum StaleFile {
    /// The file exists but was never read.
    #[error("{} has not been read yet. Read it before changing it.", path.display())]
    NotRead {
        /// The file.
        path: PathBuf,
    },
    /// The file's contents changed after it was last read.
    #[error(
        "{} has changed since it was last read, by the user or another process. Read it again before changing it.",
        path.display()
    )]
    Modified {
        /// The file.
        path: PathBuf,
    },
    /// The file was deleted after it was last read.
    #[error("{} was deleted after it was last read.", path.display())]
    Deleted {
        /// The file.
        path: PathBuf,
    },
}

/// Whether a file's metadata still matches what the agent last saw, from
/// [`FileStateTracker::check_metadata`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Freshness {
    /// The agent has not read or written the file.
    Untracked,
    /// The size and modification time are as recorded, so the file is
    /// probably unchanged.
    Unchanged,
    /// The size or modification time differs from the record.
    Changed,
}

/// Remembers what the agent last read or wrote of each file, so that tools
/// can refuse to change a file the agent has not seen as it is now.
///
/// Paths are compared as given, after removing `.` components and repeated
/// separators, so callers should pass the same absolute, resolved path for
/// the same file. The tracker is safe to share between threads.
#[derive(Debug, Default)]
pub struct FileStateTracker {
    records: Mutex<HashMap<PathBuf, ReadRecord>>,
}

impl FileStateTracker {
    /// Creates an empty tracker.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records that a tool read `range` of the file at `path`, which looked
    /// like `snapshot`.
    ///
    /// A partial read of a file whose contents the agent already saw whole
    /// keeps the record whole, so reading a few lines again does not undo an
    /// earlier full read.
    pub fn record_read(&self, path: &Path, snapshot: FileSnapshot, range: ReadRange) {
        let mut records = self.lock();
        let key = key(path);
        let range = match records.get(&key) {
            Some(previous)
                if previous.range.is_full() && previous.snapshot.same_contents(&snapshot) =>
            {
                ReadRange::Full
            }
            _ => range,
        };
        records.insert(
            key,
            ReadRecord {
                snapshot,
                range,
                origin: RecordOrigin::Read,
                stale: false,
            },
        );
    }

    /// Records that a tool wrote the file at `path`, leaving it as
    /// `snapshot`. The agent knows the whole of what it wrote, so a later
    /// edit needs no fresh read.
    pub fn record_write(&self, path: &Path, snapshot: FileSnapshot) {
        self.lock().insert(
            key(path),
            ReadRecord {
                snapshot,
                range: ReadRange::Full,
                origin: RecordOrigin::Write,
                stale: false,
            },
        );
    }

    /// The record for `path`, if the agent has read or written it.
    #[must_use]
    pub fn get(&self, path: &Path) -> Option<ReadRecord> {
        self.lock().get(&key(path)).cloned()
    }

    /// Mark the observed revision stale without invalidating a newer read or write.
    pub fn mark_stale(&self, path: &Path, observed: &FileSnapshot) {
        if let Some(record) = self.lock().get_mut(&key(path))
            && record.snapshot == *observed
        {
            record.stale = true;
        }
    }

    /// Drops the record for `path`, returning it.
    pub fn forget(&self, path: &Path) -> Option<ReadRecord> {
        self.lock().remove(&key(path))
    }

    /// Drops every record.
    pub fn clear(&self) {
        self.lock().clear();
    }

    /// How many files are tracked.
    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// Whether no files are tracked.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    /// Checks that the agent may write the file at `path`, given what the
    /// file is now: `current` is a snapshot of its present contents, or
    /// `None` when it does not exist.
    ///
    /// The check compares contents, not modification times, so a file that
    /// was touched but not changed still passes.
    ///
    /// # Errors
    ///
    /// Fails when the file exists but was never read, when its contents
    /// differ from the last read or write, or when it was read and has since
    /// been deleted.
    pub fn check_write(
        &self,
        path: &Path,
        current: Option<&FileSnapshot>,
    ) -> Result<WriteCheck, StaleFile> {
        let record = self.get(path);
        let path = path.to_path_buf();
        match (record, current) {
            (None, None) => Ok(WriteCheck::NewFile),
            (None, Some(_)) => Err(StaleFile::NotRead { path }),
            (Some(_), None) => Err(StaleFile::Deleted { path }),
            (Some(record), Some(current))
                if !record.stale && record.snapshot.same_contents(current) =>
            {
                Ok(WriteCheck::Unchanged(record))
            }
            (Some(_), Some(_)) => Err(StaleFile::Modified { path }),
        }
    }

    /// Compares a file's current size and modification time with the record,
    /// without reading it. This is a cheap way to notice external changes;
    /// writes still go through [`check_write`](Self::check_write).
    #[must_use]
    pub fn check_metadata(&self, path: &Path, modified: Option<SystemTime>, len: u64) -> Freshness {
        match self.lock().get(&key(path)) {
            None => Freshness::Untracked,
            Some(record) if !record.stale && record.snapshot.metadata_matches(modified, len) => {
                Freshness::Unchanged
            }
            Some(_) => Freshness::Changed,
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<PathBuf, ReadRecord>> {
        // The map stays consistent even if a holder panicked, since every
        // update is a single insert or remove.
        self.records.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The map key for a path: its components, which drops `.` components and
/// repeated or trailing separators.
fn key(path: &Path) -> PathBuf {
    path.components().collect()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn at(seconds: u64) -> Option<SystemTime> {
        SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(seconds))
    }

    #[test]
    fn digests_are_blake3() {
        assert_eq!(
            ContentDigest::of(b"").to_string(),
            "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
        );
        assert_ne!(ContentDigest::of(b"a"), ContentDigest::of(b"b"));
    }

    #[test]
    fn unread_file_cannot_be_written() {
        let tracker = FileStateTracker::new();
        let path = Path::new("/work/src/lib.rs");
        let current = FileSnapshot::new(b"fn main() {}\n", at(10));
        assert_eq!(
            tracker.check_write(path, Some(&current)),
            Err(StaleFile::NotRead {
                path: path.to_path_buf()
            })
        );
    }

    #[test]
    fn new_file_can_be_written() {
        let tracker = FileStateTracker::new();
        assert_eq!(
            tracker.check_write(Path::new("/work/new.rs"), None),
            Ok(WriteCheck::NewFile)
        );
    }

    #[test]
    fn unchanged_file_can_be_written() {
        let tracker = FileStateTracker::new();
        let path = Path::new("/work/src/lib.rs");
        let snapshot = FileSnapshot::new(b"one\ntwo\n", at(10));
        tracker.record_read(path, snapshot.clone(), ReadRange::Full);
        let Ok(WriteCheck::Unchanged(record)) = tracker.check_write(path, Some(&snapshot)) else {
            panic!("an unchanged file should pass");
        };
        assert_eq!(record.range, ReadRange::Full);
        assert_eq!(record.origin, RecordOrigin::Read);
    }

    #[test]
    fn stale_file_is_detected() {
        let tracker = FileStateTracker::new();
        let path = Path::new("/work/src/lib.rs");
        tracker.record_read(
            path,
            FileSnapshot::new(b"one\ntwo\n", at(10)),
            ReadRange::Full,
        );

        // Someone else changes the file: same size, new contents.
        let current = FileSnapshot::new(b"one\nTWO\n", at(20));
        assert_eq!(
            tracker.check_write(path, Some(&current)),
            Err(StaleFile::Modified {
                path: path.to_path_buf()
            })
        );
        assert_eq!(
            tracker.check_metadata(path, current.modified, current.len),
            Freshness::Changed
        );

        // Even with the old modification time, the digest gives it away.
        let sneaky = FileSnapshot::new(b"one\nTWO\n", at(10));
        assert!(tracker.check_write(path, Some(&sneaky)).is_err());
    }

    #[test]
    fn touched_but_unchanged_file_is_not_stale() {
        let tracker = FileStateTracker::new();
        let path = Path::new("/work/a.txt");
        tracker.record_read(path, FileSnapshot::new(b"same", at(10)), ReadRange::Full);
        let touched = FileSnapshot::new(b"same", at(99));
        assert!(matches!(
            tracker.check_write(path, Some(&touched)),
            Ok(WriteCheck::Unchanged(_))
        ));
    }

    #[test]
    fn deleted_file_is_detected() {
        let tracker = FileStateTracker::new();
        let path = Path::new("/work/a.txt");
        tracker.record_read(path, FileSnapshot::new(b"x", at(10)), ReadRange::Full);
        assert_eq!(
            tracker.check_write(path, None),
            Err(StaleFile::Deleted {
                path: path.to_path_buf()
            })
        );
    }

    #[test]
    fn own_write_keeps_the_file_fresh() {
        let tracker = FileStateTracker::new();
        let path = Path::new("/work/a.txt");
        tracker.record_read(
            path,
            FileSnapshot::new(b"old", at(10)),
            ReadRange::Lines { first: 1, count: 1 },
        );
        let written = FileSnapshot::new(b"new", at(11));
        tracker.record_write(path, written.clone());
        let Ok(WriteCheck::Unchanged(record)) = tracker.check_write(path, Some(&written)) else {
            panic!("the agent's own write should be fresh");
        };
        assert_eq!(record.origin, RecordOrigin::Write);
        assert!(record.range.is_full());
    }

    #[test]
    fn partial_reread_keeps_a_full_read() {
        let tracker = FileStateTracker::new();
        let path = Path::new("/work/a.txt");
        let snapshot = FileSnapshot::new(b"1\n2\n3\n", at(10));
        let partial = ReadRange::Lines { first: 2, count: 1 };

        tracker.record_read(path, snapshot.clone(), ReadRange::Full);
        tracker.record_read(path, snapshot.clone(), partial);
        assert_eq!(
            tracker.get(path).map(|record| record.range),
            Some(ReadRange::Full)
        );

        // Once the contents change, a partial read is only partial.
        let changed = FileSnapshot::new(b"1\n2\n3\n4\n", at(11));
        tracker.record_read(path, changed, partial);
        assert_eq!(tracker.get(path).map(|record| record.range), Some(partial));
    }

    #[test]
    fn metadata_check() {
        let tracker = FileStateTracker::new();
        let path = Path::new("/work/a.txt");
        assert_eq!(
            tracker.check_metadata(path, at(10), 3),
            Freshness::Untracked
        );
        tracker.record_read(path, FileSnapshot::new(b"abc", at(10)), ReadRange::Full);
        assert_eq!(
            tracker.check_metadata(path, at(10), 3),
            Freshness::Unchanged
        );
        assert_eq!(tracker.check_metadata(path, at(11), 3), Freshness::Changed);
        assert_eq!(tracker.check_metadata(path, at(10), 4), Freshness::Changed);
    }

    #[test]
    fn paths_are_lightly_normalized() {
        let tracker = FileStateTracker::new();
        tracker.record_read(
            Path::new("/work/./src//lib.rs"),
            FileSnapshot::new(b"x", None),
            ReadRange::Full,
        );
        assert!(tracker.get(Path::new("/work/src/lib.rs")).is_some());
        assert_eq!(tracker.len(), 1);
        assert!(tracker.forget(Path::new("/work/src/lib.rs/")).is_some());
        assert!(tracker.is_empty());
    }

    #[test]
    fn tracker_is_shareable() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<FileStateTracker>();
    }
}
