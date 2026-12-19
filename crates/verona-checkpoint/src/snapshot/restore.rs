//! Explicit restore of the covered files, never a Git checkout or reset (#190).

use std::{
    collections::BTreeSet,
    fs,
    io::Write,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use verona_types::layout::GIT_MARKER;

use super::{CheckpointPath, GitCheckpoints, Snapshot, metadata, select::Selection, tree};

impl GitCheckpoints {
    pub(super) fn restore_files(&self, target: &Snapshot) -> Result<()> {
        let files = self.read_tree(target)?;
        let mut excluded = self.read_exclusions(target)?;
        excluded.extend(target.skipped.iter().cloned());
        let current = self.select(false)?;
        let repo = tree::open(&self.database)?;
        let remove: BTreeSet<_> = current
            .files
            .keys()
            .filter(|p| !files.contains_key(*p) && !p.ancestors().any(|a| excluded.contains(a)))
            .cloned()
            .collect();
        let mut write = Vec::new();
        let mut directories = BTreeSet::new();
        // Check every object and obstruction before deleting any files.
        // A parent that is itself a selected file may be replaced by a
        // directory. It must be removed before inspecting anything below it.
        for (path, entry) in &files {
            self.check_destination(path, &current, &remove, &mut directories)?;
            let data = repo.find_blob(entry.id)?;
            if current.files.get(path) != Some(&entry.mode)
                || !matches_file(&self.root.join(path), entry.mode, &data.data)?
            {
                write.push((path, entry));
            }
        }
        for path in &remove {
            fs::remove_file(self.root.join(path))?;
        }
        for dir in directories.iter().rev() {
            fs::remove_dir(dir)?;
        }
        for (relative, entry) in write {
            let path = self.root.join(relative);
            let parent = path.parent().context("file outside checkpoint root")?;
            fs::create_dir_all(parent)?;
            ensure!(
                self.plain_parents(relative)?,
                "unexpected checkpoint parent"
            );
            let data = repo.find_blob(entry.id)?;
            if entry.mode == tree::SYMLINK {
                replace_link(parent, &path, &data.data)?;
            } else {
                let mut temp = replacement(parent, &path, entry.mode)?;
                temp.write_all(&data.data)?;
                temp.persist(&path)?;
            }
        }
        Ok(())
    }

    fn check_destination(
        &self,
        path: &Path,
        current: &Selection,
        remove: &BTreeSet<CheckpointPath>,
        directories: &mut BTreeSet<PathBuf>,
    ) -> Result<()> {
        let mut prefix = PathBuf::new();
        for name in path {
            prefix.push(name);
            let full = self.root.join(&prefix);
            let Some(meta) = metadata(&full)? else { break };
            if !meta.is_dir() {
                ensure!(
                    (prefix == path && current.files.contains_key(path))
                        || remove.contains(prefix.as_path()),
                    "excluded file obstructs restore: {}",
                    prefix.display()
                );
                break;
            }
            ensure!(
                metadata(&full.join(GIT_MARKER))?.is_none(),
                "nested checkout at {}",
                prefix.display()
            );
            if prefix == path {
                self.check_directory(path, remove, directories)?;
            }
        }
        Ok(())
    }

    fn check_directory(
        &self,
        dir: &Path,
        remove: &BTreeSet<CheckpointPath>,
        directories: &mut BTreeSet<PathBuf>,
    ) -> Result<()> {
        let full = self.root.join(dir);
        for child in fs::read_dir(&full)? {
            let child = child?;
            let path = dir.join(child.file_name());
            ensure!(
                !child.file_name().eq_ignore_ascii_case(GIT_MARKER),
                "nested checkout at {}",
                dir.display()
            );
            if child.file_type()?.is_dir() {
                self.check_directory(&path, remove, directories)?;
            } else {
                ensure!(
                    remove.contains(path.as_path()),
                    "excluded file obstructs restore: {}",
                    path.display()
                );
            }
        }
        directories.insert(full);
        Ok(())
    }
}

#[cfg(unix)]
fn replacement(parent: &Path, path: &Path, saved: u32) -> Result<tempfile::NamedTempFile> {
    use std::os::unix::fs::PermissionsExt;
    let executable = saved == tree::EXECUTABLE;
    if let Some(file) = metadata(path)?.filter(fs::Metadata::is_file) {
        // Git records just the owner execute bit. Preserve the other ordinary
        // permissions when that bit already agrees with the saved tree.
        let mut mode = file.permissions().mode() & 0o777;
        if executable {
            mode |= 0o100;
        } else if mode & 0o100 != 0 {
            mode &= 0o666;
        }
        let temp = tempfile::NamedTempFile::new_in(parent)?;
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(mode))?;
        Ok(temp)
    } else {
        // For a recreated script, let the process umask narrow a standard
        // executable mode. There's no existing mode to preserve.
        let mut builder = tempfile::Builder::new();
        if executable {
            builder.permissions(fs::Permissions::from_mode(0o755));
        }
        Ok(builder.tempfile_in(parent)?)
    }
}

#[cfg(not(unix))]
fn replacement(parent: &Path, _: &Path, _: u32) -> Result<tempfile::NamedTempFile> {
    Ok(tempfile::NamedTempFile::new_in(parent)?)
}

fn matches_file(path: &Path, mode: u32, data: &[u8]) -> Result<bool> {
    if mode == tree::SYMLINK {
        return Ok(
            fs::read_link(path)?.as_os_str() == gix::path::from_byte_slice(data)?.as_os_str()
        );
    }
    Ok(fs::read(path)? == data)
}

#[cfg(unix)]
fn replace_link(parent: &Path, path: &Path, data: &[u8]) -> Result<()> {
    let scratch = tempfile::tempdir_in(parent)?;
    let link = scratch.path().join("link");
    std::os::unix::fs::symlink(gix::path::from_byte_slice(data)?, &link)?;
    fs::rename(link, path)?;
    Ok(())
}

#[cfg(not(unix))]
fn replace_link(_: &Path, _: &Path, _: &[u8]) -> Result<()> {
    anyhow::bail!("link restoration requires a Unix workspace")
}
