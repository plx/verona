//! Session-local change detection for files the model has read (#174).
//!
//! Watch parent directories so atomic replacements remain visible. Native notifications
//! are hints. Reconcile them against the recorded bytes at tool and invocation boundaries.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};

use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use verona_exec::env::{EnvError, Environment, FileKind};

use crate::state::{ContentDigest, FileSnapshot, FileStateTracker};

/// The change to a previously read workspace file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileChange {
    /// The contents differ from the recorded read.
    Modified,
    /// The file disappeared.
    Removed,
    /// A removed file reappeared.
    Created,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Seen {
    Original,
    Changed,
    Missing,
}

#[derive(Debug)]
struct Observed {
    snapshot: FileSnapshot,
    checked_modified: Option<std::time::SystemTime>,
    seen: Seen,
}

#[derive(Debug, Default)]
struct Signals {
    watched: BTreeSet<PathBuf>,
    dirty: BTreeSet<PathBuf>,
}

impl Signals {
    fn receive(&mut self, event: &notify::Result<Event>) {
        let paths = match event {
            Ok(event) if event.need_rescan() => None,
            Ok(event) if matches!(event.kind, EventKind::Access(_)) => return,
            Ok(event) => Some(event.paths.as_slice()),
            Err(_) => None,
        };
        self.dirty.extend(
            self.watched
                .iter()
                .filter(|file| {
                    paths.is_none_or(|paths| {
                        paths.is_empty() || paths.iter().any(|path| file.starts_with(path))
                    })
                })
                .cloned(),
        );
    }
}

/// Tracks only the files enrolled by one session. Own writes update an existing
/// baseline. The caller supplies the local execution environment and current
/// read permission when collecting changes.
pub struct FileWatch {
    tracker: Arc<FileStateTracker>,
    watcher: Option<RecommendedWatcher>,
    directories: BTreeSet<PathBuf>,
    files: BTreeMap<PathBuf, Observed>,
    signals: Arc<Mutex<Signals>>,
}

impl std::fmt::Debug for FileWatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileWatch")
            .field("files", &self.files.len())
            .finish_non_exhaustive()
    }
}

impl FileWatch {
    /// Create an empty local monitor. Metadata reconciliation remains available
    /// when the host has exhausted native watcher resources.
    #[must_use]
    pub fn new(tracker: Arc<FileStateTracker>) -> Self {
        let signals = Arc::new(Mutex::new(Signals::default()));
        let sink = signals.clone();
        let watcher = notify::recommended_watcher(move |event| {
            sink.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .receive(&event);
        })
        .ok();
        Self {
            tracker,
            watcher,
            directories: BTreeSet::new(),
            files: BTreeMap::new(),
            signals,
        }
    }

    /// Enroll a successful read or reset the baseline after the session's own write
    /// to an already enrolled path. The tracker supplies the bytes actually observed.
    pub fn observe(&mut self, path: &Path, read: bool) {
        if !read && !self.files.contains_key(path) {
            return;
        }
        let Some(record) = self.tracker.get(path) else {
            return;
        };
        if let Some(parent) = path.parent()
            && !self.directories.contains(parent)
            && self
                .watcher
                .as_mut()
                .is_some_and(|watcher| watcher.watch(parent, RecursiveMode::NonRecursive).is_ok())
        {
            self.directories.insert(parent.to_owned());
        }
        let mut signals = self.signals.lock().unwrap_or_else(PoisonError::into_inner);
        signals.watched.insert(path.to_owned());
        // Cover the interval between completing the read and registering the watcher.
        signals.dirty.insert(path.to_owned());
        self.files.insert(
            path.to_owned(),
            Observed {
                checked_modified: record.snapshot.modified,
                snapshot: record.snapshot,
                seen: Seen::Original,
            },
        );
    }

