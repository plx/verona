//! Personal project settings: one person's configuration for one project,
//! shared by every worktree of it. Owned by #347.
//!
//! The personal file is the [`Layer::Personal`](crate::layer::Layer::Personal) layer. It sits between the
//! project's shared file and the checkout's local file, so a narrower scope
//! wins:
//!
//! | Layer | File | Applies to |
//! | --- | --- | --- |
//! | `user` | the user file | you, in every project |
//! | `project` | `.verona/config.toml` | everyone, in this project |
//! | `personal` | `<config>/projects/<key>/config.toml` | you, in this project and every worktree of it |
//! | `local` | `.verona/config.local.toml` | you, in this checkout only |
//!
//! The file lives under Verona's config directory (see [`crate::paths`]), never
//! in the project, so it cannot be committed, survives `git clean`, and needs no
//! ignore rules. Nothing in it comes from the repository, so it is the place
//! for settings such as "this MCP server in this project, just for me", and
//! its rules need no workspace trust.
//!
//! # Project identity
//!
//! The file's `<key>` is the [`project_key`] of the project's
//! [`ProjectIdentity`]: the path the project root has in the repository's
//! main checkout. For a main checkout, or a directory outside any git
//! repository, that is the canonical root itself. For a linked worktree
//! (`git worktree add`) it is the matching path in the main checkout, found
//! without running git:
//!
//! 1. The nearest `.git` entry at or above the root is a regular file that
//!    reads `gitdir: <admin>`.
//! 2. The admin directory has a `commondir` file naming the repository's
//!    common git directory, and the admin directory sits directly under that
//!    directory's `worktrees/`.
//! 3. The admin directory's `gitdir` file points back to this checkout's
//!    `.git` file.
//!
//! The main checkout is the common directory's parent when the common
//! directory is named `.git`. Otherwise, as for a bare repository, the
//! common directory itself stands in for it.
//!
//! Step 3 means a checkout borrows a project's identity only when that
//! project's repository lists the checkout as one of its worktrees. A
//! directory that merely claims to be a worktree, such as an unpacked
//! archive with a crafted `.git` file or a `.git` symlink into a real
//! worktree, gets its own identity, so it cannot read another project's
//! personal settings. Any other `.git` file (a submodule, or a checkout made
//! with `--separate-git-dir`) also leaves the checkout with its own identity.
//! A file or path in these steps that does not exist counts as absent, but
//! any other error reading one is returned rather than taken as "not a
//! linked worktree" (see [`ProjectIdentity::resolve`]).
//!
//! The identity follows the main checkout's path, so moving a repository
//! leaves its personal file behind. The header that
//! [`StorageLayout::ensure_personal_file`] writes names the project's path,
//! so a person can find the file and move it by hand.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use verona_types::{ConfigRoot, layout::GIT_MARKER};

use crate::canonical::CanonicalPath;
use crate::paths::{
    PROJECTS_DIR, PathsError, ProjectKey, READ_GIT, StorageLayout, create_dir, if_exists,
    project_key,
};

/// The personal file's name, inside the project's personal directory.
pub const PERSONAL_FILE: &str = "config.toml";

/// Which project a checkout belongs to, for personal settings.
///
/// Every linked worktree of a repository resolves to the same identity as the
/// matching directory of its main checkout. See the module documentation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectIdentity {
    root: CanonicalPath,
    path: PathBuf,
    key: ProjectKey,
    linked: bool,
}

