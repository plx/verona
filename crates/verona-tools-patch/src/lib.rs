//! Codex-format patches for a Verona execution environment (#175).
//!
//! Parse a patch before authorizing its paths, including rename destinations.
//! Application rechecks the current target and the session's read record before
//! each mutation. Completed operations survive later errors, as in Codex.
//!
//! Every path, and the file it leads to through symbolic links, also goes
//! through the agent ignore check the other file tools make
//! ([`IgnoreOptions::refuse_agent_ignored`]). A patch that would add, change,
//! move or delete an excluded path is refused before any file changes, and the
//! host's authorization cannot lift that (#745).

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

use verona_exec::env::{EnvError, Environment, FileKind};
use verona_tools_fs::ignore::{AgentAccess, IgnoreOptions};
use verona_tools_fs::state::{FileSnapshot, FileStateTracker, ReadRange, WriteCheck};

pub mod selection;
pub mod tool;

mod file_update;
mod parser;
mod seek_sequence;
mod streaming_parser;
mod text_file;

use parser::Hunk;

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
    pub absolute: PathBuf,
    /// Outermost ancestor that an earlier hunk will unlink, if any.
    pub removed_ancestor: Option<PathBuf>,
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
            return Err(fail("patch exceeds the 16 MiB limit".into()));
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
    /// update preserves the extent of a partial read. A path that the default
    /// agent ignore file ([`IgnoreOptions::default`]) excludes is refused; use
    /// [`apply_with_ignore`](Self::apply_with_ignore) for other options.
    ///
    /// # Errors
    /// Returns the failing operation and every completed mutation. Files are
    /// written atomically individually. A subsequent failing hunk leaves
    /// earlier successful changes and their tracker records in place.
    pub async fn apply(
        &self,
        env: &dyn Environment,
        files: &FileStateTracker,
        allows: impl Fn(&Path, &Path) -> bool,
    ) -> Result<Vec<Change>, Failure> {
        self.apply_with_ignore(env, files, &IgnoreOptions::default(), allows)
            .await
    }

    /// [`apply`](Self::apply), refusing the paths that the agent ignore file
    /// in `ignore` excludes, the way the other file tools do.
    ///
    /// # Errors
    /// As for [`apply`](Self::apply). An excluded path stops the patch before
    /// any file changes, since every path is checked before the first
    /// mutation.
    pub async fn apply_with_ignore(
        &self,
        env: &dyn Environment,
        files: &FileStateTracker,
        ignore: &IgnoreOptions,
        allows: impl Fn(&Path, &Path) -> bool,
    ) -> Result<Vec<Change>, Failure> {
        let mut apply = Applier {
            env,
            files,
            ignore,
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
    path: PathBuf,
    physical: PathBuf,
    contents: Option<Vec<u8>>,
    seen: ReadRange,
}

struct Applier<'a, F> {
    env: &'a dyn Environment,
    files: &'a FileStateTracker,
    ignore: &'a IgnoreOptions,
    allows: F,
    completed: Vec<Change>,
}

impl<F: Fn(&Path, &Path) -> bool> Applier<'_, F> {
    /// Refuses `path`, the resolved spelling of `given`, when the agent
    /// ignore file excludes it or the file it leads to.
    async fn refuse_agent_ignored(&self, given: &Path, path: &Path) -> Result<(), String> {
        self.ignore
            .refuse_agent_ignored(
                self.env,
                path,
                false,
                &given.display().to_string(),
                AgentAccess::Write,
            )
            .await
            .map_err(|e| e.to_string())
    }

    async fn resolve(&self, given: &Path) -> Result<(PathBuf, PathBuf), String> {
        let path = self.env.resolve(given).map_err(|e| e.to_string())?;
        self.refuse_agent_ignored(given, &path).await?;
        let physical = self
            .env
            .physical_path(&path)
            .await
            .map_err(|e| e.to_string())?;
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
                        "{} must be a regular file of at most 16 MiB",
                        given.display()
                    ));
                }
                let bytes = self
                    .env
                    .read_prefix(&path, MAX_BYTES + 1)
                    .await
                    .map_err(|e| e.to_string())?;
                if bytes.len() > MAX_BYTES {
                    return Err(format!("{} exceeds 16 MiB", given.display()));
                }
                let snapshot = FileSnapshot::new(&bytes, m.modified);
                Some((bytes, snapshot))
            }
            Err(e) if e.is_not_found() => None,
            Err(e) => return Err(e.to_string()),
        };
        let check = self
            .files
            .check_write(&path, current.as_ref().map(|(_, s)| s))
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
            return Err("patched file exceeds 16 MiB".into());
        }
        self.recheck(current).await?;
        if let Some(source) = move_source {
            self.recheck(source).await?;
        }
        self.env
            .write_atomic(&current.physical, bytes)
            .await
            .map_err(|e| e.to_string())?;
        let modified = self
            .env
            .metadata(&current.physical)
            .await
            .ok()
            .and_then(|m| m.modified);
        let snapshot = FileSnapshot::new(bytes, modified);
        if seen.is_full() {
            self.files.record_write(&current.path, snapshot);
        } else {
            self.files.record_read(&current.path, snapshot, seen);
        }
        self.completed.push(Change::Written(current.path.clone()));
        Ok(())
    }

    async fn remove(&mut self, target: &Current) -> Result<(), String> {
        self.recheck(target).await?;
        self.env
            .remove_file(&target.path)
            .await
            .map_err(|e| e.to_string())?;
        self.files.forget(&target.path);
        self.completed.push(Change::Removed(target.path.clone()));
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
            let physical_parent = self
                .env
                .physical_path(parent)
                .await
                .map_err(|e| e.to_string())?;
            let suffix = path.strip_prefix(parent).map_err(|e| e.to_string())?;
            let projected = physical_parent.join(suffix);
            self.refuse_agent_ignored(given, path).await?;
            self.refuse_agent_ignored(given, &projected).await?;
            if !(self.allows)(given, &projected) {
                return Err(format!("Permission denied for {}", given.display()));
            }
            self.files
                .check_write(path, None)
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
        for planned in patch.plan_paths(self.env).map_err(|e| e.to_string())? {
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
                    let text = std::str::from_utf8(bytes)
                        .map_err(|_| format!("{} is not UTF-8", path.display()))?;
                    let updated = file_update::updated_text(&path.to_string_lossy(), text, chunks)?;
                    if let Some(dest) = move_path {
                        let target = self.current(dest, true).await?;
                        if target.path != source.path && target.physical == source.physical {
                            return Err("Move source and destination refer to the same file".into());
                        }
                        self.write(
                            &target,
                            updated.as_bytes(),
                            source.seen,
                            (target.path != source.path).then_some(&source),
                        )
                        .await?;
                        if target.path != source.path {
                            self.remove(&source).await?;
                        }
                    } else {
                        self.write(&source, updated.as_bytes(), source.seen, None)
                            .await?;
                    }
                }
            }
        }
        Ok(())
    }
}