    /// Whether no file has been enrolled.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Return newly observed changes in path order. Reads use the environment's
    /// confinement, and only paths allowed by the current policy are inspected.
    pub async fn changes(
        &mut self,
        env: &dyn Environment,
        allows: impl Fn(&Path) -> bool,
    ) -> Vec<(PathBuf, FileChange)> {
        let hints = std::mem::take(
            &mut self
                .signals
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .dirty,
        );
        let mut changed = Vec::new();
        for (path, observed) in &mut self.files {
            if !allows(path) {
                if hints.contains(path) {
                    self.signals
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .dirty
                        .insert(path.clone());
                }
                continue;
            }
            let current = match env.metadata(path).await {
                Err(EnvError::NotFound { .. }) => Seen::Missing,
                Err(_) => continue,
                Ok(metadata)
                    if metadata.kind != FileKind::File || metadata.len != observed.snapshot.len =>
                {
                    Seen::Changed
                }
                Ok(_) if observed.seen == Seen::Changed => Seen::Changed,
                Ok(metadata)
                    if observed.seen == Seen::Original
                        && !hints.contains(path)
                        && observed.checked_modified == metadata.modified =>
                {
                    continue;
                }
                Ok(metadata) => {
                    let cap = usize::try_from(observed.snapshot.len)
                        .unwrap_or(usize::MAX)
                        .saturating_add(1);
                    match env.read_prefix(path, cap).await {
                        Ok(bytes) if ContentDigest::of(&bytes) == observed.snapshot.digest => {
                            observed.checked_modified = metadata.modified;
                            Seen::Original
                        }
                        Ok(_) => Seen::Changed,
                        Err(EnvError::NotFound { .. }) => Seen::Missing,
                        Err(_) => continue,
                    }
                }
            };
            let event = match (observed.seen, current) {
                (Seen::Original, Seen::Changed) => Some(FileChange::Modified),
                (Seen::Original | Seen::Changed, Seen::Missing) => Some(FileChange::Removed),
                (Seen::Missing, Seen::Changed | Seen::Original) => Some(FileChange::Created),
                _ => None,
            };
            observed.seen = current;
            if let Some(event) = event {
                self.tracker.mark_stale(path, &observed.snapshot);
                changed.push((path.clone(), event));
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{ReadRange, StaleFile};
    use proptest::prelude::*;
    use std::{
        fs,
        sync::atomic::{AtomicU64, Ordering},
        time::Duration,
    };
    use verona_exec::local::LocalEnvironment;

    struct Fixture {
        root: PathBuf,
        env: LocalEnvironment,
        tracker: Arc<FileStateTracker>,
        watch: FileWatch,
        path: PathBuf,
    }
    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let root = std::env::temp_dir().join(format!(
                "verona-watch-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&root).expect("temporary root");
            let env = LocalEnvironment::new(&root).unwrap();
            let path = env.resolve(Path::new("seen")).unwrap();
            let tracker = Arc::new(FileStateTracker::new());
            let watch = FileWatch::new(tracker.clone());
            Self {
                root,
                env,
                tracker,
                watch,
                path,
            }
        }
        async fn enroll(&mut self, content: &[u8], read: bool) {
            fs::write(&self.path, content).unwrap();
            let snapshot = FileSnapshot::new(
                content,
                self.env.metadata(&self.path).await.unwrap().modified,
            );
            if read {
                self.tracker
                    .record_read(&self.path, snapshot, ReadRange::Full);
            } else {
                self.tracker.record_write(&self.path, snapshot);
            }
            self.watch.observe(&self.path, read);
        }
        async fn changes(&mut self) -> Vec<FileChange> {
            self.watch
                .changes(&self.env, |_| true)
                .await
                .into_iter()
                .map(|(_, change)| change)
                .collect()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[tokio::test]
    async fn edits_and_atomic_replacements_stay_stale_until_reread() {
        let mut f = Fixture::new();
        f.enroll(b"before", true).await;
        assert_eq!(f.changes().await, []);
        let replacement = f.root.join("replacement");
        fs::write(&replacement, b"after").unwrap();
        fs::rename(replacement, &f.path).unwrap();
        assert_eq!(f.changes().await, [FileChange::Modified]);
        assert_eq!(f.changes().await, []);
        fs::write(&f.path, b"before").unwrap();
        let original = FileSnapshot::new(b"before", None);
        assert!(matches!(
            f.tracker.check_write(&f.path, Some(&original)),
            Err(StaleFile::Modified { .. })
        ));
        f.enroll(b"before", true).await;
        assert!(f.tracker.check_write(&f.path, Some(&original)).is_ok());
        f.enroll(b"own write", false).await;
        assert_eq!(f.changes().await, []);
        fs::remove_file(&f.path).unwrap();
        assert_eq!(f.changes().await, [FileChange::Removed]);
        assert_eq!(f.changes().await, []);
        fs::write(&f.path, b"returned").unwrap();
        assert_eq!(f.changes().await, [FileChange::Created]);
    }

    #[tokio::test]
    async fn native_hint_finds_same_length_content_with_restored_modification_time() {
        let mut f = Fixture::new();
        f.enroll(b"aaaa", true).await;
        assert_eq!(f.changes().await, []);
        let before = fs::metadata(&f.path).unwrap().modified().unwrap();
        fs::write(&f.path, b"bbbb").unwrap();
        fs::File::options()
            .write(true)
            .open(&f.path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(before))
            .unwrap();
        let observed = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let events = f.changes().await;
                if !events.is_empty() {
                    break events;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("native change delivered");
        assert_eq!(observed, [FileChange::Modified]);
    }

    #[tokio::test]
    async fn old_observer_does_not_invalidate_another_sessions_new_read() {
        let mut f = Fixture::new();
        f.enroll(b"first", true).await;
        let mut other = FileWatch::new(f.tracker.clone());
        fs::write(&f.path, b"longer revision").unwrap();
        let latest = FileSnapshot::new(
            b"longer revision",
            f.env.metadata(&f.path).await.unwrap().modified,
        );
        f.tracker
            .record_read(&f.path, latest.clone(), ReadRange::Full);
        assert!(other.is_empty());
        other.observe(&f.path, true);
        assert_eq!(f.changes().await, [FileChange::Modified]);
        assert!(f.tracker.check_write(&f.path, Some(&latest)).is_ok());
        assert_eq!(other.changes(&f.env, |_| true).await, []);
    }

    #[tokio::test]
    async fn permission_changes_and_unseen_files_do_not_emit_notices() {
        let mut f = Fixture::new();
        f.enroll(b"old", false).await;
        assert!(f.watch.is_empty());
        f.enroll(b"old", true).await;
        fs::write(&f.path, b"updated externally").unwrap();
        assert_eq!(f.watch.changes(&f.env, |_| false).await, []);
        assert!(!f.tracker.get(&f.path).unwrap().stale);
        fs::write(f.root.join("unseen"), b"anything").unwrap();
        assert_eq!(f.changes().await, [FileChange::Modified]);
    }

    proptest! {
        #[test]
        fn events_only_mark_previously_observed_paths(
            names in proptest::collection::btree_set("[a-c]/[a-z]{1,3}",0..20),
            events in proptest::collection::vec("[a-g]",0..8)
        ) {
            let mut signals=Signals { watched:names.iter().map(PathBuf::from).collect(), ..Signals::default() };
            let mut expected=BTreeSet::new();
            for path in events {
                let p=PathBuf::from(path);
                expected.extend(signals.watched.iter().filter(|item| item.starts_with(&p)).cloned());
                signals.receive(&Ok(Event::new(EventKind::Any).add_path(p)));
                prop_assert_eq!(&signals.dirty,&expected);
            }
        }
    }
}
