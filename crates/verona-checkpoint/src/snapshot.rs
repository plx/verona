//! Explicit filesystem checkpoints in a private Git object database (#190).
//!
//! See spec 8.7. Capturing, comparing and restoring file trees are separate
//! operations. Replaying a session or rewinding a context never restores files.

mod restore;
mod select;
mod tree;

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

/// Default maximum size for a single untracked file, in bytes (10 MB).
pub const DEFAULT_UNTRACKED_LIMIT: u64 = 10_000_000;

/// The durable reference returned to the caller. Keep all fields with
/// the checkpoint so a later restore knows which files were not covered.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    /// Full object ID of a Git tree in this project's checkpoint database.
    pub tree: String,
    /// Workspace-relative paths omitted for exceeding the untracked file limit.
    /// JSON keeps each name exactly. A UTF-8 name is a string, and any other
    /// name is an object whose `bytes` field holds lowercase hexadecimal.
    #[serde(with = "names")]
    pub skipped: Vec<PathBuf>,
    /// Private blob ID naming the paths excluded when this snapshot was taken.
    /// Different captures can have identical trees but different coverage.
    pub exclusions: String,
}

/// File operations independent of context transitions and approval policy.
/// Callers must serialize explicit restoration with any other workspace edits.
pub trait CheckpointStore {
    /// Capture eligible files as they are on disk, including unstaged changes.
    ///
    /// # Errors
    /// Returns an error if the selection or its contents cannot be recorded.
    fn snapshot(&self) -> Result<Snapshot>;

    /// Return sorted workspace-relative additions, deletions and modifications.
    /// Only changes covered by the two trees can be detected. Equal tree
    /// identities need no object reads. Check the skipped paths separately.
    ///
    /// # Errors
    /// Returns an error if either tree cannot be read.
    fn changed_paths(&self, before: &Snapshot, after: &Snapshot) -> Result<Vec<PathBuf>>;

    /// Explicitly replace selected files with their saved versions and remove
    /// selected additions. This never resets the project's Git index or HEAD.
    ///
    /// # Errors
    /// Fails on missing objects, an excluded path in the way, or an I/O error.
    /// File replacement is atomic per file. A filesystem failure may leave
    /// part of a multi-file restore applied.
    fn restore(&self, target: &Snapshot) -> Result<()>;
}

/// A working directory and the private per-project data directory supplied
/// by the host. Each capture has its own disposable index. Git must be on PATH.
#[derive(Clone, Debug)]
pub struct GitCheckpoints {
    root: PathBuf,
    database: PathBuf,
    limit: u64,
}

impl GitCheckpoints {
    /// Open or initialize `file-checkpoints.git` under an existing, private
    /// project data directory outside the workspace. The workspace itself
    /// may be a Git checkout, a linked worktree or a plain directory.
    ///
    /// # Errors
    /// Rejects overlapping directories and inaccessible storage.
    pub fn open(workspace: &Path, project_data: &Path) -> Result<Self> {
        let root = workspace
            .canonicalize()
            .context("opening checkpoint workspace")?;
        let data = project_data
            .canonicalize()
            .context("opening checkpoint data directory")?;
        let database = data.join("file-checkpoints.git");
        ensure!(
            root.is_dir() && data.is_dir(),
            "expected checkpoint directories"
        );
        ensure!(
            !database.starts_with(&root) && !root.starts_with(&database),
            "checkpoint storage must be outside the workspace"
        );
        tree::initialize(&database)?;
        Ok(Self {
            root,
            database,
            limit: DEFAULT_UNTRACKED_LIMIT,
        })
    }

    /// Set the inclusive maximum file size for untracked paths only.
    #[must_use]
    pub const fn with_untracked_limit(mut self, bytes: u64) -> Self {
        self.limit = bytes;
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Entry {
    mode: u32,
    id: gix::ObjectId,
}

type Files = BTreeMap<PathBuf, Entry>;

impl CheckpointStore for GitCheckpoints {
    fn snapshot(&self) -> Result<Snapshot> {
        let selected = self.select(true)?;
        let tree = self.write_tree(&selected.files)?;
        Ok(Snapshot {
            tree,
            skipped: selected.skipped,
            exclusions: self.write_exclusions(&selected.excluded)?,
        })
    }

    fn changed_paths(&self, before: &Snapshot, after: &Snapshot) -> Result<Vec<PathBuf>> {
        if before.tree == after.tree {
            gix::ObjectId::from_hex(before.tree.as_bytes())?;
            return Ok(Vec::new());
        }
        let a = self.read_tree(before)?;
        let b = self.read_tree(after)?;
        let mut changed: Vec<_> = a
            .keys()
            .filter(|p| a.get(*p) != b.get(*p))
            .chain(b.keys().filter(|p| !a.contains_key(*p)))
            .cloned()
            .collect();
        changed.sort();
        Ok(changed)
    }

    fn restore(&self, target: &Snapshot) -> Result<()> {
        self.restore_files(target)
    }
}

fn metadata(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("inspecting {}", path.display())),
    }
}

/// Exact JSON for workspace-relative names. A restore must never remove a
/// file it skipped, so a lossy name would be unsafe. UTF-8 names keep the
/// plain string form, so earlier descriptors keep their bytes.
mod names {
    use std::{borrow::Cow, path::PathBuf};

    use serde::{Deserialize, Deserializer, Serialize, Serializer, de, ser};

    const DIGITS: &[u8; 16] = b"0123456789abcdef";

    #[derive(Serialize, Deserialize)]
    #[serde(untagged, expecting = "a name string or an object with hex `bytes`")]
    enum Name<'a> {
        Text(Cow<'a, str>),
        Raw(Raw),
    }

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Raw {
        bytes: String,
    }

    pub(super) fn serialize<S: Serializer>(
        paths: &[PathBuf],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let names = paths
            .iter()
            .map(|path| match path.to_str() {
                Some(text) => Ok(Name::Text(text.into())),
                // Names come from Git as bytes. Only a Unix name can be other
                // than UTF-8, and its raw bytes are always available.
                None => gix::path::into_bstr(path.as_path())
                    .map(|bytes| Name::Raw(Raw { bytes: hex(&bytes) })),
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(ser::Error::custom)?;
        serializer.collect_seq(names)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<PathBuf>, D::Error> {
        Vec::<Name<'_>>::deserialize(deserializer)?
            .into_iter()
            .map(|name| match name {
                Name::Text(text) => Ok(PathBuf::from(text.into_owned())),
                Name::Raw(Raw { bytes }) => {
                    let bytes = unhex(&bytes)
                        .ok_or_else(|| de::Error::custom("expected lowercase hex name bytes"))?;
                    gix::path::from_bstring(bytes).map_err(de::Error::custom)
                }
            })
            .collect()
    }

    fn hex(bytes: &[u8]) -> String {
        let mut text = String::with_capacity(bytes.len() * 2);
        for byte in bytes {
            text.push(char::from(DIGITS[usize::from(byte >> 4)]));
            text.push(char::from(DIGITS[usize::from(byte & 0xf)]));
        }
        text
    }

    fn unhex(text: &str) -> Option<Vec<u8>> {
        let digit = |c: u8| match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            _ => None,
        };
        let (pairs, []) = text.as_bytes().as_chunks::<2>() else {
            return None;
        };
        pairs
            .iter()
            .map(|&[high, low]| Some((digit(high)? << 4) | digit(low)?))
            .collect()
    }
}