impl ProjectIdentity {
    /// The identity of the project at `root`, which is canonicalized first.
    ///
    /// Git metadata that does not describe a linked worktree of a repository
    /// that lists this checkout is not an error, and the checkout keeps its
    /// own identity. That covers a `.git` file without a `gitdir:` line, a
    /// back-link that does not match, an admin directory outside the
    /// repository's `worktrees/`, text that is not UTF-8, and a file or path
    /// that does not exist. Any other I/O error is returned.
    ///
    /// # Errors
    ///
    /// Returns [`PathsError::Io`] if `root` cannot be canonicalized, for
    /// example because it does not exist, or if, while checking for a linked
    /// worktree, the nearest `.git` entry, its admin directory's `commondir`
    /// or `gitdir` file, or a path one of them names exists but cannot be read
    /// or canonicalized.
    pub fn resolve(root: impl AsRef<Path>) -> Result<Self, PathsError> {
        let root = root.as_ref();
        let canonical = CanonicalPath::resolve(root).map_err(|source| PathsError::Io {
            action: "canonicalize project root",
            path: root.to_path_buf(),
            source,
        })?;
        Self::for_canonical_root(canonical)
    }

    /// The identity of the project at `root`. This reads the `.git` entries at
    /// and above it.
    fn for_canonical_root(root: CanonicalPath) -> Result<Self, PathsError> {
        let main = main_checkout_path(&root)?;
        let linked = main.is_some();
        let path = main.unwrap_or_else(|| root.as_path().to_path_buf());
        let key = project_key(&path);
        Ok(Self {
            root,
            path,
            key,
            linked,
        })
    }

    /// The identity of the project whose settings are read from `root`, for
    /// its personal file and its remembered approvals.
    ///
    /// The root is canonicalized first, as [`ProjectIdentity::resolve`] does.
    /// Pass the working directory to that function instead when you look for
    /// the project's data directory.
    ///
    /// # Errors
    ///
    /// Returns [`PathsError::Io`] as [`ProjectIdentity::resolve`] does.
    pub fn for_config_root(root: &ConfigRoot) -> Result<Self, PathsError> {
        Self::resolve(root.as_path())
    }

    /// The canonical root this identity was resolved from.
    #[must_use]
    pub fn root(&self) -> &Path {
        self.root.as_path()
    }

    /// The project's path in its main checkout. Equal to [`Self::root`]
    /// except in a linked worktree.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The project's key, [`project_key`] of [`Self::path`].
    #[must_use]
    pub fn key(&self) -> &ProjectKey {
        &self.key
    }

    /// Whether the root is inside a linked worktree, so that the identity
    /// came from the main checkout.
    #[must_use]
    pub fn is_linked_worktree(&self) -> bool {
        self.linked
    }

    /// The comment Verona writes at the top of a new personal file. It names
    /// the project's path and says what the file is for.
    #[must_use]
    pub fn header(&self) -> String {
        // A TOML comment cannot hold control characters other than tab.
        let path: String = self
            .path
            .display()
            .to_string()
            .chars()
            .map(|c| if c.is_control() && c != '\t' { '?' } else { c })
            .collect();
        format!(
            "# Verona personal settings for the project at:\n\
             #   {path}\n\
             #\n\
             # These settings are yours alone. They apply in this project and in\n\
             # every worktree of it, override the project's .verona/config.toml,\n\
             # and are overridden in one checkout by its .verona/config.local.toml.\n"
        )
    }
}

impl StorageLayout {
    /// The directory that holds every project's personal directory,
    /// `<config>/projects`.
    #[must_use]
    pub fn personal_projects_dir(&self) -> PathBuf {
        self.config_dir().join(PROJECTS_DIR)
    }

    /// The personal file for a project, `<config>/projects/<key>/config.toml`.
    /// Pass it to [`crate::load::Loader::personal_file`].
    #[must_use]
    pub fn personal_file(&self, identity: &ProjectIdentity) -> PathBuf {
        self.personal_projects_dir()
            .join(identity.key().as_str())
            .join(PERSONAL_FILE)
    }

