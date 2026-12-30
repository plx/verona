//! Explicit restore of the covered files, never a Git checkout or reset (#190).
//!
//! The restore compares and writes each file under the name that the disk has
//! for it, which can have another case than the name in the checkpoint (#1375).
//! So a file that was only renamed in case is replaced and never removed. The
//! captured names come last, each in one rename.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
};

use verona_types::layout::GIT_MARKER;

use super::{
    CheckpointError, CheckpointPath, GitCheckpoints, Snapshot, metadata,
    spelling::{DiskNames, Spellings},
    tree::{self, FileMode},
};

/// Files with their modes, by the names that the disk has.
type OnDisk = BTreeMap<CheckpointPath, FileMode>;

impl GitCheckpoints {
    pub(super) fn restore_files(&self, target: &Snapshot) -> Result<(), CheckpointError> {
        let mut files = self.read_tree(target)?;
        let mut excluded = self.read_exclusions(target)?;
        excluded.extend(target.skipped.iter().cloned());
        let current = self.select(Some(&files))?;
        // Earlier versions captured files that are excluded now. Before #1339
        // it was a file whose case differs from its pattern, before #1373 one
        // that a `!` line names in an excluded directory, and before #1475 one
        // that only Git's reading of a line excludes. Leave such a file alone,
        // whatever became of it, so that the checkpoint still restores the
        // others. If every version excludes the file, the rules changed
        // since the capture, and the file stops the restore below.
        let with_case = self.exclusions_with_case()?;
        files.retain(|path, _| {
            !current.exclusions.exclude(path)
                || (current.exclusions.excluded_before(path) && with_case.excluded_before(path))
        });
        let mut disk = DiskNames::new(&self.root);
        let mut spellings = Spellings::default();
        let mut on_disk = OnDisk::new();
        for (path, mode) in &current.files {
            let stored = disk.stored(path)?;
            spellings.current(&stored, path);
            on_disk.insert(stored, *mode);
        }
        // Two captured paths can be one file here, and the last one counts. A
        // capture on this disk gave both the same content.
        let mut captured = BTreeMap::new();
        for (path, entry) in &files {
            let stored = disk.stored(path)?;
            spellings.captured(&stored, path);
            captured.insert(stored, entry);
        }
        let mut remove: BTreeSet<_> = on_disk
            .keys()
            .filter(|path| !captured.contains_key(*path))
            .cloned()
            .collect();
        if !remove.is_empty() {
            let excluded = excluded
                .iter()
                .map(|path| disk.stored(path))
                .collect::<Result<BTreeSet<_>, _>>()?;
            remove.retain(|path| !path.ancestors().any(|name| excluded.contains(name)));
        }
        let repo = tree::open(&self.database)?;
        let mut write = Vec::new();
        let mut directories = BTreeSet::new();
        // Check every object and obstruction before deleting any files.
        // A parent that is itself a selected file may be replaced by a
        // directory. It must be removed before inspecting anything below it.
        for (path, entry) in &captured {
            self.check_destination(path, &on_disk, &remove, &mut directories)?;
            let data = repo.find_blob(entry.id)?;
            if on_disk.get(path) != Some(&entry.mode)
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
            let parent = path.parent().ok_or(CheckpointError::UnexpectedParent)?;
            fs::create_dir_all(parent)?;
            if !self.plain_parents(relative)? {
                return Err(CheckpointError::UnexpectedParent);
            }
            let data = repo.find_blob(entry.id)?;
            match entry.mode {
                FileMode::Symlink => replace_link(parent, &path, &data.data)?,
                FileMode::Regular | FileMode::Executable => {
                    let mut temp = replacement(parent, &path, entry.mode)?;
                    temp.write_all(&data.data)?;
                    temp.persist(&path).map_err(|error| error.error)?;
                }
            }
        }
        for (stored, name) in spellings.renames() {
            // Some disks take this for a rename of a file to itself and keep
            // the name.
            fs::rename(self.root.join(stored), self.root.join(name))?;
        }
        Ok(())
    }

    fn check_destination(
        &self,
        path: &Path,
        on_disk: &OnDisk,
        remove: &BTreeSet<CheckpointPath>,
        directories: &mut BTreeSet<PathBuf>,
    ) -> Result<(), CheckpointError> {
        let mut prefix = PathBuf::new();
        for name in path {
            prefix.push(name);
            let full = self.root.join(&prefix);
            let Some(meta) = metadata(&full)? else { break };
            if !meta.is_dir() {
                let replaceable = (prefix == path && on_disk.contains_key(path))
                    || remove.contains(prefix.as_path());
                if !replaceable {
                    return Err(CheckpointError::Obstructed { path: prefix });
                }
                break;
            }
            if metadata(&full.join(GIT_MARKER))?.is_some() {
                return Err(CheckpointError::NestedCheckout { path: prefix });
            }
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
    ) -> Result<(), CheckpointError> {
        let full = self.root.join(dir);
        for child in fs::read_dir(&full)? {
            let child = child?;
            let path = dir.join(child.file_name());
            if child.file_name().eq_ignore_ascii_case(GIT_MARKER) {
                return Err(CheckpointError::NestedCheckout {
                    path: dir.to_owned(),
                });
            }
            if child.file_type()?.is_dir() {
                self.check_directory(&path, remove, directories)?;
            } else if !remove.contains(path.as_path()) {
                return Err(CheckpointError::Obstructed { path });
            }
        }
        directories.insert(full);
        Ok(())
    }
}

#[cfg(unix)]
fn replacement(
    parent: &Path,
    path: &Path,
    saved: FileMode,
) -> Result<tempfile::NamedTempFile, CheckpointError> {
    use std::os::unix::fs::PermissionsExt;
    let executable = saved == FileMode::Executable;
    if let Some(file) = metadata(path)?.filter(fs::Metadata::is_file) {
        // Git records just the owner execute bit. Preserve the other ordinary
        // permissions when that bit already agrees with the saved tree.
        let mut permissions = file.permissions().mode() & 0o777;
        if executable {
            permissions |= 0o100;
        } else if permissions & 0o100 != 0 {
            permissions &= 0o666;
        }
        let temp = tempfile::NamedTempFile::new_in(parent)?;
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(permissions))?;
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
fn replacement(
    parent: &Path,
    _: &Path,
    _: FileMode,
) -> Result<tempfile::NamedTempFile, CheckpointError> {
    Ok(tempfile::NamedTempFile::new_in(parent)?)
}

fn matches_file(path: &Path, mode: FileMode, data: &[u8]) -> Result<bool, CheckpointError> {
    match mode {
        FileMode::Symlink => {
            Ok(fs::read_link(path)?.as_os_str() == gix::path::from_byte_slice(data)?.as_os_str())
        }
        FileMode::Regular | FileMode::Executable => Ok(fs::read(path)? == data),
    }
}

#[cfg(unix)]
fn replace_link(parent: &Path, path: &Path, data: &[u8]) -> Result<(), CheckpointError> {
    let scratch = tempfile::tempdir_in(parent)?;
    let link = scratch.path().join("link");
    std::os::unix::fs::symlink(gix::path::from_byte_slice(data)?, &link)?;
    fs::rename(link, path)?;
    Ok(())
}

#[cfg(not(unix))]
fn replace_link(_: &Path, _: &Path, _: &[u8]) -> Result<(), CheckpointError> {
    Err(CheckpointError::LinksUnsupported)
}
