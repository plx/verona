//! Raw blobs and temporary Git index plumbing (#190).

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{Seek, Write},
    path::{Component, Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, ensure};
use gix::{ObjectId, bstr::ByteSlice};

use super::{Entry, Files, GitCheckpoints, Snapshot, metadata};
pub(super) use crate::git::command as git;

pub(super) const REGULAR: u32 = 0o100_644;
pub(super) const EXECUTABLE: u32 = 0o100_755;
pub(super) const SYMLINK: u32 = 0o120_000;

fn private_git(database: &Path) -> Command {
    let mut cmd = git(database);
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", database.join("no-global-config"))
        .env("GIT_DIR", database);
    cmd
}

pub(super) fn run(cmd: Command) -> Result<Vec<u8>> {
    let output = crate::git::output(cmd).context("running Git for file checkpoints")?;
    crate::git::checked_output(output, "checkpoint")
}

pub(super) fn initialize(database: &Path) -> Result<()> {
    if metadata(database)?.is_none() {
        // Publish a complete bare database, even when two captures race to
        // open a project for the first time. No commit or branch is needed.
        let temp = tempfile::tempdir_in(database.parent().context("checkpoint parent")?)?;
        let mut init = private_git(temp.path());
        init.args(["init", "--bare", "--template=", "--quiet"]);
        run(init)?;
        if let Err(error) = fs::rename(temp.path(), database)
            && metadata(database)?.is_none()
        {
            return Err(error.into());
        }
    }
    ensure!(
        database.canonicalize()? == database,
        "unexpected checkpoint directory link"
    );
    let repo = open(database)?;
    ensure!(
        repo.workdir().is_none() && repo.git_dir() == database,
        "expected a bare checkpoint database"
    );
    Ok(())
}

pub(super) fn open(database: &Path) -> Result<gix::Repository> {
    gix::open::Options::isolated()
        .open(database)
        .context("opening checkpoint objects")
}

pub(super) fn relative(bytes: &[u8]) -> Result<PathBuf> {
    let path = gix::path::from_bstr(bytes.as_bstr())?.into_owned();
    ensure!(
        !bytes.is_empty()
            && path.components().all(|c| {
                matches!(c, Component::Normal(name) if !name.eq_ignore_ascii_case(".git"))
            }),
        "invalid checkpoint path"
    );
    Ok(path)
}

impl GitCheckpoints {
    // Save effective exclusions, not copies of rule files. A rule may come
    // from outside the workspace or exclude itself. A later index can also
    // start tracking an ignored file. Only the covered tree counts for drift.
    pub(super) fn write_exclusions(&self, excluded: &BTreeSet<PathBuf>) -> Result<String> {
        let repo = open(&self.database)?;
        let mut bytes = Vec::new();
        for path in excluded {
            bytes.extend_from_slice(&gix::path::into_bstr(path.as_path())?);
            bytes.push(0);
        }
        Ok(repo.write_blob(bytes)?.to_string())
    }

    pub(super) fn read_exclusions(&self, snapshot: &Snapshot) -> Result<BTreeSet<PathBuf>> {
        let repo = open(&self.database)?;
        let id = ObjectId::from_hex(snapshot.exclusions.as_bytes())?;
        let blob = repo.find_blob(id)?;
        let mut paths = BTreeSet::new();
        if !blob.data.is_empty() {
            let bytes = blob
                .data
                .strip_suffix(&[0])
                .context("incomplete exclusion list")?;
            for name in bytes.split(|&b| b == 0) {
                paths.insert(relative(name)?);
            }
        }
        Ok(paths)
    }

    pub(super) fn write_tree(&self, files: &BTreeMap<PathBuf, u32>) -> Result<String> {
        let repo = open(&self.database)?;
        let temp = tempfile::tempdir_in(&self.database)?;
        let index = temp.path().join("index");
        let mut input = tempfile::tempfile_in(temp.path())?;
        for (path, mode) in files {
            let source = self.root.join(path);
            let id = if *mode == SYMLINK {
                let link = fs::read_link(source)?;
                repo.write_blob(gix::path::into_bstr(link.as_path())?.as_ref())?
            } else {
                repo.write_blob_stream(fs::File::open(source)?)?
            };
            // Hash raw bytes directly. Git clean filters, end-of-line
            // conversion and export attributes would change the snapshot.
            write!(input, "{mode:o} blob {id}\t")?;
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
        Ok(std::str::from_utf8(&output)?
            .trim()
            .parse::<ObjectId>()?
            .to_string())
    }

    pub(super) fn read_tree(&self, snapshot: &Snapshot) -> Result<Files> {
        let id = ObjectId::from_hex(snapshot.tree.as_bytes())?;
        open(&self.database)?.find_tree(id)?;
        let mut list = private_git(&self.database);
        list.args(["ls-tree", "-rz", &id.to_string()]);
        let output = run(list)?;
        let mut files = Files::new();
        for line in output.split(|&b| b == 0).filter(|s| !s.is_empty()) {
            let mut fields = line.splitn(2, |&b| b == b'\t');
            let header = std::str::from_utf8(fields.next().context("missing tree header")?)?;
            let path = relative(fields.next().context("missing tree path")?)?;
            let (mode, oid) = header.split_once(" blob ").context("expected file entry")?;
            let mode = u32::from_str_radix(mode, 8)?;
            ensure!(
                matches!(mode, REGULAR | EXECUTABLE | SYMLINK),
                "unsupported file mode"
            );
            let entry = Entry {
                mode,
                id: oid.parse()?,
            };
            ensure!(files.insert(path, entry).is_none(), "duplicate file entry");
        }
        Ok(files)
    }
}