    /// Creates the project's personal file if it does not exist yet, with
    /// [`ProjectIdentity::header`] as its only content, and returns its path.
    /// An existing file is left alone.
    ///
    /// The directories are created as [`StorageLayout::ensure`] creates the
    /// roots. On Unix the file is readable only by its owner, because
    /// personal settings can hold credentials, such as an MCP server's
    /// environment.
    ///
    /// # Errors
    ///
    /// Returns [`PathsError::Io`] if a directory or the file cannot be
    /// created or written.
    pub fn ensure_personal_file(&self, identity: &ProjectIdentity) -> Result<PathBuf, PathsError> {
        let path = self.personal_file(identity);
        if let Some(dir) = path.parent() {
            create_dir(dir)?;
        }
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let io_error = |action, source| PathsError::Io {
            action,
            path: path.clone(),
            source,
        };
        match options.open(&path) {
            Ok(mut file) => file
                .write_all(identity.header().as_bytes())
                .map_err(|source| io_error("write personal settings file", source))?,
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(source) => return Err(io_error("create personal settings file", source)),
        }
        Ok(path)
    }
}

/// The path `root` has in its repository's main checkout, when `root` is in
/// a linked worktree that the repository lists. `None` otherwise.
fn main_checkout_path(root: &CanonicalPath) -> Result<Option<PathBuf>, PathsError> {
    let root = root.as_path();
    for checkout in root.ancestors() {
        let dot_git = checkout.join(GIT_MARKER);
        // Do not follow a symlink: the back-link check compares against this
        // checkout's own `.git` file.
        let Some(meta) = if_exists(fs::symlink_metadata(&dot_git), READ_GIT, &dot_git)? else {
            continue;
        };
        // A `.git` directory, a symlink or anything else: the nearest
        // repository is not a linked worktree.
        if !meta.file_type().is_file() {
            return Ok(None);
        }
        let Some(main) = linked_worktree_main(&dot_git)? else {
            return Ok(None);
        };
        let Ok(rel) = root.strip_prefix(checkout) else {
            return Ok(None);
        };
        return Ok(Some(if rel.as_os_str().is_empty() {
            main
        } else {
            main.join(rel)
        }));
    }
    Ok(None)
}

/// The main checkout of the linked worktree whose `.git` file is `dot_git`,
/// when the worktree's admin directory lists it. See the module docs.
fn linked_worktree_main(dot_git: &Path) -> Result<Option<PathBuf>, PathsError> {
    let Some(checkout) = dot_git.parent() else {
        return Ok(None);
    };
    let Some(text) = read_utf8(dot_git)? else {
        return Ok(None);
    };
    let Some(gitdir) = text.lines().find_map(|line| line.strip_prefix("gitdir:")) else {
        return Ok(None);
    };
    let Some(admin) = canonical(&checkout.join(gitdir.trim()))? else {
        return Ok(None);
    };

    let Some(common) = read_path(&admin, "commondir")? else {
        return Ok(None);
    };
    let Some(worktrees) = canonical(&common.join("worktrees"))? else {
        return Ok(None);
    };
    if admin.parent() != Some(worktrees.as_path()) {
        return Ok(None);
    }
    if read_path(&admin, "gitdir")?.as_deref() != Some(dot_git) {
        return Ok(None);
    }

    Ok(if common.file_name() == Some(GIT_MARKER.as_ref()) {
        common.parent().map(Path::to_path_buf)
    } else {
        Some(common)
    })
}

/// Reads the file `name` in `dir`, which holds one path, relative to `dir`
/// when not absolute, and canonicalizes that path.
fn read_path(dir: &Path, name: &str) -> Result<Option<PathBuf>, PathsError> {
    let Some(text) = read_utf8(&dir.join(name))? else {
        return Ok(None);
    };
    let line = text.lines().next().unwrap_or_default().trim();
    if line.is_empty() {
        return Ok(None);
    }
    // `canonicalize` also resolves the `..` segments these files usually hold.
    canonical(&dir.join(line))
}

/// The text of the file at `path`. `None` if it does not exist or is not
/// UTF-8, because such a file does not describe a linked worktree.
fn read_utf8(path: &Path) -> Result<Option<String>, PathsError> {
    Ok(if_exists(fs::read(path), READ_GIT, path)?.and_then(|bytes| String::from_utf8(bytes).ok()))
}

