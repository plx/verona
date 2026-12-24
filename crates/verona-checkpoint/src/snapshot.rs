//! Explicit filesystem checkpoints in a private Git object database (#190).
//!
//! See spec 8.7. Capturing, comparing and restoring file trees are separate
//! operations. Replaying a session or rewinding a context never restores files.

mod error;
mod restore;
mod select;
mod spelling;
mod tree;

use std::{
    borrow::Borrow,
    collections::BTreeMap,
    fs,
    ops::Deref,
    path::{Component, Path, PathBuf},
};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use verona_types::{IgnoreFileName, NormalizedPath, layout::GIT_MARKER};

pub use error::{CheckpointError, CheckpointPathError, TreeError};

/// Default maximum size for a single untracked file, in bytes (10 MB).
pub const DEFAULT_UNTRACKED_LIMIT: u64 = 10_000_000;

/// The durable reference returned to the caller. Keep all fields with
/// the checkpoint so a later restore knows which files were not covered.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    /// Full object ID of a Git tree in this project's checkpoint database.
    pub tree: String,
    /// Workspace-relative paths omitted for exceeding the untracked file limit.
    pub skipped: Vec<CheckpointPath>,
    /// Private blob ID naming the paths excluded when this snapshot was taken.
    /// Different captures can have identical trees but different coverage.
    pub exclusions: String,
}

/// A workspace-relative path that a checkpoint names.
///
/// It is not empty, every component is a plain name, and no component is
/// `.git` in any ASCII case. So joining it onto the workspace root always
/// names a path inside the workspace and outside its Git directory, which is
/// what makes a restore safe. Every way to make one checks this, including
/// decoding a stored [`Snapshot`].
///
/// JSON keeps each name exactly. A UTF-8 name is a string, and any other name
/// is an object whose `bytes` field holds lowercase hexadecimal.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CheckpointPath(PathBuf);

impl CheckpointPath {
    /// Checks that `path` is one a checkpoint may name.
    ///
    /// # Errors
    /// Rejects an empty path, and a path with a root, a prefix, a `.` or
    /// `..` component, or a `.git` component.
    pub fn new(path: impl Into<PathBuf>) -> Result<Self, CheckpointPathError> {
        let path = path.into();
        let valid = !path.as_os_str().is_empty()
            && path.components().all(
                |c| matches!(c, Component::Normal(name) if !name.eq_ignore_ascii_case(GIT_MARKER)),
            );
        if valid {
            Ok(Self(path))
        } else {
            Err(CheckpointPathError { path })
        }
    }

    /// The path, relative to the workspace root.
    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.0
    }
}

impl Deref for CheckpointPath {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for CheckpointPath {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Borrow<Path> for CheckpointPath {
    fn borrow(&self) -> &Path {
        &self.0
    }
}

impl PartialEq<Path> for CheckpointPath {
    fn eq(&self, other: &Path) -> bool {
        self.0 == other
    }
}

impl PartialEq<PathBuf> for CheckpointPath {
    fn eq(&self, other: &PathBuf) -> bool {
        self.0 == *other
    }
}

impl From<CheckpointPath> for PathBuf {
    fn from(path: CheckpointPath) -> Self {
        path.0
    }
}

impl Serialize for CheckpointPath {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        names::serialize(&self.0, serializer)
    }
}

impl<'de> Deserialize<'de> for CheckpointPath {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(names::deserialize(deserializer)?).map_err(de::Error::custom)
    }
}

/// File operations independent of context transitions and approval policy.
/// Callers must serialize explicit restoration with any other workspace edits.
pub trait CheckpointStore {
    /// The workspace that every [`CheckpointPath`] is relative to, as an
    /// absolute path without links.
    fn root(&self) -> &Path;

    /// Capture eligible files as they are on disk, including unstaged changes.
    ///
    /// # Errors
    /// Returns an error if the selection or its contents cannot be recorded.
    fn snapshot(&self) -> Result<Snapshot, CheckpointError>;

    /// Return sorted workspace-relative additions, deletions and modifications.
    /// Only changes covered by the two trees can be detected. Equal tree
    /// identities need no object reads. Check the skipped paths separately.
    ///
    /// # Errors
    /// Returns an error if either tree cannot be read.
    fn changed_paths(
        &self,
        before: &Snapshot,
        after: &Snapshot,
    ) -> Result<Vec<CheckpointPath>, CheckpointError>;

    /// Explicitly replace selected files with their saved versions and remove
    /// selected additions. This never resets the project's Git index or HEAD.
    /// On a disk that ignores case, a file whose name now has another case is the
    /// captured one and gets its captured name back.
    /// A captured file that is excluded now, and that the rules of an earlier
    /// version [did not exclude](GitCheckpoints::with_ignore_files), stays as it
    /// is.
    ///
    /// # Errors
    /// Fails on missing objects, an excluded path in the way, or an I/O error.
    /// File replacement is atomic per file. A filesystem failure may leave
    /// part of a multi-file restore applied.
    fn restore(&self, target: &Snapshot) -> Result<(), CheckpointError>;
}

/// A working directory and the private per-project data directory supplied
/// by the host. Each capture has its own disposable index. Git must be on PATH.
#[derive(Clone, Debug)]
pub struct GitCheckpoints {
    root: PathBuf,
    database: PathBuf,
    limit: u64,
    ignore_files: Vec<IgnoreFileName>,
    ignores_case: bool,
}

