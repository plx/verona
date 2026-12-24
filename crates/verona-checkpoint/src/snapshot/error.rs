//! Why a capture, a comparison or a restore failed (#790).

use std::{error::Error, io, num::ParseIntError, path::PathBuf, str::Utf8Error};

use verona_config::ignore_patterns::IgnorePatternsError;
use verona_process::RunError;

use crate::git::GitCommandError;

/// Why a [`CheckpointStore`](super::CheckpointStore) operation failed.
///
/// A message or a cause can name private local paths or hold Git's own text,
/// so record only the kind of failure where others can read it.
#[derive(Debug, thiserror::Error)]
pub enum CheckpointError {
    /// The workspace could not be found.
    #[error("opening checkpoint workspace")]
    Workspace(#[source] io::Error),
    /// The project data directory could not be found.
    #[error("opening checkpoint data directory")]
    DataDirectory(#[source] io::Error),
    /// The workspace or the project data directory is not a directory.
    #[error("expected checkpoint directories")]
    NotDirectories,
    /// The checkpoint database and the workspace contain one another.
    #[error("checkpoint storage must be outside the workspace")]
    Overlap,
    /// The checkpoint database is reached through a link.
    #[error("unexpected checkpoint directory link")]
    DatabaseLink,
    /// The checkpoint database is not a bare Git repository.
    #[error("expected a bare checkpoint database")]
    NotBare,
    /// The checkpoint database could not be opened.
    #[error("opening checkpoint objects")]
    OpenDatabase(#[source] gix::Error),
    /// A Git object, object id or path could not be read or written.
    #[error("accessing checkpoint objects")]
    Objects(#[from] gix::Error),
    /// A file's metadata, or the text of an ignore file, could not be read.
    #[error("inspecting {}", path.display())]
    Inspect {
        /// The file.
        path: PathBuf,
        /// The underlying error.
        source: io::Error,
    },
    /// Any other file operation failed.
    #[error("accessing checkpoint files")]
    Io(#[from] io::Error),
    /// Git could not be started, or its output could not be read.
    #[error("running Git for file checkpoints")]
    RunGit(#[from] RunError),
    /// Git ran and reported a failure.
    #[error(transparent)]
    Git(#[from] GitCommandError),
    /// A name is not one that a checkpoint may hold.
    #[error(transparent)]
    Path(#[from] CheckpointPathError),
    /// An ignore file at the workspace root is not a regular file.
    #[error("expected a regular {name} file")]
    IgnoreFile {
        /// The file's name.
        name: String,
    },
    /// An ignore file at the workspace root holds a line that is not a
    /// pattern.
    #[error("reading checkpoint ignore rules in {name}")]
    IgnoreRules {
        /// The file's name.
        name: String,
        /// The line, and what is wrong with it.
        source: IgnorePatternsError,
    },
    /// A selected path is not a file or a symbolic link.
    #[error("unsupported checkpoint file {}", path.display())]
    UnsupportedFile {
        /// The path, relative to the workspace root.
        path: PathBuf,
    },
    /// The snapshot's list of excluded files is cut short.
    #[error("incomplete exclusion list")]
    IncompleteExclusions,
    /// The snapshot's tree is not one that a capture writes.
    #[error(transparent)]
    Tree(#[from] TreeError),
    /// A file outside the checkpoint is where a restored file belongs.
    #[error("excluded file obstructs restore: {}", path.display())]
    Obstructed {
        /// The file in the way, relative to the workspace root.
        path: PathBuf,
    },
    /// Another Git checkout is where a restored file belongs.
    #[error("nested checkout at {}", path.display())]
    NestedCheckout {
        /// The checkout, relative to the workspace root.
        path: PathBuf,
    },
    /// The directory of a restored file is no longer a plain directory in
    /// the workspace.
    #[error("unexpected checkpoint parent")]
    UnexpectedParent,
    /// This platform cannot restore a symbolic link.
    #[error("link restoration requires a Unix workspace")]
    LinksUnsupported,
    /// Another store failed for a reason that no variant above describes.
    /// Return an I/O error as [`Self::Io`] instead, so that `verona-core` can
    /// log its kind.
    #[error(transparent)]
    Backend(Box<dyn Error + Send + Sync>),
}

/// A path that is not a [`CheckpointPath`](super::CheckpointPath).
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid checkpoint path {}", path.display())]
pub struct CheckpointPathError {
    pub(super) path: PathBuf,
}

/// Why an entry of a recorded tree does not describe a captured file.
#[derive(Debug, thiserror::Error)]
pub enum TreeError {
    /// The entry has no path.
    #[error("missing tree path")]
    MissingPath,
    /// The entry's mode and object id are not text.
    #[error("reading tree entry")]
    Text(#[from] Utf8Error),
    /// The entry is not a file, such as a nested checkout's commit.
    #[error("expected file entry")]
    NotAFile,
    /// The entry's mode is not an octal number.
    #[error("reading file mode")]
    Mode(#[from] ParseIntError),
    /// The entry's mode is not one that a capture writes.
    #[error("unsupported file mode")]
    UnsupportedMode,
    /// Two entries have the same path.
    #[error("duplicate file entry")]
    Duplicate,
}