/// The canonical form of `path`, or `None` if it does not exist.
fn canonical(path: &Path) -> Result<Option<PathBuf>, PathsError> {
    if_exists(path.canonicalize(), "canonicalize Git metadata path", path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use verona_testkit::checkout::config_root;

    /// A temporary directory, removed on drop. Its path is resolved (macOS
    /// `/var` is a link), so it matches the resolved paths identities record.
    struct TempRoot {
        path: PathBuf,
        _dir: tempfile::TempDir,
    }

    impl TempRoot {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("create temp dir");
            let path = dir.path().canonicalize().expect("canonical temp dir");
            Self { path, _dir: dir }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    /// Lays out what `git init` and `git worktree add` leave on disk: a main
    /// checkout at `main` and a linked worktree named `name` at `worktree`.
    fn git_worktree(main: &Path, worktree: &Path, name: &str) {
        let admin = main.join(".git/worktrees").join(name);
        fs::create_dir_all(&admin).expect("admin dir");
        fs::create_dir_all(worktree).expect("worktree dir");
        fs::write(admin.join("commondir"), "../..\n").expect("commondir");
        fs::write(
            admin.join("gitdir"),
            format!("{}\n", worktree.join(".git").display()),
        )
        .expect("gitdir");
        fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", admin.display()),
        )
        .expect(".git file");
    }

    #[test]
    fn a_plain_directory_is_its_own_project() {
        let tmp = TempRoot::new();
        let identity = ProjectIdentity::resolve(tmp.path()).expect("resolves");
        assert_eq!(identity.root(), tmp.path());
        assert_eq!(identity.path(), tmp.path());
        assert_eq!(identity.key(), &project_key(tmp.path()));
        assert!(!identity.is_linked_worktree());
    }

    #[test]
    fn a_main_checkout_is_named_by_its_own_path() {
        let tmp = TempRoot::new();
        let main = tmp.path().join("repo");
        fs::create_dir_all(main.join(".git")).expect("mkdir");
        fs::create_dir(main.join("sub")).expect("mkdir sub");
        let identity = ProjectIdentity::resolve(&main).expect("resolves");
        assert_eq!(identity.path(), main);
        assert_eq!(identity.key(), &project_key(&main));

        // Another spelling of the directory is the same project.
        let roundabout = ProjectIdentity::resolve(main.join("sub/..")).expect("resolves");
        assert_eq!(roundabout, identity);
        assert_eq!(roundabout.root(), main);
    }

    #[test]
    fn a_linked_worktree_shares_the_main_checkouts_identity() {
        let tmp = TempRoot::new();
        let main = tmp.path().join("repo");
        let worktree = tmp.path().join("repo-feature");
        git_worktree(&main, &worktree, "repo-feature");

        let from_main = ProjectIdentity::resolve(&main).expect("main");
        let from_worktree = ProjectIdentity::resolve(&worktree).expect("worktree");
        assert_eq!(from_worktree.root(), worktree);
        assert_eq!(from_worktree.path(), main);
        assert_eq!(from_worktree.key(), from_main.key());
        assert!(from_worktree.is_linked_worktree());
        assert!(!from_main.is_linked_worktree());
    }

    #[test]
    fn a_config_root_has_the_identity_of_its_canonical_path() {
        let tmp = TempRoot::new();
        let main = tmp.path().join("repo");
        let worktree = tmp.path().join("repo-feature");
        git_worktree(&main, &worktree, "repo-feature");
        let identity = |path: &Path| ProjectIdentity::for_config_root(&config_root(path));

        let expected = ProjectIdentity::resolve(&worktree).expect("worktree");
        assert!(expected.is_linked_worktree());
        // Another spelling of the root is not another project.
        for path in [&worktree, &main.join("../repo-feature")] {
            assert_eq!(identity(path).expect("resolves"), expected);
        }
        let missing = identity(&tmp.path().join("missing"));
        assert!(matches!(missing, Err(PathsError::Io { .. })), "{missing:?}");
    }

    #[test]
    fn a_subdirectory_maps_to_the_same_subdirectory_of_the_main_checkout() {
        let tmp = TempRoot::new();
        let main = tmp.path().join("repo");
        let worktree = tmp.path().join("wt");
        git_worktree(&main, &worktree, "wt");
        fs::create_dir_all(main.join("crates/app")).expect("mkdir");
        fs::create_dir_all(worktree.join("crates/app")).expect("mkdir");

        let from_worktree = ProjectIdentity::resolve(worktree.join("crates/app")).expect("wt");
        let from_main = ProjectIdentity::resolve(main.join("crates/app")).expect("main");
        assert_eq!(from_worktree.path(), main.join("crates/app"));
        assert_eq!(from_worktree.key(), from_main.key());
        // A subproject is a different project from the repository root.
        assert_ne!(
            from_main.key(),
            ProjectIdentity::resolve(&main).expect("root").key()
        );
    }

    #[test]
    fn relative_links_resolve_against_their_own_directories() {
        // Git 2.48 and later can write relative links
        // (`worktree.useRelativePaths`).
        let tmp = TempRoot::new();
        let main = tmp.path().join("repo");
        let worktree = tmp.path().join("wt");
        let admin = main.join(".git/worktrees/wt");
        fs::create_dir_all(&admin).expect("admin");
        fs::create_dir_all(&worktree).expect("worktree");
        fs::write(admin.join("commondir"), "../..").expect("commondir");
        fs::write(admin.join("gitdir"), "../../../../wt/.git").expect("gitdir");
        fs::write(worktree.join(".git"), "gitdir: ../repo/.git/worktrees/wt").expect(".git");

        let identity = ProjectIdentity::resolve(&worktree).expect("resolves");
        assert_eq!(identity.path(), main);
    }

    #[test]
    fn worktrees_of_a_bare_repository_share_the_git_directory() {
        let tmp = TempRoot::new();
        let bare = tmp.path().join("repo.git");
        let one = tmp.path().join("one");
        let two = tmp.path().join("two");
        for (worktree, name) in [(&one, "one"), (&two, "two")] {
            let admin = bare.join("worktrees").join(name);
            fs::create_dir_all(&admin).expect("admin");
            fs::create_dir_all(worktree).expect("worktree");
            fs::write(admin.join("commondir"), "../..\n").expect("commondir");
            fs::write(
                admin.join("gitdir"),
                format!("{}\n", worktree.join(".git").display()),
            )
            .expect("gitdir");
            fs::write(
                worktree.join(".git"),
                format!("gitdir: {}\n", admin.display()),
            )
            .expect(".git");
        }
        let one = ProjectIdentity::resolve(&one).expect("one");
        let two = ProjectIdentity::resolve(&two).expect("two");
        assert_eq!(one.path(), bare);
        assert_eq!(one.key(), two.key());
    }

    #[test]
    fn a_claimed_worktree_that_the_repository_does_not_list_keeps_its_own_identity() {
        let tmp = TempRoot::new();
        let main = tmp.path().join("repo");
        let worktree = tmp.path().join("real");
        git_worktree(&main, &worktree, "real");
        let admin = main.join(".git/worktrees/real");

        // An unpacked archive whose `.git` file points at the real worktree's
        // admin directory.
        let impostor = tmp.path().join("impostor");
        fs::create_dir_all(&impostor).expect("mkdir");
        fs::write(
            impostor.join(".git"),
            format!("gitdir: {}\n", admin.display()),
        )
        .expect(".git");
        let identity = ProjectIdentity::resolve(&impostor).expect("resolves");
        assert_eq!(identity.path(), impostor);
        assert!(!identity.is_linked_worktree());

        // One that brings its own admin directory, outside the repository's
        // `worktrees/`, with a back-link to itself.
        let forged = tmp.path().join("forged");
        let forged_admin = forged.join("admin");
        fs::create_dir_all(&forged_admin).expect("mkdir");
        fs::write(
            forged_admin.join("commondir"),
            format!("{}\n", main.join(".git").display()),
        )
        .expect("commondir");
        fs::write(
            forged_admin.join("gitdir"),
            format!("{}\n", forged.join(".git").display()),
        )
        .expect("gitdir");
        fs::write(forged.join(".git"), "gitdir: admin\n").expect(".git");
        assert_eq!(
            ProjectIdentity::resolve(&forged).expect("resolves").path(),
            forged
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_git_symlink_into_a_real_worktree_keeps_its_own_identity() {
        let tmp = TempRoot::new();
        let main = tmp.path().join("repo");
        let worktree = tmp.path().join("real");
        git_worktree(&main, &worktree, "real");

        let impostor = tmp.path().join("impostor");
        fs::create_dir_all(&impostor).expect("mkdir");
        std::os::unix::fs::symlink(worktree.join(".git"), impostor.join(".git")).expect("symlink");
        assert_eq!(
            ProjectIdentity::resolve(&impostor)
                .expect("resolves")
                .path(),
            impostor
        );
    }

    #[test]
    fn other_git_files_keep_their_own_identity() {
        let tmp = TempRoot::new();
        // A submodule: the `.git` file points at a git directory with no
        // `commondir`.
        let modules = tmp.path().join("super/.git/modules/sub");
        let sub = tmp.path().join("super/sub");
        fs::create_dir_all(&modules).expect("mkdir");
        fs::create_dir_all(&sub).expect("mkdir");
        fs::write(sub.join(".git"), format!("gitdir: {}\n", modules.display())).expect(".git");
        assert_eq!(ProjectIdentity::resolve(&sub).expect("sub").path(), sub);

        // Not a `gitdir:` file at all.
        let odd = tmp.path().join("odd");
        fs::create_dir_all(&odd).expect("mkdir");
        fs::write(odd.join(".git"), "nonsense").expect(".git");
        assert_eq!(ProjectIdentity::resolve(&odd).expect("odd").path(), odd);
    }

    #[test]
    fn content_that_does_not_describe_a_worktree_keeps_its_own_identity() {
        let tmp = TempRoot::new();
        let no_gitdir = tmp.path().join("no-gitdir");
        fs::create_dir_all(&no_gitdir).expect("mkdir");
        fs::write(no_gitdir.join(".git"), "worktree: elsewhere\n").expect(".git");
        let identity = ProjectIdentity::resolve(&no_gitdir).expect("no gitdir line");
        assert_eq!(identity.path(), no_gitdir);
        assert!(!identity.is_linked_worktree());

        let latin1 = tmp.path().join("latin1");
        fs::create_dir_all(&latin1).expect("mkdir");
        fs::write(latin1.join(".git"), b"gitdir: latin\xe9\n").expect(".git");
        assert_eq!(
            ProjectIdentity::resolve(&latin1).expect("not UTF-8").path(),
            latin1
        );

        // A link to an admin directory that does not exist.
        let dangling = tmp.path().join("dangling");
        fs::create_dir_all(&dangling).expect("mkdir");
        fs::write(
            dangling.join(".git"),
            "gitdir: ../repo/.git/worktrees/gone\n",
        )
        .expect(".git");
        assert_eq!(
            ProjectIdentity::resolve(&dangling)
                .expect("missing admin")
                .path(),
            dangling
        );
    }

    #[test]
    fn unreadable_worktree_metadata_is_an_error() {
        let tmp = TempRoot::new();
        let main = tmp.path().join("repo");
        let worktree = tmp.path().join("wt");
        git_worktree(&main, &worktree, "wt");
        let commondir = main.join(".git/worktrees/wt/commondir");
        fs::remove_file(&commondir).expect("remove commondir");
        // A directory gives an I/O error other than "not found" when read,
        // even for root, which file permissions would not stop.
        fs::create_dir(&commondir).expect("commondir directory");

        let err = ProjectIdentity::resolve(&worktree).expect_err("unreadable commondir");
        assert!(
            matches!(&err, PathsError::Io { path, .. } if *path == commondir),
            "{err}"
        );
        fs::create_dir(worktree.join("sub")).expect("mkdir sub");
        let err = ProjectIdentity::resolve(worktree.join("sub"))
            .expect_err("unreadable commondir below the root");
        assert!(matches!(err, PathsError::Io { .. }), "{err}");

        // The main checkout does not read the worktree's admin directory.
        assert_eq!(
            ProjectIdentity::resolve(&main)
                .expect("main checkout")
                .path(),
            main
        );
    }

    #[test]
    fn the_nearest_git_entry_decides() {
        // A main checkout nested inside a linked worktree is its own project.
        let tmp = TempRoot::new();
        let main = tmp.path().join("repo");
        let worktree = tmp.path().join("wt");
        git_worktree(&main, &worktree, "wt");
        let nested = worktree.join("vendor/lib");
        fs::create_dir_all(nested.join(".git")).expect("mkdir");
        assert_eq!(
            ProjectIdentity::resolve(&nested).expect("nested").path(),
            nested
        );
    }

    #[test]
    fn a_missing_root_is_an_error() {
        let tmp = TempRoot::new();
        let err = ProjectIdentity::resolve(tmp.path().join("nope")).expect_err("missing");
        assert!(matches!(err, PathsError::Io { .. }), "{err}");
    }

    #[test]
    fn the_personal_file_sits_under_the_config_directory() {
        let layout = StorageLayout::under_home("/vh");
        let main = Path::new("/home/ada/src/verona");
        let identity = ProjectIdentity {
            root: CanonicalPath::resolve(Path::new("/")).expect("the root exists"),
            path: main.into(),
            key: project_key(main),
            linked: true,
        };
        assert_eq!(
            layout.personal_file(&identity),
            Path::new("/vh/config/projects/verona-691889fcb8e66f2b/config.toml")
        );
        assert_eq!(
            layout.personal_projects_dir(),
            Path::new("/vh/config/projects")
        );
    }

    #[test]
    fn ensure_personal_file_writes_a_header_once() {
        let tmp = TempRoot::new();
        let layout = StorageLayout::under_home(tmp.path().join("vh"));
        let identity = ProjectIdentity::resolve(tmp.path()).expect("resolves");

        let path = layout.ensure_personal_file(&identity).expect("create");
        assert_eq!(path, layout.personal_file(&identity));
        let text = fs::read_to_string(&path).expect("read");
        assert_eq!(text, identity.header());
        assert!(text.contains(&tmp.path().display().to_string()), "{text}");
        let parsed: toml::Table = toml::from_str(&text).expect("the header is valid TOML");
        assert!(parsed.is_empty());

        fs::write(&path, "[roles]\n").expect("edit");
        layout.ensure_personal_file(&identity).expect("again");
        assert_eq!(fs::read_to_string(&path).expect("read"), "[roles]\n");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).expect("metadata").permissions().mode();
            assert_eq!(mode & 0o077, 0, "personal file is owner-only: {mode:o}");
        }
    }

    #[test]
    fn the_header_is_valid_toml_whatever_the_path() {
        let identity = ProjectIdentity {
            root: CanonicalPath::resolve(Path::new("/")).expect("the root exists"),
            path: "/w/a\nb".into(),
            key: project_key(Path::new("/w/a\nb")),
            linked: false,
        };
        let header = identity.header();
        assert!(header.contains("/w/a?b"), "{header}");
        toml::from_str::<toml::Table>(&header).expect("valid TOML");
    }
}
