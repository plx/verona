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
use serde::{Deserialize, Serialize};
use verona_exec::env::{EnvError, Environment, FileKind, ResolvedPath};
use verona_types::Blake3Digest;

use crate::state::{FileSnapshot, FileStateTracker};

/// The observed change to a workspace file the model has read: what the
/// file watch reports, and what a `file_changed` notice from `verona-prompt`
/// tells the model. Observing a change does not change the file.
///
/// Changes serialize in snake case, `created`, `modified` and `removed`. A
/// notice renders that name into model-visible text, and recorded notices
/// keep it, so the names stay as they are.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileChange {
    /// The file exists again after it was missing, as when a removed file
    /// reappears.
    Created,
    /// The contents differ from the recorded read.
    Modified,
    /// The file disappeared.
    Removed,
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
    rearm: bool,
}

#[derive(Debug, Default)]
struct Signals {
    /// Each watched file, and where the read policy said that it leads.
    watched: BTreeMap<ResolvedPath, PathBuf>,
    dirty: BTreeSet<ResolvedPath>,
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
                .filter(|(file, target)| {
                    paths.is_none_or(|paths| {
                        paths.is_empty()
                            || paths
                                .iter()
                                .any(|path| file.starts_with(path) || target.starts_with(path))
                    })
                })
                .map(|(file, _)| file.clone()),
        );
    }
}

/// Native watches attach to directory entries. Compare identity when a directory
/// is replaced under the same spelling, and rearm unconditionally after a new read.
#[derive(Debug, PartialEq, Eq)]
struct DirectoryId {
    #[cfg(unix)]
    device_inode: (u64, u64),
    created: Option<std::time::SystemTime>,
}

impl DirectoryId {
    async fn at(path: &Path) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt as _;
        // absent-ok: a directory that cannot be looked at gets no watch, and
        // its files are checked by content instead.
        let metadata = tokio::fs::metadata(path).await.ok()?;
        metadata.is_dir().then(|| Self {
            #[cfg(unix)]
            device_inode: (metadata.dev(), metadata.ino()),
            created: metadata.created().ok(),
        })
    }
}

struct Native {
    watcher: Option<RecommendedWatcher>,
    directories: BTreeMap<PathBuf, DirectoryId>,
}

impl Native {
    fn forget(&mut self, path: &Path) {
        if self.directories.remove(path).is_some()
            && let Some(watcher) = &mut self.watcher
        {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "a watch that is already gone is no failure, and `ensure` covers the gap with a check of the content"
            )]
            let _ = watcher.unwatch(path);
        }
    }

    /// Return true when a content check is needed to cover a gap in observation.
    async fn ensure(&mut self, path: &Path, rearm: bool) -> bool {
        let Some(id) = DirectoryId::at(path).await else {
            self.forget(path);
            return true;
        };
        if !rearm && self.directories.get(path) == Some(&id) {
            return false;
        }
        self.forget(path);
        if self
            .watcher
            .as_mut()
            .is_some_and(|w| w.watch(path, RecursiveMode::NonRecursive).is_ok())
        {
            self.directories.insert(path.to_owned(), id);
        }
        true
    }
}

