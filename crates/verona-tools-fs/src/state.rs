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
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use verona_exec::env::ResolvedPath;
use verona_types::{Blake3Digest, LineNumber};

/// What a file looked like at one moment.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FileSnapshot {
    /// The modification time, when the file system reports one.
    pub modified: Option<SystemTime>,
    /// The size in bytes.
    pub len: u64,
    /// The BLAKE3 digest of the whole contents, the hash the object store
    /// names objects by.
    pub digest: Blake3Digest,
}

impl FileSnapshot {
    /// Takes a snapshot of a file from its whole contents and modification
    /// time.
    #[must_use]
    pub fn new(contents: &[u8], modified: Option<SystemTime>) -> Self {
        Self {
            modified,
            len: contents.len() as u64,
            digest: Blake3Digest::of(contents),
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
    /// Selected literal matches and context. Even a complete scan only
    /// shows a selection, which cannot authorize a whole-file overwrite.
    MatchWindows,
    /// Some lines of the file. A read that happens to return every line
    /// should be recorded as [`ReadRange::Full`].
    Lines {
        /// The first line returned, counted from 1.
        first: LineNumber,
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
/// of date. The messages are written for the model, and this is their one home.
/// `shown` is the file's display path
/// ([`Roots::display`](verona_exec::env::Roots::display)).
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum StaleFile {
    /// The file exists but was never read.
    #[error("{shown} has not been read yet. Read it before changing it.")]
    NotRead {
        /// The file, as the model sees it.
        shown: String,
    },
    /// The file's contents changed after it was last read.
    #[error(
        "{shown} has changed since it was last read, by the user or another process. Read it again before changing it."
    )]
    Modified {
        /// The file, as the model sees it.
        shown: String,
    },
    /// The file was deleted after it was last read.
    #[error("{shown} was deleted after it was last read.")]
    Deleted {
        /// The file, as the model sees it.
        shown: String,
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
/// Every spelling of a path that resolves to the same [`ResolvedPath`] has one
/// record. A symbolic link and the file it leads to are two paths and have two
/// records. The tracker is safe to share between threads.
#[derive(Debug, Default)]
pub struct FileStateTracker {
    records: Mutex<HashMap<ResolvedPath, ReadRecord>>,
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
    pub fn record_read(&self, path: &ResolvedPath, snapshot: FileSnapshot, range: ReadRange) {
        let mut records = self.lock();
        let range = match records.get(path) {
            Some(previous)
                if previous.range.is_full() && previous.snapshot.same_contents(&snapshot) =>
            {
                ReadRange::Full
            }
            _ => range,
        };
        records.insert(
            path.clone(),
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
    pub fn record_write(&self, path: &ResolvedPath, snapshot: FileSnapshot) {
        self.lock().insert(
            path.clone(),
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
    pub fn get(&self, path: &ResolvedPath) -> Option<ReadRecord> {
        self.lock().get(path).cloned()
    }

    /// Mark the observed revision stale without invalidating a newer read or write.
    pub fn mark_stale(&self, path: &ResolvedPath, observed: &FileSnapshot) {
        if let Some(record) = self.lock().get_mut(path)
            && record.snapshot == *observed
        {
            record.stale = true;
        }
    }

    /// Drops the record for `path`, returning it.
    pub fn forget(&self, path: &ResolvedPath) -> Option<ReadRecord> {
        self.lock().remove(path)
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
    /// `None` when it does not exist. An error names the file as `shown`, its
    /// display path.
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
        path: &ResolvedPath,
        shown: &str,
        current: Option<&FileSnapshot>,
    ) -> Result<WriteCheck, StaleFile> {
        let record = self.get(path);
        let shown = shown.to_owned();
        match (record, current) {
            (None, None) => Ok(WriteCheck::NewFile),
            (None, Some(_)) => Err(StaleFile::NotRead { shown }),
            (Some(_), None) => Err(StaleFile::Deleted { shown }),
            (Some(record), Some(current))
                if !record.stale && record.snapshot.same_contents(current) =>
            {
                Ok(WriteCheck::Unchanged(record))
            }
            (Some(_), Some(_)) => Err(StaleFile::Modified { shown }),
        }
    }

    /// Compares a file's current size and modification time with the record,
    /// without reading it. This is a cheap way to notice external changes;
    /// writes still go through [`check_write`](Self::check_write).
    #[must_use]
    pub fn check_metadata(
        &self,
        path: &ResolvedPath,
        modified: Option<SystemTime>,
        len: u64,
    ) -> Freshness {
        match self.lock().get(path) {
            None => Freshness::Untracked,
            Some(record) if !record.stale && record.snapshot.metadata_matches(modified, len) => {
                Freshness::Unchanged
            }
            Some(_) => Freshness::Changed,
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<ResolvedPath, ReadRecord>> {
        // The map stays consistent even if a holder panicked, since every
        // update is a single insert or remove.
        self.records.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::write::testing::resolved;

    fn at(seconds: u64) -> Option<SystemTime> {
        SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(seconds))
    }

    #[test]
    fn digests_are_blake3() {
        assert_eq!(
            FileSnapshot::new(b"", None).digest.to_string(),
            "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
        );
        assert_ne!(
            FileSnapshot::new(b"a", None).digest,
            FileSnapshot::new(b"b", None).digest
        );
    }

    #[test]
    fn unread_file_cannot_be_written() {
        let tracker = FileStateTracker::new();
        let path = &resolved("/work/src/lib.rs");
        let current = FileSnapshot::new(b"fn main() {}\n", at(10));
        assert_eq!(
            tracker.check_write(path, "a.rs", Some(&current)),
            Err(StaleFile::NotRead {
                shown: "a.rs".to_owned()
            })
        );
    }

    #[test]
    fn new_file_can_be_written() {
        let tracker = FileStateTracker::new();
        assert_eq!(
            tracker.check_write(&resolved("/work/new.rs"), "new.rs", None),
            Ok(WriteCheck::NewFile)
        );
    }

    #[test]
    fn unchanged_file_can_be_written() {
        let tracker = FileStateTracker::new();
        let path = &resolved("/work/src/lib.rs");
        let snapshot = FileSnapshot::new(b"one\ntwo\n", at(10));
        tracker.record_read(path, snapshot.clone(), ReadRange::Full);
        let Ok(WriteCheck::Unchanged(record)) = tracker.check_write(path, "a.rs", Some(&snapshot))
        else {
            panic!("an unchanged file should pass");
        };
        assert_eq!(record.range, ReadRange::Full);
        assert_eq!(record.origin, RecordOrigin::Read);
    }

    #[test]
    fn stale_file_is_detected() {
        let tracker = FileStateTracker::new();
        let path = &resolved("/work/src/lib.rs");
        tracker.record_read(
            path,
            FileSnapshot::new(b"one\ntwo\n", at(10)),
            ReadRange::Full,
        );

        // Someone else changes the file: same size, new contents.
        let current = FileSnapshot::new(b"one\nTWO\n", at(20));
        assert_eq!(
            tracker.check_write(path, "a.rs", Some(&current)),
            Err(StaleFile::Modified {
                shown: "a.rs".to_owned()
            })
        );
        assert_eq!(
            tracker.check_metadata(path, current.modified, current.len),
            Freshness::Changed
        );

        // Even with the old modification time, the digest gives it away.
        let sneaky = FileSnapshot::new(b"one\nTWO\n", at(10));
        assert!(tracker.check_write(path, "a.rs", Some(&sneaky)).is_err());
    }

    #[test]
    fn touched_but_unchanged_file_is_not_stale() {
        let tracker = FileStateTracker::new();
        let path = &resolved("/work/a.txt");
        tracker.record_read(path, FileSnapshot::new(b"same", at(10)), ReadRange::Full);
        let touched = FileSnapshot::new(b"same", at(99));
        assert!(matches!(
            tracker.check_write(path, "a.rs", Some(&touched)),
            Ok(WriteCheck::Unchanged(_))
        ));
    }

    #[test]
    fn deleted_file_is_detected() {
        let tracker = FileStateTracker::new();
        let path = &resolved("/work/a.txt");
        tracker.record_read(path, FileSnapshot::new(b"x", at(10)), ReadRange::Full);
        assert_eq!(
            tracker.check_write(path, "a.rs", None),
            Err(StaleFile::Deleted {
                shown: "a.rs".to_owned()
            })
        );
    }

    #[test]
    fn own_write_keeps_the_file_fresh() {
        let tracker = FileStateTracker::new();
        let path = &resolved("/work/a.txt");
        tracker.record_read(
            path,
            FileSnapshot::new(b"old", at(10)),
            ReadRange::Lines {
                first: LineNumber::FIRST,
                count: 1,
            },
        );
        let written = FileSnapshot::new(b"new", at(11));
        tracker.record_write(path, written.clone());
        let Ok(WriteCheck::Unchanged(record)) = tracker.check_write(path, "a.rs", Some(&written))
        else {
            panic!("the agent's own write should be fresh");
        };
        assert_eq!(record.origin, RecordOrigin::Write);
        assert!(record.range.is_full());
    }

    #[test]
    fn partial_reread_keeps_a_full_read() {
        let tracker = FileStateTracker::new();
        let path = &resolved("/work/a.txt");
        let snapshot = FileSnapshot::new(b"1\n2\n3\n", at(10));
        let partial = ReadRange::Lines {
            first: LineNumber::FIRST.saturating_add(1),
            count: 1,
        };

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
        let path = &resolved("/work/a.txt");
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
            &resolved("/work/./src//lib.rs"),
            FileSnapshot::new(b"x", None),
            ReadRange::Full,
        );
        assert!(tracker.get(&resolved("/work/src/lib.rs")).is_some());
        assert_eq!(tracker.len(), 1);
        assert!(tracker.forget(&resolved("/work/src/lib.rs/")).is_some());
        assert!(tracker.is_empty());
    }

    #[test]
    fn every_spelling_that_resolves_to_a_path_has_its_one_record() {
        let tracker = FileStateTracker::new();
        let snapshot = FileSnapshot::new(b"x", None);
        tracker.record_read(&resolved("src/lib.rs"), snapshot.clone(), ReadRange::Full);
        for spelled in ["/work/src/lib.rs", "./src/../src/lib.rs", "src//lib.rs"] {
            let path = resolved(spelled);
            assert!(tracker.get(&path).is_some(), "{spelled}");
            tracker.record_write(&path, snapshot.clone());
            assert_eq!(tracker.len(), 1, "{spelled}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_link_and_its_target_have_two_records() {
        use std::path::Path;
        use verona_exec::env::Environment as _;

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("target"), "x").unwrap();
        std::os::unix::fs::symlink("target", dir.path().join("link")).unwrap();
        let env = verona_exec::local::LocalEnvironment::new(dir.path()).unwrap();
        let [target, link] = ["target", "link"].map(|name| env.resolve(Path::new(name)).unwrap());

        let tracker = FileStateTracker::new();
        tracker.record_read(&link, FileSnapshot::new(b"x", None), ReadRange::Full);
        assert!(tracker.get(&link).is_some());
        assert!(tracker.get(&target).is_none());
    }

    #[test]
    fn tracker_is_shareable() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<FileStateTracker>();
    }
}