impl GitCheckpoints {
    /// Open or initialize `file-checkpoints.git` under an existing, private
    /// project data directory outside the workspace. The workspace itself
    /// may be a Git checkout, a linked worktree or a plain directory.
    ///
    /// # Errors
    /// Rejects overlapping directories with [`CheckpointError::Overlap`],
    /// and inaccessible storage.
    pub fn open(workspace: &Path, project_data: &Path) -> Result<Self, CheckpointError> {
        let root = workspace
            .canonicalize()
            .map_err(CheckpointError::Workspace)?;
        let data = project_data
            .canonicalize()
            .map_err(CheckpointError::DataDirectory)?;
        let database = data.join("file-checkpoints.git");
        if !root.is_dir() || !data.is_dir() {
            return Err(CheckpointError::NotDirectories);
        }
        if database.starts_with(&root) || root.starts_with(&database) {
            return Err(CheckpointError::Overlap);
        }
        tree::initialize(&data, &database)?;
        Ok(Self {
            root,
            database,
            limit: DEFAULT_UNTRACKED_LIMIT,
            ignore_files: vec![IgnoreFileName::default()],
            ignores_case: NormalizedPath::HOST_IGNORES_CASE,
        })
    }

    /// Set the inclusive maximum file size for untracked paths only.
    #[must_use]
    pub const fn with_untracked_limit(mut self, bytes: u64) -> Self {
        self.limit = bytes;
        self
    }

    /// Leave out what the ignore files with these names at the workspace root
    /// exclude, instead of what `.veronaignore` does. A path is left out when
    /// any one of them excludes it, even when it is tracked.
    ///
    /// The names can change between a capture and its restore. A restore
    /// leaves alone what these exclude and what the ones named at capture
    /// excluded. It stops before any change when a captured file is on the disk
    /// and excluded now, unless an earlier version would have captured it. That
    /// is so when [only its case](Self::case_insensitive) differs from the
    /// pattern, or when a `!` pattern names it and its directory is excluded.
    /// [`verona_config::ignore_files::checkpoints`] reads the names from the
    /// settings.
    #[must_use]
    pub fn with_ignore_files(mut self, names: Vec<IgnoreFileName>) -> Self {
        self.ignore_files = names;
        self
    }

    /// Set whether the patterns in the ignore files always ignore case.
    /// Defaults to [`NormalizedPath::HOST_IGNORES_CASE`], as for the file
    /// tools. When it is `false`, the patterns of a file still ignore case if
    /// the workspace root also finds that file under a name in another case.
    ///
    /// Earlier versions always matched case, so their checkpoints can hold a
    /// file that is excluded now only because case is ignored. A restore
    /// leaves such a file as it is, creates none that is gone, and restores
    /// the others.
    #[must_use]
    pub const fn case_insensitive(mut self, yes: bool) -> Self {
        self.ignores_case = yes;
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Entry {
    mode: u32,
    id: gix::ObjectId,
}

type Files = BTreeMap<CheckpointPath, Entry>;

impl CheckpointStore for GitCheckpoints {
    fn root(&self) -> &Path {
        &self.root
    }

    fn snapshot(&self) -> Result<Snapshot, CheckpointError> {
        let selected = self.select(None)?;
        let tree = self.write_tree(&selected.files)?;
        Ok(Snapshot {
            tree,
            skipped: selected.skipped,
            exclusions: self.write_exclusions(&selected.excluded)?,
        })
    }

    fn changed_paths(
        &self,
        before: &Snapshot,
        after: &Snapshot,
    ) -> Result<Vec<CheckpointPath>, CheckpointError> {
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

    fn restore(&self, target: &Snapshot) -> Result<(), CheckpointError> {
        self.restore_files(target)
    }
}

fn metadata(path: &Path) -> Result<Option<fs::Metadata>, CheckpointError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(CheckpointError::Inspect {
            path: path.to_owned(),
            source,
        }),
    }
}

/// Exact JSON for workspace-relative names. A restore must never remove a
/// file it skipped, so a lossy name would be unsafe. UTF-8 names keep the
/// plain string form, so earlier descriptors keep their bytes.
mod names {
    use std::{
        borrow::Cow,
        path::{Path, PathBuf},
    };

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

    pub(super) fn serialize<S: Serializer>(path: &Path, serializer: S) -> Result<S::Ok, S::Error> {
        match path.to_str() {
            Some(text) => Name::Text(text.into()),
            // Names come from Git as bytes. Only a Unix name can be other
            // than UTF-8, and its raw bytes are always available.
            None => Name::Raw(Raw {
                bytes: hex(&gix::path::into_bstr(path).map_err(ser::Error::custom)?),
            }),
        }
        .serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<PathBuf, D::Error> {
        match Name::deserialize(deserializer)? {
            Name::Text(text) => Ok(PathBuf::from(text.into_owned())),
            Name::Raw(Raw { bytes }) => {
                let bytes = unhex(&bytes)
                    .ok_or_else(|| de::Error::custom("expected lowercase hex name bytes"))?;
                gix::path::from_bstring(bytes).map_err(de::Error::custom)
            }
        }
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