/// Tracks only the files enrolled by one session. Own writes update an existing
/// baseline. The caller supplies the local execution environment and current
/// read permission when collecting changes.
pub struct FileWatch {
    tracker: Arc<FileStateTracker>,
    native: Native,
    files: BTreeMap<ResolvedPath, Observed>,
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
        let sink = Arc::clone(&signals);
        let watcher = notify::recommended_watcher(move |event| {
            sink.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .receive(&event);
        })
        .ok();
        Self {
            tracker,
            native: Native {
                watcher,
                directories: BTreeMap::new(),
            },
            files: BTreeMap::new(),
            signals,
        }
    }

    /// Enroll a successful read or reset the baseline after the session's own write
    /// to an already enrolled path. The tracker supplies the bytes actually observed.
    pub fn observe(&mut self, path: &ResolvedPath, read: bool) {
        if !read && !self.files.contains_key(path) {
            return;
        }
        let Some(record) = self.tracker.get(path) else {
            return;
        };
        let mut signals = self.signals.lock().unwrap_or_else(PoisonError::into_inner);
        // Cover the interval between completing the read and registering the watcher.
        signals.dirty.insert(path.clone());
        self.files.insert(
            path.clone(),
            Observed {
                checked_modified: record.snapshot.modified,
                snapshot: record.snapshot,
                seen: Seen::Original,
                rearm: true,
            },
        );
    }

    /// Record the session's own successful unlink of a watched file.
    /// A later external recreation still produces a creation notice.
    pub fn observe_removal(&mut self, path: &ResolvedPath) {
        if let Some(file) = self.files.get_mut(path) {
            file.seen = Seen::Missing;
            file.rearm = true;
        }
    }

    /// Whether no file has been enrolled.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Return newly observed changes in path order. Reads use the environment's
    /// confinement. The policy callback supplies the authorized physical target
    /// for each logical path and returns `None` when the path cannot be read.
    pub async fn changes(
        &mut self,
        env: &dyn Environment,
        authorized_target: impl Fn(&Path) -> Option<PathBuf>,
    ) -> Vec<(ResolvedPath, FileChange)> {
        let mut directories = BTreeMap::new();
        let mut targets = BTreeMap::new();
        let mut hints = {
            let mut signals = self.signals.lock().unwrap_or_else(PoisonError::into_inner);
            for (path, observed) in &mut self.files {
                let Some(target) = authorized_target(path).filter(|p| env.roots().contains(p))
                else {
                    observed.rearm = true;
                    continue;
                };
                let rearm = std::mem::take(&mut observed.rearm);
                if signals.watched.get(path) != Some(&target) || rearm {
                    signals.dirty.insert(path.clone());
                }
                for dir in [path.parent(), target.parent()].into_iter().flatten() {
                    *directories.entry(dir.to_owned()).or_insert(false) |= rearm;
                }
                targets.insert(path.clone(), target);
            }
            signals.watched.clone_from(&targets);
            std::mem::take(&mut signals.dirty)
        };
        // Rearm shared parents before sampling any file. A gap on a directory
        // requires reconciliation of every logical path that depends on it.
        let obsolete: Vec<_> = self
            .native
            .directories
            .keys()
            .filter(|dir| !directories.contains_key(*dir))
            .cloned()
            .collect();
        for dir in obsolete {
            self.native.forget(&dir);
        }
        let mut gaps = BTreeSet::new();
        for (dir, rearm) in directories {
            if self.native.ensure(&dir, rearm).await {
                gaps.insert(dir);
            }
        }
        let mut changed = Vec::new();
        for (path, target) in targets {
            let Some(observed) = self.files.get_mut(&path) else {
                continue;
            };
            let verify = hints.remove(&path)
                || [path.parent(), target.parent()]
                    .into_iter()
                    .flatten()
                    .any(|dir| gaps.contains(dir));
            let current = match env.metadata(&target).await {
                Err(EnvError::NotFound { .. }) => Seen::Missing,
                // absent-ok: nothing is known of the file now, and the next
                // check looks again.
                Err(_) => continue,
                Ok(metadata)
                    if metadata.kind != FileKind::File || metadata.len != observed.snapshot.len =>
                {
                    Seen::Changed
                }
                Ok(_) if observed.seen == Seen::Changed => Seen::Changed,
                Ok(metadata)
                    if observed.seen == Seen::Original
                        && !verify
                        && observed.checked_modified == metadata.modified =>
                {
                    continue;
                }
                Ok(metadata) => {
                    let cap = usize::try_from(observed.snapshot.len)
                        .unwrap_or(usize::MAX)
                        .saturating_add(1);
                    match env.read_prefix(&target, cap).await {
                        Ok(bytes) if Blake3Digest::of(&bytes) == observed.snapshot.digest => {
                            observed.checked_modified = metadata.modified;
                            Seen::Original
                        }
                        Ok(_) => Seen::Changed,
                        Err(EnvError::NotFound { .. }) => Seen::Missing,
                        // absent-ok: as above, the next check looks again.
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
                self.tracker.mark_stale(&path, &observed.snapshot);
                changed.push((path, event));
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{ReadRange, StaleFile};
    use crate::write::testing::resolved;
    use proptest::prelude::*;
    use std::{fs, time::Duration};
    use verona_exec::local::LocalEnvironment;

    #[test]
    fn changes_keep_their_snake_case_names() {
        for (change, name) in [
            (FileChange::Created, "created"),
            (FileChange::Modified, "modified"),
            (FileChange::Removed, "removed"),
        ] {
            let json = serde_json::to_value(change).expect("serializes");
            assert_eq!(json, serde_json::Value::from(name));
            assert_eq!(
                serde_json::from_value::<FileChange>(json).expect("parses"),
                change
            );
        }
    }

    fn physical(path: &Path) -> PathBuf {
        fs::canonicalize(path).unwrap_or_else(|_| path.to_owned())
    }

    /// A watched file in a temporary root, removed on drop.
    struct Fixture {
        root: tempfile::TempDir,
        env: LocalEnvironment,
        tracker: Arc<FileStateTracker>,
        watch: FileWatch,
        path: ResolvedPath,
    }
    impl Fixture {
        fn new() -> Self {
            let root = tempfile::tempdir().expect("temporary root");
            let env = LocalEnvironment::new(root.path()).unwrap();
            let path = env.resolve(Path::new("seen")).unwrap();
            let tracker = Arc::new(FileStateTracker::new());
            let watch = FileWatch::new(Arc::clone(&tracker));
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
                .changes(&self.env, |p| Some(physical(p)))
                .await
                .into_iter()
                .map(|(_, change)| change)
                .collect()
        }
    }

    #[tokio::test]
    async fn an_own_removal_is_quiet_and_external_recreation_is_reported() {
        let mut f = Fixture::new();
        f.enroll(b"observed", true).await;
        assert_eq!(f.changes().await, []);
        fs::remove_file(&f.path).unwrap();
        f.tracker.forget(&f.path);
        f.watch.observe_removal(&f.path);
        assert_eq!(f.changes().await, []);
        fs::write(&f.path, "new").unwrap();
        assert_eq!(f.changes().await, [FileChange::Created]);
    }

    #[tokio::test]
    async fn edits_and_atomic_replacements_stay_stale_until_reread() {
        let mut f = Fixture::new();
        f.enroll(b"before", true).await;
        assert_eq!(f.changes().await, []);
        let replacement = f.root.path().join("replacement");
        fs::write(&replacement, b"after").unwrap();
        fs::rename(replacement, &f.path).unwrap();
        assert_eq!(f.changes().await, [FileChange::Modified]);
        assert_eq!(f.changes().await, []);
        fs::write(&f.path, b"before").unwrap();
        let original = FileSnapshot::new(b"before", None);
        assert!(matches!(
            f.tracker.check_write(&f.path, "file", Some(&original)),
            Err(StaleFile::Modified { .. })
        ));
        f.enroll(b"before", true).await;
        assert!(
            f.tracker
                .check_write(&f.path, "file", Some(&original))
                .is_ok()
        );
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
        let target = f.path.clone();
        expect_native_edit(&mut f, &target).await;
    }

    async fn expect_native_edit(f: &mut Fixture, target: &Path) {
        let before = fs::metadata(target).unwrap().modified().unwrap();
        fs::write(target, b"bbbb").unwrap();
        fs::File::options()
            .write(true)
            .open(target)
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

    #[cfg(unix)]
    #[tokio::test]
    async fn physical_target_events_reach_the_logical_path_across_directories() {
        use std::os::unix::fs::symlink;
        let mut f = Fixture::new();
        let data = f.root.path().join("data");
        let links = f.root.path().join("links");
        fs::create_dir(&data).unwrap();
        fs::create_dir(&links).unwrap();
        let target = data.join("file");
        f.path = f.env.resolve(Path::new("links/file")).unwrap();
        symlink(&target, &f.path).unwrap();
        f.enroll(b"aaaa", true).await;
        assert_eq!(f.changes().await, []);
        expect_native_edit(&mut f, &target).await;
        assert!(f.tracker.get(&f.path).unwrap().stale);
    }

    #[tokio::test]
    async fn watches_the_new_directory_after_its_parent_entry_is_replaced() {
        let mut f = Fixture::new();
        let parent = f.root.path().join("watched");
        fs::create_dir(&parent).unwrap();
        f.path = f.env.resolve(Path::new("watched/file")).unwrap();
        f.enroll(b"aaaa", true).await;
        assert_eq!(f.changes().await, []);
        fs::rename(&parent, f.root.path().join("old")).unwrap();
        assert_eq!(f.changes().await, [FileChange::Removed]);
        fs::create_dir(&parent).unwrap();
        f.enroll(b"aaaa", true).await;
        assert_eq!(f.changes().await, []);
        let file = f.path.clone();
        expect_native_edit(&mut f, &file).await;
    }

    #[tokio::test]
    async fn old_observer_does_not_invalidate_another_sessions_new_read() {
        let mut f = Fixture::new();
        f.enroll(b"first", true).await;
        let mut other = FileWatch::new(Arc::clone(&f.tracker));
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
        assert!(
            f.tracker
                .check_write(&f.path, "file", Some(&latest))
                .is_ok()
        );
        assert_eq!(other.changes(&f.env, |p| Some(physical(p))).await, []);
    }

    #[tokio::test]
    async fn permission_changes_and_unseen_files_do_not_emit_notices() {
        let mut f = Fixture::new();
        f.enroll(b"old", false).await;
        assert!(f.watch.is_empty());
        f.enroll(b"old", true).await;
        fs::write(&f.path, b"updated externally").unwrap();
        assert_eq!(f.watch.changes(&f.env, |_| None).await, []);
        assert!(!f.tracker.get(&f.path).unwrap().stale);
        fs::write(f.root.path().join("unseen"), b"anything").unwrap();
        assert_eq!(f.changes().await, [FileChange::Modified]);
    }

    proptest! {
        #[test]
        fn events_only_mark_previously_observed_paths(
            names in proptest::collection::btree_set("[a-c]/[a-z]{1,3}",0..20),
            events in proptest::collection::vec("[a-g]",0..8)
        ) {
            let mut signals=Signals { watched:names.iter().map(|name| (resolved(name),resolved(name).into_path_buf())).collect(), ..Signals::default() };
            let mut expected=BTreeSet::new();
            for path in events {
                let p=resolved(&path).into_path_buf();
                expected.extend(signals.watched.keys().filter(|item| item.starts_with(&p)).cloned());
                signals.receive(&Ok(Event::new(EventKind::Any).add_path(p)));
                prop_assert_eq!(&signals.dirty,&expected);
            }
        }
    }
}
