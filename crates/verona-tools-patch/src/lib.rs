//! Codex-format patches for a Verona execution environment (#175).
//!
//! Parse a patch before authorizing its paths, including rename destinations.
//! Application rechecks the current target and the session's read record before
//! each mutation. Completed operations survive later errors, as in Codex.
//!
//! Every path also goes through the check the other file tools make
//! ([`PathVisibility::refuse`]), at every hop of its symbolic-link resolution. A
//! patch that would add, change, move or delete a path the model may not see
//! is refused before any file changes, and the host's authorization cannot
//! lift that (#745).

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

use verona_exec::env::{EnvError, Environment, FileKind, ResolvedPath};
use verona_tools_fs::{
    state::{FileSnapshot, FileStateTracker, ReadRange, WriteCheck},
    text,
    visibility::{AgentAccess, PathVisibility},
};
use verona_types::ByteSize;

pub mod selection;
pub mod tool;

mod file_update;
mod parser;
mod seek_sequence;
mod streaming_parser;
mod text_file;

use parser::Hunk;

/// The largest patch text, and the largest file a patch reads or writes, in
/// bytes.
const MAX_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, PartialEq)]
struct ApplyPatchArgs {
    patch: String,
    hunks: Vec<Hunk>,
    environment_id: Option<String>,
}

/// A parsed patch with its file operations in source order.
#[derive(Debug)]
pub struct Patch(ApplyPatchArgs);

/// One path that a host must authorize before permitting a patch.
#[derive(Debug)]
pub struct PlannedPath<'a> {
    /// Original spelling, available to path-based tool rules.
    pub given: &'a Path,
    /// Absolute, normalized spelling inside the environment.
    pub absolute: ResolvedPath,
    /// Outermost ancestor that an earlier hunk will unlink, if any.
    pub removed_ancestor: Option<PathBuf>,
}

/// The physical target of a patch path: where it leads with every symbolic
/// link followed.
///
/// A host authorizes a patch by its spellings and their physical targets.
/// The two are different types, so they cannot be passed in each other's
/// place. Only [`Environment::physical_path`], during application, and
/// [`PatchAccess::new`](tool::PatchAccess::new), from the paths the host
/// checked, make one.
///
/// It is not the environment's
/// [`PhysicalPath`](verona_exec::env::PhysicalPath), which says where a path
/// leads now. The host's side of the comparison comes from its own path policy,
/// and a file that an earlier hunk makes room for does not lead anywhere yet.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Physical(PathBuf);

impl Physical {
    /// Where `path` leads in `env`, with every symbolic link followed.
    async fn of(env: &dyn Environment, path: &Path) -> Result<Self, EnvError> {
        env.physical_path(path)
            .await
            .map(|target| Self(target.into_path_buf()))
    }

    /// The physical path.
    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for Physical {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

/// A filesystem mutation that completed, including those preceding a failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    /// A file was created or its contents replaced.
    Written(PathBuf),
    /// A file entry was unlinked.
    Removed(PathBuf),
}

/// The reason the patch stopped and the mutations already committed.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct Failure {
    /// A diagnostic naming the failing path or input.
    pub message: String,
    /// Completed filesystem mutations in execution order.
    pub completed: Vec<Change>,
}

impl Patch {
    /// Parse one Codex patch, including its optional environment selector.
    ///
    /// # Errors
    /// Rejects oversized input, an empty patch, and malformed markers or hunks.
    pub fn parse(input: &str) -> Result<Self, Failure> {
        let fail = |message| Failure {
            message,
            completed: Vec::new(),
        };
        if input.len() > MAX_BYTES {
            return Err(fail(format!(
                "patch exceeds the {} limit",
                ByteSize::from_len(MAX_BYTES)
            )));
        }
        let parsed = parser::parse_patch(input).map_err(|e| fail(e.to_string()))?;
        if parsed.hunks.is_empty() {
            return Err(fail("No files were modified.".into()));
        }
        Ok(Self(parsed))
    }

