//! The names that the disk has for captured paths (#1375).
//!
//! A tree spells a path as Git listed it at the capture. After
//! `git mv readme.md README.md`, a disk that ignores case has one file for the
//! old name and the new one. A restore compares paths by the name that the
//! disk has, so that it takes the two for one file. Where case counts, the disk
//! has every name exactly as it is asked for, and nothing changes.
//!
//! [`verona_config::ignore_patterns::same_name`] says which spellings can be
//! one name. It counts only if the disk also finds the file under a name that
//! its directory does not list, so two files whose names differ in case stay
//! two files, also when both are links to one file.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    fs, io,
    path::{Path, PathBuf},
};

use verona_config::ignore_patterns::same_name;

use super::{CheckpointError, CheckpointPath, metadata};

/// The names in the directories of a workspace, each read once.
pub(super) struct DiskNames<'a> {
    root: &'a Path,
    listed: BTreeMap<PathBuf, BTreeSet<OsString>>,
}

impl<'a> DiskNames<'a> {
    pub(super) const fn new(root: &'a Path) -> Self {
        Self {
            root,
            listed: BTreeMap::new(),
        }
    }

    /// `path` with the names that the disk has. A name that the disk does not
    /// find stays as it is, and so does everything below it or below a link.
    pub(super) fn stored(
        &mut self,
        path: &CheckpointPath,
    ) -> Result<CheckpointPath, CheckpointError> {
        let mut stored = PathBuf::new();
        for name in path.iter() {
            let name = self.name(&stored, name)?;
            stored.push(name);
        }
        Ok(CheckpointPath::new(stored)?)
    }

    /// The name that the directory `dir` has for its entry `name`.
    fn name(&mut self, dir: &Path, name: &OsStr) -> Result<OsString, CheckpointError> {
        if !self.listed.contains_key(dir) {
            self.listed.insert(dir.to_owned(), self.list(dir)?);
        }
        let listed = &self.listed[dir];
        // Where case counts, the disk never finds a name that is not listed.
        if !listed.is_empty()
            && !listed.contains(name)
            && reachable(&self.root.join(dir).join(name))?.is_some()
        {
            let mut same = listed.iter().filter(|entry| same_name(entry, name));
            // With two of them, nothing says which one the disk finds.
            if let (Some(entry), None) = (same.next(), same.next()) {
                return Ok(entry.clone());
            }
        }
        Ok(name.to_owned())
    }

    /// The names in `dir`, none if it is not a directory.
    fn list(&self, dir: &Path) -> Result<BTreeSet<OsString>, CheckpointError> {
        let path = self.root.join(dir);
        // Not through a link, which leads to files that no checkpoint has.
        if !reachable(&path)?.is_some_and(|meta| meta.is_dir()) {
            return Ok(BTreeSet::new());
        }
        let names = fs::read_dir(&path)
            .and_then(|entries| entries.map(|entry| Ok(entry?.file_name())).collect());
        match names {
            // The files in it can be open to this process all the same. They
            // keep the names that Git has for them.
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => Ok(BTreeSet::new()),
            names => names.map_err(|source| CheckpointError::Inspect { path, source }),
        }
    }
}

/// What is at `path`, nothing if this process may not look. The path can name
/// an excluded file, for which the restore has nothing to do. For any other,
/// the checks before a restore's first change report the refusal.
fn reachable(path: &Path) -> Result<Option<fs::Metadata>, CheckpointError> {
    match metadata(path) {
        Err(CheckpointError::Inspect { source, .. })
            if source.kind() == io::ErrorKind::PermissionDenied =>
        {
            Ok(None)
        }
        found => found,
    }
}

/// How the checkpoint and Git now spell each name that the disk has.
#[derive(Default)]
pub(super) struct Spellings {
    captured: BTreeMap<PathBuf, BTreeSet<OsString>>,
    current: BTreeMap<PathBuf, BTreeSet<OsString>>,
}

impl Spellings {
    pub(super) fn captured(&mut self, stored: &Path, path: &Path) {
        spell(&mut self.captured, stored, path);
    }

    pub(super) fn current(&mut self, stored: &Path, path: &Path) {
        spell(&mut self.current, stored, path);
    }

    /// The files and directories to give the captured name, each with that
    /// name, and a directory before what is in it.
    ///
    /// A name stays if Git still spells it as the checkpoint does. Git keeps
    /// the name in its index whatever case the disk has, so the checkpoint
    /// does not show that the disk had another name.
    pub(super) fn renames(&self) -> impl Iterator<Item = (&Path, PathBuf)> {
        self.captured.iter().filter_map(|(stored, names)| {
            let kept = self.current.get(stored);
            if stored.file_name().is_some_and(|name| names.contains(name))
                || kept.is_some_and(|kept| !kept.is_disjoint(names))
            {
                return None;
            }
            let name = names.first()?;
            Some((stored.as_path(), stored.with_file_name(name)))
        })
    }
}

/// Record the names in `path`, which the disk has as `stored`.
fn spell(names: &mut BTreeMap<PathBuf, BTreeSet<OsString>>, stored: &Path, path: &Path) {
    for (stored, path) in stored.ancestors().zip(path.ancestors()) {
        if let Some(name) = path.file_name() {
            let names = names.entry(stored.to_owned()).or_default();
            names.insert(name.to_owned());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Paths = &'static [&'static str];

    /// The paths that the disk has as `stored`, from the checkpoint and from
    /// Git, and the names that the restore then gives them.
    #[test]
    fn a_name_changes_only_when_git_no_longer_has_the_captured_one() {
        let cases: [(&str, Paths, Paths, Paths); 6] = [
            ("README", &["readme"], &["README"], &["readme"]),
            // Git keeps its spelling, whatever the disk has.
            ("README", &["readme"], &["readme"], &[]),
            // The checkpoint has both names.
            ("sub/file", &["Sub/file", "sub/file"], &["SUB/file"], &[]),
            // A directory goes before what is in it.
            ("a/b", &["A/B"], &["a/b"], &["A", "a/B"]),
            ("a/b", &["A/b"], &["a/b"], &["A"]),
            // Git has nothing there any more.
            ("sub/file", &["Sub/file"], &[], &["Sub"]),
        ];
        for (stored, captured, current, expected) in cases {
            let mut spellings = Spellings::default();
            for path in captured {
                spellings.captured(Path::new(stored), Path::new(path));
            }
            for path in current {
                spellings.current(Path::new(stored), Path::new(path));
            }
            let names: Vec<_> = spellings.renames().map(|(_, name)| name).collect();
            let expected: Vec<_> = expected.iter().map(PathBuf::from).collect();
            assert_eq!(names, expected, "{stored} {captured:?} {current:?}");
        }
    }
}
