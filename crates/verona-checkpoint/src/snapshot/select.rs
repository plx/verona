//! Working-tree selection, exclusion priority and recorded omissions (#190).

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{Seek, Write},
    path::{Path, PathBuf},
};

use anyhow::{Result, ensure};
use ignore::gitignore::{Gitignore, GitignoreBuilder};

use super::{Files, GitCheckpoints, metadata, tree};

pub(super) struct Selection {
    pub(super) files: BTreeMap<PathBuf, u32>,
    pub(super) skipped: Vec<PathBuf>,
    tracked: BTreeSet<PathBuf>,
}

impl GitCheckpoints {
    pub(super) fn select(&self) -> Result<Selection> {
        let exclude = patterns(&self.root, ".veronaignore")?;
        let include = patterns(&self.root, ".worktreeinclude")?;
        let git = metadata(&self.root.join(".git"))?.is_some();
        let tracked = if git {
            self.paths(true, &["--cached"])?
        } else {
            BTreeSet::new()
        };
        let mut paths = self.paths(git, &["--others", "--exclude-standard"])?;
        if !include.is_empty() {
            let ignored = self.paths(git, &["--others", "--ignored", "--exclude-standard"])?;
            paths.extend(ignored.into_iter().filter(|p| matches(&include, p)));
        }
        paths.extend(tracked.iter().cloned());
        let mut selected = Selection {
            files: BTreeMap::new(),
            skipped: Vec::new(),
            tracked,
        };
        for path in paths {
            if matches(&exclude, &path) || !self.plain_parents(&path)? {
                continue;
            }
            let Some(meta) = metadata(&self.root.join(&path))? else {
                // A tracked deletion belongs in neither the tree nor the
                // size-limit report.
                continue;
            };
            if meta.is_dir() {
                // A Git link belongs to the nested checkout.
                continue;
            }
            ensure!(
                meta.is_file() || meta.is_symlink(),
                "unsupported checkpoint file {}",
                path.display()
            );
            if !selected.tracked.contains(&path) && meta.len() > self.limit {
                selected.skipped.push(path);
            } else {
                selected.files.insert(path, mode(&meta));
            }
        }
        Ok(selected)
    }

    fn paths(&self, checkout: bool, flags: &[&str]) -> Result<BTreeSet<PathBuf>> {
        let mut command = tree::git(&self.root);
        if !checkout {
            // Don't discover a containing checkout when the supplied root
            // is a plain directory. Still respect standard Git ignore rules.
            command
                .env("GIT_DIR", &self.database)
                .env("GIT_WORK_TREE", &self.root);
        }
        let bytes = tree::run(command.args(["ls-files", "-z"]).args(flags))?;
        bytes
            .split(|&b| b == 0)
            .filter(|p| !p.is_empty() && !p.ends_with(b"/"))
            .map(tree::relative)
            .collect()
    }

    /// Re-evaluate proposed removals against the old selection as well.
    /// Editing an ignore file can expose a pre-existing, uncovered file as
    /// a current addition. Never delete it just because the rules changed.
    pub(super) fn protect_excluded(
        &self,
        files: &Files,
        current: &Selection,
        remove: &mut BTreeSet<PathBuf>,
    ) -> Result<()> {
        if remove.is_empty() {
            return Ok(());
        }
        let temp = tempfile::tempdir_in(&self.database)?;
        let root = temp.path();
        let repo = tree::open(&self.database)?;
        for (relative, entry) in files {
            if entry.mode == tree::SYMLINK
                || !(relative.ends_with(".gitignore")
                    || relative == Path::new(".worktreeinclude")
                    || relative == Path::new(".veronaignore"))
            {
                continue;
            }
            let path = root.join(relative);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(path, &repo.find_blob(entry.id)?.data)?;
        }
        let exclude = patterns(root, ".veronaignore")?;
        let include = patterns(root, ".worktreeinclude")?;
        remove.retain(|path| !matches(&exclude, path));
        let mut input = tempfile::tempfile_in(root)?;
        for path in remove
            .iter()
            .filter(|p| !current.tracked.contains(*p) && !matches(&include, p))
        {
            input.write_all(&gix::path::into_bstr(path.as_path())?)?;
            input.write_all(&[0])?;
        }
        if input.stream_position()? == 0 {
            return Ok(());
        }
        input.rewind()?;
        let output = tree::git(root)
            .env("GIT_DIR", &self.database)
            .env("GIT_WORK_TREE", root)
            .args(["check-ignore", "--no-index", "-z", "--stdin"])
            .stdin(input)
            .output()?;
        // Git uses 1 when none of the paths matched.
        ensure!(
            matches!(output.status.code(), Some(0 | 1)),
            "could not verify saved ignore rules"
        );
        for name in output.stdout.split(|&b| b == 0).filter(|s| !s.is_empty()) {
            remove.remove(&tree::relative(name)?);
        }
        Ok(())
    }

    // A tracked directory might since have been replaced with a symlink.
    // Never open an old index path through it or through a nested checkout.
    pub(super) fn plain_parents(&self, relative: &Path) -> Result<bool> {
        let mut parent = self.root.clone();
        let mut parts = relative.iter().peekable();
        while let Some(name) = parts.next() {
            if parts.peek().is_none() {
                break;
            }
            parent.push(name);
            if !metadata(&parent)?.is_some_and(|m| m.is_dir())
                || metadata(&parent.join(".git"))?.is_some()
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

fn patterns(root: &Path, name: &str) -> Result<Gitignore> {
    let path = root.join(name);
    let mut builder = GitignoreBuilder::new(root);
    if let Some(meta) = metadata(&path)? {
        ensure!(meta.is_file(), "expected a regular {name} file");
        if let Some(error) = builder.add(&path) {
            return Err(error.into());
        }
    }
    Ok(builder.build()?)
}

fn matches(patterns: &Gitignore, path: &Path) -> bool {
    patterns
        .matched_path_or_any_parents(path, false)
        .is_ignore()
}

fn mode(meta: &fs::Metadata) -> u32 {
    if meta.is_symlink() {
        return tree::SYMLINK;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o100 != 0 {
            return tree::EXECUTABLE;
        }
    }
    tree::REGULAR
}