    /// Normalized patch text with any compatibility heredoc wrapper removed.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0.patch
    }

    /// Every source and destination, before workspace resolution, in patch order.
    pub fn paths(&self) -> impl Iterator<Item = &Path> {
        self.0.hunks.iter().flat_map(|hunk| {
            let (source, dest) = hunk.paths();
            std::iter::once(source).chain(dest)
        })
    }

    /// Resolve each source and destination before dispatch, accounting for earlier unlinks.
    ///
    /// # Errors
    /// Returns an environment error if a supplied path is outside the allowed roots.
    pub fn plan_paths(&self, env: &dyn Environment) -> Result<Vec<PlannedPath<'_>>, EnvError> {
        let mut removed = BTreeSet::new();
        let mut paths = Vec::new();
        for hunk in &self.0.hunks {
            let (source, dest) = hunk.paths();
            for given in std::iter::once(source).chain(dest) {
                let absolute = env.resolve(given)?;
                let removed_ancestor = absolute
                    .ancestors()
                    .skip(1)
                    .filter(|a| removed.contains(*a))
                    .last()
                    .map(Path::to_owned);
                paths.push(PlannedPath {
                    given,
                    absolute,
                    removed_ancestor,
                });
            }
            if matches!(hunk, Hunk::DeleteFile { .. }) || dest.is_some_and(|d| d != source) {
                removed.insert(env.resolve(source)?);
            }
        }
        Ok(paths)
    }

    /// Apply this patch through the environment and shared file tracker.
    ///
    /// The host's policy receives both the spelling in the patch and its
    /// physical target. All paths are authorized before starting, then checked
    /// again when used. Existing files must match the last recorded read.
    /// A whole-file overwrite or deletion requires a full read. A contextual
    /// update preserves the extent of a partial read. A path that
    /// [`PathVisibility::default`] hides is refused; use
    /// [`apply_with_visibility`](Self::apply_with_visibility) for another
    /// filter.
    ///
    /// An update decodes the file as the edit tool does and writes it back in
    /// the same encoding and byte order mark, including when it moves the
    /// file. Lines the patch does not change keep their bytes. An added file
    /// is UTF-8.
    ///
    /// # Errors
    /// Returns the failing operation and every completed mutation. Files are
    /// written atomically individually. A subsequent failing hunk leaves
    /// earlier successful changes and their tracker records in place.
    pub async fn apply(
        &self,
        env: &dyn Environment,
        files: &FileStateTracker,
        allows: impl Fn(&Path, &Physical) -> bool + Send + Sync,
    ) -> Result<Vec<Change>, Failure> {
        self.apply_with_visibility(env, files, &PathVisibility::default(), allows)
            .await
    }

    /// [`apply`](Self::apply), refusing the paths that `visibility` hides, the
    /// way the other file tools do.
    ///
    /// # Errors
    /// As for [`apply`](Self::apply). A hidden path stops the patch before
    /// any file changes, since every path is checked before the first
    /// mutation.
    pub async fn apply_with_visibility(
        &self,
        env: &dyn Environment,
        files: &FileStateTracker,
        visibility: &PathVisibility,
        allows: impl Fn(&Path, &Physical) -> bool + Send + Sync,
    ) -> Result<Vec<Change>, Failure> {
        let mut apply = Applier {
            env,
            files,
            visibility,
            allows,
            completed: Vec::new(),
        };
        let result = apply.run(self).await;
        match result {
            Ok(()) => Ok(apply.completed),
            Err(message) => Err(Failure {
                message,
                completed: apply.completed,
            }),
        }
    }
}

struct Current {
    given: PathBuf,
    path: ResolvedPath,
    physical: Physical,
    contents: Option<Vec<u8>>,
    seen: ReadRange,
}

struct Applier<'a, F> {
    env: &'a dyn Environment,
    files: &'a FileStateTracker,
    visibility: &'a PathVisibility,
    allows: F,
    completed: Vec<Change>,
}

