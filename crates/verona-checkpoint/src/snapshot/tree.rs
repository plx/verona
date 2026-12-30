//! Raw blobs and temporary Git index plumbing (#190).

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, fs,
    io::{Seek, Write},
    path::Path,
    process::Command,
};

use gix::{ObjectId, bstr::ByteSlice};

use super::{
    CheckpointError, CheckpointPath, Entry, Files, GitCheckpoints, Snapshot, TreeError, metadata,
};
pub(super) use crate::git::command as git;
use crate::oid::GitOid;

/// The Git file modes that a capture writes. Git records only the owner's
/// execute bit, so these are not Unix permission bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub(super) enum FileMode {
    Regular = 0o100_644,
    Executable = 0o100_755,
    Symlink = 0o120_000,
}

impl TryFrom<u32> for FileMode {
    type Error = TreeError;

    fn try_from(mode: u32) -> Result<Self, TreeError> {
        [Self::Regular, Self::Executable, Self::Symlink]
            .into_iter()
            .find(|known| *known as u32 == mode)
            .ok_or(TreeError::UnsupportedMode)
    }
}

/// Six octal digits, as in Git's index and tree listings.
impl fmt::Display for FileMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:o}", *self as u32)
    }
}

fn private_git(database: &Path) -> Command {
    let mut cmd = git(database);
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", database.join("no-global-config"))
        .env("GIT_DIR", database);
    cmd
}

pub(super) fn run(cmd: Command) -> Result<Vec<u8>, CheckpointError> {
    let output = crate::git::output(cmd)?;
    Ok(crate::git::checked_output(output, "checkpoint")?)
}

pub(super) fn initialize(data: &Path, database: &Path) -> Result<(), CheckpointError> {
    if metadata(database)?.is_none() {
        // Publish a complete bare database, even when two captures race to
        // open a project for the first time. No commit or branch is needed.
        let temp = tempfile::tempdir_in(data)?;
        let mut init = private_git(temp.path());
        init.args(["init", "--bare", "--template=", "--quiet"]);
        run(init)?;
        if let Err(error) = fs::rename(temp.path(), database)
            && metadata(database)?.is_none()
        {
            return Err(error.into());
        }
    }
    if database.canonicalize()? != database {
        return Err(CheckpointError::DatabaseLink);
    }
    let repo = open(database)?;
    if repo.workdir().is_some() || repo.git_dir() != database {
        return Err(CheckpointError::NotBare);
    }
    Ok(())
}

pub(super) fn open(database: &Path) -> Result<gix::Repository, CheckpointError> {
    gix::open::Options::isolated()
        .open(database)
        .map_err(CheckpointError::OpenDatabase)
}

/// The checkpoint path for a name Git reported as bytes.
pub(super) fn relative(bytes: &[u8]) -> Result<CheckpointPath, CheckpointError> {
    let path = gix::path::from_bstr(bytes.as_bstr())?.into_owned();
    Ok(CheckpointPath::new(path)?)
}

impl GitCheckpoints {
    // Save effective exclusions, not copies of rule files. A rule may come
    // from outside the workspace or exclude itself. A later index can also
    // start tracking an ignored file. Only the covered tree counts for drift.
    pub(super) fn write_exclusions(
        &self,
        excluded: &BTreeSet<CheckpointPath>,
    ) -> Result<GitOid, CheckpointError> {
        let repo = open(&self.database)?;
        let mut bytes = Vec::new();
        for path in excluded {
            bytes.extend_from_slice(&gix::path::into_bstr(path.as_path())?);
            bytes.push(0);
        }
        Ok(repo.write_blob(bytes)?.detach().into())
    }

    pub(super) fn read_exclusions(
        &self,
        snapshot: &Snapshot,
    ) -> Result<BTreeSet<CheckpointPath>, CheckpointError> {
        let repo = open(&self.database)?;
        let blob = repo.find_blob(snapshot.exclusions.object_id())?;
        let mut paths = BTreeSet::new();
        if !blob.data.is_empty() {
            let bytes = blob
                .data
                .strip_suffix(&[0])
                .ok_or(CheckpointError::IncompleteExclusions)?;
            for name in bytes.split(|&b| b == 0) {
                paths.insert(relative(name)?);
            }
        }
        Ok(paths)
    }

    pub(super) fn write_tree(
        &self,
        files: &BTreeMap<CheckpointPath, FileMode>,
    ) -> Result<GitOid, CheckpointError> {
        let repo = open(&self.database)?;
        let temp = tempfile::tempdir_in(&self.database)?;
        let index = temp.path().join("index");
        let mut input = tempfile::tempfile_in(temp.path())?;
        for (path, mode) in files {
            let source = self.root.join(path);
            let id = match mode {
                FileMode::Symlink => {
                    let link = fs::read_link(source)?;
                    repo.write_blob(gix::path::into_bstr(link.as_path())?.as_ref())?
                }
                FileMode::Regular | FileMode::Executable => {
                    repo.write_blob_stream(fs::File::open(source)?)?
                }
            };
            // Hash raw bytes directly. Git clean filters, end-of-line
            // conversion and export attributes would change the snapshot.
            write!(input, "{mode} blob {id}\t")?;
            input.write_all(&gix::path::into_bstr(path.as_path())?)?;
            input.write_all(&[0])?;
        }
        input.rewind()?;
        let mut update = private_git(&self.database);
        update
            .env("GIT_INDEX_FILE", &index)
            .args(["update-index", "-z", "--index-info"])
            .stdin(input);
        run(update)?;
        let mut write = private_git(&self.database);
        write.env("GIT_INDEX_FILE", index).arg("write-tree");
        let output = run(write)?;
        Ok(ObjectId::from_hex(output.trim_ascii())?.into())
    }

    pub(super) fn read_tree(&self, snapshot: &Snapshot) -> Result<Files, CheckpointError> {
        open(&self.database)?.find_tree(snapshot.tree.object_id())?;
        let mut list = private_git(&self.database);
        list.args(["ls-tree", "-rz", &snapshot.tree.to_string()]);
        let output = run(list)?;
        let mut files = Files::new();
        for line in output.split(|&b| b == 0).filter(|s| !s.is_empty()) {
            let mut fields = line.splitn(2, |&b| b == b'\t');
            let header =
                std::str::from_utf8(fields.next().unwrap_or_default()).map_err(TreeError::Text)?;
            let path = relative(fields.next().ok_or(TreeError::MissingPath)?)?;
            let (mode, oid) = header.split_once(" blob ").ok_or(TreeError::NotAFile)?;
            let mode = u32::from_str_radix(mode, 8).map_err(TreeError::Mode)?;
            let entry = Entry {
                mode: mode.try_into()?,
                id: oid.parse()?,
            };
            if files.insert(path, entry).is_some() {
                return Err(TreeError::Duplicate.into());
            }
        }
        Ok(files)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_modes_that_a_capture_writes_are_read() {
        for (mode, text) in [
            (FileMode::Regular, "100644"),
            (FileMode::Executable, "100755"),
            (FileMode::Symlink, "120000"),
        ] {
            assert_eq!(mode.to_string(), text);
            let read = u32::from_str_radix(text, 8).unwrap();
            assert_eq!(FileMode::try_from(read).unwrap(), mode);
        }
        // A directory, a nested checkout, a mode that old versions of Git
        // wrote, and plain Unix permissions.
        for other in [0o040_000, 0o160_000, 0o100_664, 0o644, 0] {
            let error = FileMode::try_from(other).unwrap_err();
            assert!(matches!(error, TreeError::UnsupportedMode), "{other:o}");
        }
    }
}
