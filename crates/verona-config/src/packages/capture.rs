//! Open exactly the package input approved during discovery (#1579).

use std::{
    fs::{self, File, Metadata},
    io::{self, Read},
    path::Path,
    sync::Arc,
};

use verona_types::{ByteSize, links::LinkWalk};

use super::{
    Budget, DiscoveryGate, MANIFEST, MAX_BYTES, MAX_DEPTH, MAX_FILES, PackageError, PackageFile,
};
use crate::{
    boundary::{Located, PathBoundary},
    canonical::CanonicalPath,
};

/// Use real directories as package boundaries. A link in a source file's
/// path can still resolve within the package.
pub(super) fn directory(
    parent: &PathBoundary,
    path: &Path,
    gate: Option<&DiscoveryGate<'_>>,
) -> Result<PathBoundary, PackageError> {
    let Some(target) = locate(parent, path, false)? else {
        return Err(PackageError::Missing);
    };
    if target.as_path() != path || !fs::symlink_metadata(path)?.is_dir() {
        return Err(PackageError::FileType);
    }
    if let Some(check) = gate {
        check(path, &target)?;
    }
    let boundary = PathBoundary::resolve(path)?;
    if boundary.path() != &target {
        return Err(PackageError::Changed);
    }
    Ok(boundary)
}

fn locate(
    boundary: &PathBoundary,
    path: &Path,
    source: bool,
) -> Result<Option<CanonicalPath>, PackageError> {
    let root = boundary.path().as_path();
    let target = match boundary.locate(path)? {
        Located::Inside(target) => target,
        Located::Missing(_) => return Ok(None),
        Located::Outside(_) => return Err(PackageError::Outside),
    };
    let mut walk = LinkWalk::new(path, Some(root));
    while let Some(entry) = walk.entry().map(Path::to_owned) {
        // An absolute link can walk down from the filesystem root again.
        if !entry.starts_with(root) && !root.starts_with(&entry) {
            return Err(PackageError::Outside);
        }
        let metadata = fs::symlink_metadata(&entry)?;
        let link = metadata
            .is_symlink()
            .then(|| fs::read_link(&entry))
            .transpose()?;
        if source && metadata.is_dir() && entry.starts_with(root) && entry != root {
            match fs::symlink_metadata(entry.join(MANIFEST)) {
                Ok(_) => return Err(PackageError::Nested),
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
        }
        walk.found(link)?;
    }
    let walked = walk.finish();
    for hop in walked.hops {
        for name in hop.names() {
            // A prefix mismatch is the boundary decision itself.
            let Ok(relative) = name.strip_prefix(root) else {
                return Err(PackageError::Outside);
            };
            if relative.components().count() > MAX_DEPTH {
                return Err(PackageError::Limit);
            }
        }
    }
    if walked.existing != target.as_path() {
        return Err(PackageError::Changed);
    }
    Ok(Some(target))
}

pub(super) fn read(
    boundary: &PathBoundary,
    name: &PackageFile,
    gate: Option<&DiscoveryGate<'_>>,
    budget: &mut Budget,
    limit: ByteSize,
) -> Result<Option<Arc<[u8]>>, PackageError> {
    let path = boundary.path().as_path().join(name.as_str());
    let Some(target) = locate(boundary, &path, true)? else {
        return Ok(None);
    };
    let before = fs::symlink_metadata(&target)?;
    if !before.is_file() {
        return Err(PackageError::FileType);
    }
    let cap = limit.get().min(MAX_BYTES.get() - budget.bytes);
    if budget.files >= MAX_FILES || before.len() > cap {
        return Err(PackageError::Limit);
    }
    if let Some(check) = gate {
        check(&path, &target)?;
    }
    let file = open(&target, &before)?;
    let mut contents = Vec::new();
    (&file).take(cap + 1).read_to_end(&mut contents)?;
    let size = ByteSize::from_len(contents.len()).get();
    if size > cap {
        return Err(PackageError::Limit);
    }
    if size != before.len() || locate(boundary, &path, true)?.as_ref() != Some(&target) {
        return Err(PackageError::Changed);
    }
    unchanged(&before, &file.metadata()?)?;
    unchanged(&before, &fs::symlink_metadata(target)?)?;
    budget.files += 1;
    budget.bytes += size;
    Ok(Some(contents.into()))
}

// Walk down the canonical spelling with directory descriptors. Substituting
// a link for any component after the policy check must not redirect the open.
// NONBLOCK also keeps a substituted FIFO from hanging the scan.
#[cfg(unix)]
fn open(target: &CanonicalPath, before: &Metadata) -> Result<File, PackageError> {
    use rustix::fs::{Mode, OFlags, openat};

    let mut directory = File::open("/")?;
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let mut parts = target.as_path().iter().skip(1).peekable();
    while let Some(name) = parts.next() {
        let mode = if parts.peek().is_some() {
            flags | OFlags::DIRECTORY
        } else {
            flags
        };
        directory =
            File::from(openat(&directory, name, mode, Mode::empty()).map_err(io::Error::from)?);
    }
    unchanged(before, &directory.metadata()?)?;
    Ok(directory)
}

#[cfg(unix)]
fn unchanged(before: &Metadata, now: &Metadata) -> Result<(), PackageError> {
    use std::os::unix::fs::MetadataExt;
    if !now.is_file()
        || now.nlink() != 1
        || (
            before.dev(),
            before.ino(),
            before.len(),
            before.ctime(),
            before.ctime_nsec(),
        ) != (
            now.dev(),
            now.ino(),
            now.len(),
            now.ctime(),
            now.ctime_nsec(),
        )
    {
        return Err(PackageError::Changed);
    }
    Ok(())
}

#[cfg(not(unix))]
fn open(_: &CanonicalPath, _: &Metadata) -> Result<File, PackageError> {
    Err(PackageError::Unsupported)
}

#[cfg(not(unix))]
fn unchanged(_: &Metadata, _: &Metadata) -> Result<(), PackageError> {
    Err(PackageError::Unsupported)
}