impl<F: Fn(&Path, &Physical) -> bool + Send + Sync> Applier<'_, F> {
    /// Refuses `path`, the resolved spelling of `given`, when the model may
    /// not see it.
    async fn refuse_hidden(&self, given: &Path, path: &Path) -> Result<(), String> {
        self.visibility
            .refuse(
                self.env,
                path,
                false,
                &given.display().to_string(),
                AgentAccess::Write,
            )
            .await
            .map_err(|e| e.to_string())
    }

    async fn resolve(&self, given: &Path) -> Result<(ResolvedPath, Physical), String> {
        let path = self
            .env
            .resolve(given)
            .map_err(|e| e.describe(self.env.roots()))?;
        self.refuse_hidden(given, &path).await?;
        let physical = Physical::of(self.env, &path)
            .await
            .map_err(|e| e.describe(self.env.roots()))?;
        if !(self.allows)(given, &physical) {
            return Err(format!("Permission denied for {}", given.display()));
        }
        Ok((path, physical))
    }

    async fn current(&self, given: &Path, whole: bool) -> Result<Current, String> {
        let (path, physical) = self.resolve(given).await?;
        let current = match self.env.metadata(&path).await {
            Ok(m) => {
                if m.kind != FileKind::File || m.len > MAX_BYTES as u64 {
                    return Err(format!(
                        "{} must be a regular file of at most {}",
                        given.display(),
                        ByteSize::from_len(MAX_BYTES)
                    ));
                }
                let bytes = self
                    .env
                    .read_prefix(&path, MAX_BYTES + 1)
                    .await
                    .map_err(|e| e.describe(self.env.roots()))?;
                if bytes.len() > MAX_BYTES {
                    return Err(format!(
                        "{} exceeds {}",
                        given.display(),
                        ByteSize::from_len(MAX_BYTES)
                    ));
                }
                let snapshot = FileSnapshot::new(&bytes, m.modified);
                Some((bytes, snapshot))
            }
            Err(e) if e.is_not_found() => None,
            Err(e) => return Err(e.describe(self.env.roots())),
        };
        let check = self
            .files
            .check_write(
                &path,
                &self.env.roots().display(&path),
                current.as_ref().map(|(_, s)| s),
            )
            .map_err(|e| e.to_string())?;
        let seen = match check {
            WriteCheck::NewFile => ReadRange::Full,
            WriteCheck::Unchanged(r) if !whole || r.range.is_full() => r.range,
            WriteCheck::Unchanged(_) => {
                return Err(format!(
                    "Read all of {} before replacing or removing it",
                    given.display()
                ));
            }
        };
        Ok(Current {
            given: given.to_owned(),
            path,
            physical,
            contents: current.map(|(bytes, _)| bytes),
            seen,
        })
    }

    async fn recheck(&self, original: &Current) -> Result<(), String> {
        let latest = self.current(&original.given, false).await?;
        if latest.physical != original.physical || latest.contents != original.contents {
            return Err(format!(
                "{} changed while applying the patch",
                original.given.display()
            ));
        }
        Ok(())
    }

    async fn write(
        &mut self,
        current: &Current,
        bytes: &[u8],
        seen: ReadRange,
        move_source: Option<&Current>,
    ) -> Result<(), String> {
        if bytes.len() > MAX_BYTES {
            return Err(format!(
                "patched file exceeds {}",
                ByteSize::from_len(MAX_BYTES)
            ));
        }
        self.recheck(current).await?;
        if let Some(source) = move_source {
            self.recheck(source).await?;
        }
        self.env
            .write_atomic(current.physical.as_path(), bytes)
            .await
            .map_err(|e| e.describe(self.env.roots()))?;
        let modified = self
            .env
            .metadata(current.physical.as_path())
            .await
            // absent-ok: without a modification time the record still holds the
            // digest, which is what write checks compare.
            .ok()
            .and_then(|m| m.modified);
        let snapshot = FileSnapshot::new(bytes, modified);
        if seen.is_full() {
            self.files.record_write(&current.path, snapshot);
        } else {
            self.files.record_read(&current.path, snapshot, seen);
        }
        self.completed
            .push(Change::Written(current.path.to_path_buf()));
        Ok(())
    }

    async fn remove(&mut self, target: &Current) -> Result<(), String> {
        self.recheck(target).await?;
        self.env
            .remove_file(&target.path)
            .await
            .map_err(|e| e.describe(self.env.roots()))?;
        self.files.forget(&target.path);
        self.completed
            .push(Change::Removed(target.path.to_path_buf()));
        Ok(())
    }

    async fn preflight(&self, planned: &PlannedPath<'_>) -> Result<(), String> {
        let given = planned.given;
        let path = &planned.absolute;
        // A preceding unlink can turn a file (or a symlink to one) into a
        // directory. In that case the future target is relative to the real
        // parent of the unlinked entry, independent of its old link target.
        if let Some(ancestor) = &planned.removed_ancestor
            && matches!(
                self.env.physical_path(path).await,
                Err(EnvError::NotADirectory { .. })
            )
            && let Some(parent) = ancestor.parent()
        {
            let physical_parent = Physical::of(self.env, parent)
                .await
                .map_err(|e| e.describe(self.env.roots()))?;
            let suffix = path.strip_prefix(parent).map_err(|e| e.to_string())?;
            let projected = Physical(physical_parent.0.join(suffix));
            self.refuse_hidden(given, path).await?;
            self.refuse_hidden(given, projected.as_path()).await?;
            if !(self.allows)(given, &projected) {
                return Err(format!("Permission denied for {}", given.display()));
            }
            self.files
                .check_write(path, &self.env.roots().display(path), None)
                .map_err(|e| e.to_string())?;
            return Ok(());
        }
        self.current(given, false).await.map(|_| ())
    }

    async fn run(&mut self, patch: &Patch) -> Result<(), String> {
        if let Some(id) = &patch.0.environment_id
            && id != self.env.id().as_str()
        {
            return Err(format!(
                "Patch names a different execution environment: {id}"
            ));
        }
        // Refuse a stale or denied later path before mutating an earlier file.
        // A never-created path is valid here since an earlier hunk may create it.
        let mut checked_paths = BTreeSet::new();
        for planned in patch
            .plan_paths(self.env)
            .map_err(|e| e.describe(self.env.roots()))?
        {
            if checked_paths.insert(planned.given) {
                self.preflight(&planned).await?;
            }
        }
        for hunk in &patch.0.hunks {
            match hunk {
                Hunk::AddFile { path, contents } => {
                    let target = self.current(path, true).await?;
                    self.write(&target, contents.as_bytes(), ReadRange::Full, None)
                        .await?;
                }
                Hunk::DeleteFile { path } => {
                    let target = self.current(path, true).await?;
                    self.remove(&target).await?;
                }
                Hunk::UpdateFile {
                    path,
                    move_path,
                    chunks,
                } => {
                    let source = self.current(path, false).await?;
                    let bytes = source
                        .contents
                        .as_deref()
                        .ok_or_else(|| format!("{} does not exist", path.display()))?;
                    // A failed decode or encode is refused in the edit
                    // tools' words (#944).
                    let shown = path.to_string_lossy();
                    let decoded =
                        text::decode_for_edit(&shown, bytes).map_err(|error| error.to_string())?;
                    let updated = file_update::updated_text(&shown, &decoded.text, chunks)?;
                    // Unchanged lines keep their own endings, so encode the
                    // text as it is. A moved file keeps the source's encoding.
                    let updated = decoded
                        .format
                        .encode_verbatim(&updated)
                        .map_err(|error| text::encode_refusal(&shown, &error))?;
                    if let Some(dest) = move_path {
                        let target = self.current(dest, true).await?;
                        if target.path != source.path && target.physical == source.physical {
                            return Err("Move source and destination refer to the same file".into());
                        }
                        self.write(
                            &target,
                            &updated,
                            source.seen,
                            (target.path != source.path).then_some(&source),
                        )
                        .await?;
                        if target.path != source.path {
                            self.remove(&source).await?;
                        }
                    } else {
                        self.write(&source, &updated, source.seen, None).await?;
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use verona_exec::local::LocalEnvironment;

    use super::*;

    #[test]
    fn an_oversized_patch_names_the_limit() {
        let failure = Patch::parse(&"x".repeat(MAX_BYTES + 1)).unwrap_err();
        assert_eq!(failure.message, "patch exceeds the 16 MiB limit");
    }

    #[tokio::test]
    async fn an_oversized_file_names_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        // A sparse file has the length without the bytes.
        std::fs::File::create(dir.path().join("big.txt"))
            .and_then(|file| file.set_len(MAX_BYTES as u64 + 1))
            .unwrap();
        let env = LocalEnvironment::new(dir.path()).unwrap();
        let failure = Patch::parse("*** Begin Patch\n*** Delete File: big.txt\n*** End Patch")
            .unwrap()
            .apply(&env, &FileStateTracker::new(), |_, _| true)
            .await
            .unwrap_err();
        assert_eq!(
            failure.message,
            "big.txt must be a regular file of at most 16 MiB"
        );
    }
}
