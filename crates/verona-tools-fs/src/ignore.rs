//! Search rules for the file tools: what a walk skips.
//!
//! Owned by #63 (file access layer: encodings, binary detection, ignore
//! rules, read tracking).
//!
//! [`IgnoreOptions`] says which rules apply: `.gitignore` (with
//! `.git/info/exclude` and Git's global excludes file), `.ignore`, hidden
//! files and version-control directories. The two kinds of file use gitignore
//! syntax and apply to the directory they are in and everything below it. A
//! deeper file wins over a shallower one, and within a directory `.ignore`
//! wins over `.gitignore`.
//!
//! These rules only keep files out of searches and listings. A tool may still
//! read or change such a file when it is asked for by name. Which paths are
//! off limits altogether is for [`crate::visibility`] to say. A walk applies
//! both: `IgnoreOptions::filtered_walk` takes the filter that a
//! `PathVisibility` made for the directory.
//!
//! The `ignore` crate opens these files itself and does not look first at what
//! they are, so a named pipe in the place of one would block a walk (#1322).
//! `IgnoreOptions::filtered_walk` therefore checks each directory before the
//! crate goes into it. [`crate::visibility`] has the rule for one that is not
//! a regular file.
//!
//! The crate also goes on without the patterns of a file that it cannot open,
//! and does not report it. So the same check opens each file once, and the
//! result says which patterns do not apply (#1546).

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{BufRead as _, BufReader, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use ::ignore::{DirEntry, Error, Walk, WalkBuilder};
use verona_tools::context::ReadPathFilter;
use verona_tools::result::ToolError;
use verona_types::layout::GIT_MARKER;

use crate::visibility::{VisibleWalk, is_absence};

/// Version-control metadata directories, which the tools never look inside
/// when [`IgnoreOptions::skip_vcs_dirs`] is set.
pub const VCS_DIRS: &[&str] = &[GIT_MARKER, ".hg", ".jj", ".svn"];

/// Git's own ignore file, in a repository's `.git` directory.
pub(crate) const GIT_EXCLUDE: &str = "info/exclude";

/// Which search rules the file tools honor.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent switches, one per kind of rule, as in the ignore crate's WalkBuilder"
)]
pub struct IgnoreOptions {
    /// Honor `.gitignore` files and `.git/info/exclude`.
    pub git_ignore: bool,
    /// Also honor Git's global excludes file (`core.excludesFile`). Only
    /// applies when [`git_ignore`](Self::git_ignore) is set.
    pub git_global: bool,
    /// Honor `.ignore` files.
    pub dot_ignore: bool,
    /// Apply Git's rules only inside a Git repository, as Git and ripgrep
    /// do. This keeps a stray `.gitignore` in a parent directory, such as
    /// the home directory, from hiding files in unrelated projects. `.ignore`
    /// files apply everywhere.
    pub require_git: bool,
    /// Honor ignore files in the parent directories of the root, as Git does
    /// for a root below the top of a repository.
    pub parents: bool,
    /// Skip hidden files and directories, whose names start with a dot.
    pub skip_hidden: bool,
    /// Skip version-control metadata directories ([`VCS_DIRS`]), even when
    /// hidden files are included.
    pub skip_vcs_dirs: bool,
}

impl Default for IgnoreOptions {
    fn default() -> Self {
        Self {
            git_ignore: true,
            git_global: true,
            dot_ignore: true,
            require_git: true,
            parents: true,
            skip_hidden: true,
            skip_vcs_dirs: true,
        }
    }
}

impl IgnoreOptions {
    /// A walk over the directory `visible` was made for. It skips what
    /// these options ignore, what `visible` hides and what `read_filter`, the
    /// session's permission rules, does not allow. It shows a directory with
    /// an ignore file that is not a regular file, and nothing in it. A file with
    /// search rules that cannot be opened is kept for
    /// [`VisibleWalk::unread_rules_notice`].
    ///
    /// The walker is otherwise left at its defaults, so `set_up` can add
    /// sorting, depth limits, overrides or file types. It asks the filters
    /// with a [`filter_entry`](WalkBuilder::filter_entry) predicate, so
    /// `set_up` must not set another. An override can bring back an entry that
    /// these options ignore, but not one that a filter leaves out.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::Failed`], worded for the model, when an ignore
    /// file in the directory or above it is not a regular file.
    pub(crate) fn filtered_walk(
        &self,
        visible: &VisibleWalk,
        read_filter: Option<Arc<dyn ReadPathFilter>>,
        set_up: impl FnOnce(&mut WalkBuilder),
    ) -> Result<FilteredWalk, ToolError> {
        let start = visible.dir();
        // The walker reads the files above the start by its real name, even
        // without `parents` when Git's rules apply.
        let real = (self.parents || self.git_ignore)
            // absent-ok: the walker resolves it the same way, and reads no file
            // above a start that does not resolve.
            .then(|| start.canonicalize().ok())
            .flatten();
        let above = real.iter().flat_map(|real| real.ancestors().skip(1));
        for dir in above.chain([start]) {
            if let Some(file) = visible.irregular_in(dir, self.files_in(dir)) {
                return Err(visible.cannot_start(&file));
            }
            if self.parents || dir == start {
                let unread = self.unread_in(dir, start);
                visible.pass_over(start, dir, unread, read_filter.as_deref());
            }
        }

        let mut builder = WalkBuilder::new(visible.dir());
        builder
            .standard_filters(false)
            .hidden(self.skip_hidden)
            .parents(self.parents)
            .ignore(self.dot_ignore)
            .git_ignore(self.git_ignore)
            .git_exclude(self.git_ignore)
            .git_global(self.git_ignore && self.git_global)
            .require_git(self.require_git);
        visible.add_search_rules(&mut builder);
        set_up(&mut builder);
        let (options, visible) = (self.clone(), visible.clone());
        let closed = Arc::new(Mutex::new(VecDeque::new()));
        let found_closed = Arc::clone(&closed);
        builder.filter_entry(move |entry| {
            let is_dir = entry.file_type().is_some_and(|kind| kind.is_dir());
            let may_show = (!options.skip_vcs_dirs || !is_vcs_dir_name(entry.file_name()))
                && !visible.hides(entry.path(), is_dir)
                && read_filter
                    .as_ref()
                    .is_none_or(|policy| policy.allows(entry.path()));
            if !may_show || !is_dir {
                return may_show;
            }
            // This is the last question before the walker opens the ignore
            // files in the directory. Only leaving the directory out keeps it
            // from that, so `FilteredWalk` puts the entry back.
            let files = options.files_in(entry.path());
            let Some(file) = visible.irregular_in(entry.path(), files) else {
                let dir = entry.path();
                let unread = options.unread_in(dir, dir);
                visible.pass_over(dir, dir, unread, read_filter.as_deref());
                return true;
            };
            visible.close(entry.path(), file);
            found_closed
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push_back(entry.clone());
            false
        });
        Ok(FilteredWalk {
            walk: builder.build(),
            closed,
            ready: VecDeque::new(),
        })
    }

    /// The files with search rules that the walker opens for the directory
    /// `dir`, if they are there.
    fn files_in(&self, dir: &Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        if self.dot_ignore {
            files.push(dir.join(".ignore"));
        }
        if self.git_ignore {
            files.push(dir.join(".gitignore"));
            files.extend(exclude_file(dir));
        }
        files
    }

    /// The files with search rules in the directory `dir` that are there and
    /// cannot be opened, if their patterns would apply to what is in the
    /// directory `below`, which is `dir` or somewhere in it. Ask only after
    /// [`VisibleWalk::irregular_in`], since opening a pipe would wait.
    fn unread_in(&self, dir: &Path, below: &Path) -> Vec<(PathBuf, ErrorKind)> {
        let mut unread = Vec::new();
        for file in self.files_in(dir) {
            let Err(error) = File::open(&file) else {
                continue;
            };
            // A directory counts as empty, whether or not it can be opened.
            // One that may not be searched does not tell whether it has the
            // file.
            if is_absence(&error)
                || fs::symlink_metadata(&file).is_err()
                || fs::metadata(&file).is_ok_and(|found| found.is_dir())
            {
                continue;
            }
            let is_git = !file.ends_with(".ignore");
            if !is_git || !self.require_git || is_in_repository_of(dir, below) {
                unread.push((file, error.kind()));
            }
        }
        unread
    }
}

/// Whether Git's rules in `dir` apply to what is in `below`. They do up to the
/// top of the nearest repository.
fn is_in_repository_of(dir: &Path, below: &Path) -> bool {
    // A directory that has gone away has no rules.
    let (Ok(dir), Ok(below)) = (dir.canonicalize(), below.canonicalize()) else {
        return false;
    };
    let is_top = |at: &&Path| at.join(GIT_MARKER).exists() || at.join(".jj").exists();
    let top = below.ancestors().find(is_top);
    top.is_some_and(|top| dir.starts_with(top))
}

/// The `info/exclude` file of the repository whose top is `dir`, found as the
/// `ignore` crate finds it. In a linked worktree, `.git` is a file that leads
/// to it through another one, `commondir`. If that is not a regular file, it
/// is the answer, since the crate opens it.
fn exclude_file(dir: &Path) -> Option<PathBuf> {
    let git = dir.join(GIT_MARKER);
    // absent-ok: without a `.git` to look at, the crate opens no exclude file.
    if !fs::metadata(&git).ok()?.is_file() {
        return Some(git.join(GIT_EXCLUDE));
    }
    let admin = PathBuf::from(first_line(&git)?.strip_prefix("gitdir: ")?);
    let common = admin.join("commondir");
    // absent-ok: nor does it without a `commondir`.
    if !fs::metadata(&common).ok()?.is_file() {
        return Some(common);
    }
    let line = first_line(&common)?;
    let common = if line.starts_with('.') {
        admin.join(line)
    } else {
        PathBuf::from(line)
    };
    Some(common.join(GIT_EXCLUDE))
}

fn first_line(file: &Path) -> Option<String> {
    // absent-ok: the crate goes no further either when it cannot read one.
    BufReader::new(File::open(file).ok()?).lines().next()?.ok()
}

/// The entries of a walk, in its order, from [`IgnoreOptions::filtered_walk`].
pub(crate) struct FilteredWalk {
    walk: Walk,
    /// The directories that the walker has just left out because of an ignore
    /// file that is not a regular file.
    closed: Arc<Mutex<VecDeque<DirEntry>>>,
    /// The entries to give out before the walker goes on.
    ready: VecDeque<Result<DirEntry, Error>>,
}

impl Iterator for FilteredWalk {
    type Item = Result<DirEntry, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.ready.is_empty() {
            let found = self.walk.next();
            // The walker came past these on the way to what it found.
            let mut closed = self.closed.lock().unwrap_or_else(PoisonError::into_inner);
            self.ready.extend(closed.drain(..).map(Ok));
            self.ready.extend(found);
        }
        self.ready.pop_front()
    }
}

/// Whether `name` is a version-control metadata directory name
/// ([`VCS_DIRS`]).
#[must_use]
pub fn is_vcs_dir_name(name: &OsStr) -> bool {
    VCS_DIRS.iter().any(|vcs| name == OsStr::new(vcs))
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use verona_exec::env::Environment as _;
    use verona_exec::local::LocalEnvironment;

    use super::*;
    use crate::glob::tests::{Workspace, hermetic};
    use crate::visibility::PathVisibility;

    /// A repository exercising every kind of rule.
    pub(crate) fn sample_repo() -> Workspace {
        let dir = Workspace::new();
        dir.mkdir(".git/info");
        dir.write(".git/HEAD", "ref: refs/heads/main\n");
        dir.write(".git/info/exclude", "*.excluded\n");
        dir.write(".gitignore", "target/\n*.log\n!keep.log\n/root-only.txt\n");
        dir.write(".ignore", "scratch/\n");
        dir.write(".veronaignore", "secrets/\n.env\n*.pem\n");
        dir.write(".env", "TOKEN=1\n");
        dir.write(".github/workflows/ci.yml", "on: push\n");
        dir.write("README.md", "# hi\n");
        dir.write("root-only.txt", "x\n");
        dir.write("app.log", "log\n");
        dir.write("keep.log", "kept\n");
        dir.write("notes.excluded", "x\n");
        dir.write("target/debug/app", "bin\n");
        dir.write("scratch/tmp.txt", "x\n");
        dir.write("secrets/key.txt", "x\n");
        dir.write("src/main.rs", "fn main() {}\n");
        dir.write("src/root-only.txt", "x\n");
        dir.write("src/server.pem", "x\n");
        dir.write("src/gen/.gitignore", "*.rs\n!keep.rs\n");
        dir.write("src/gen/out.rs", "x\n");
        dir.write("src/gen/keep.rs", "x\n");
        dir.write("src/gen/.ignore", "!out.rs\n");
        dir
    }

    /// Every file and directory under `root`, relative to it, found without
    /// any ignore rules.
    pub(crate) fn all_paths(root: &Path) -> Vec<(PathBuf, bool)> {
        let mut found = Vec::new();
        let mut pending = vec![root.to_path_buf()];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(&dir).expect("read dir") {
                let entry = entry.expect("dir entry");
                let path = entry.path();
                let is_dir = entry.file_type().expect("file type").is_dir();
                found.push((
                    path.strip_prefix(root).expect("under root").to_path_buf(),
                    is_dir,
                ));
                if is_dir {
                    pending.push(path);
                }
            }
        }
        found
    }

    /// What a walk does with a path.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Status {
        /// The walk visits it.
        Included,
        /// The search rules skip it. A tool may still read it by name.
        Ignored,
        /// The model may not see it.
        Hidden,
    }

    /// What a walk over all of `root` does with each path in it.
    async fn statuses(
        options: &IgnoreOptions,
        visibility: &PathVisibility,
        root: &Path,
    ) -> BTreeMap<PathBuf, Status> {
        let env = LocalEnvironment::new(root).expect("environment");
        let root = env.roots().primary();
        let visible = visibility.walk(&env, root, ".").await.expect("may walk");
        let walked: BTreeSet<PathBuf> = options
            .filtered_walk(&visible, None, |_| ())
            .expect("may start")
            .map(|entry| {
                let entry = entry.expect("walk entry");
                let relative = entry.path().strip_prefix(root).expect("under root");
                relative.to_path_buf()
            })
            .collect();
        let mut found = BTreeMap::new();
        for (path, is_dir) in all_paths(root) {
            let hidden = visibility
                .exclusion(&env, &root.join(&path), is_dir)
                .await
                .is_some();
            let status = match (walked.contains(&path), hidden) {
                (true, false) => Status::Included,
                (false, false) => Status::Ignored,
                (false, true) => Status::Hidden,
                (true, true) => panic!("the walk shows {}, which is hidden", path.display()),
            };
            found.insert(path, status);
        }
        found
    }

    async fn assert_statuses(
        options: &IgnoreOptions,
        visibility: &PathVisibility,
        repo: &Workspace,
        expected: &[(&str, Status)],
    ) {
        let found = statuses(options, visibility, repo.path()).await;
        for (path, status) in expected {
            assert_eq!(found.get(Path::new(path)), Some(status), "{path}");
        }
    }

    /// A walk leaves out what the filter hides and nothing that it brings
    /// back, when case does not matter. Git's rules ignore case with it.
    #[tokio::test]
    async fn a_walk_ignores_case_with_the_filter() {
        let repo = Workspace::new();
        repo.mkdir(".git");
        repo.write(".gitignore", "BUILD/\n");
        repo.write(".veronaignore", "*.KEY\n!Keep.key\n!BUILD/\n");
        repo.write("sub/some.key", "x\n");
        repo.write("sub/keep.key", "x\n");
        repo.write("sub/.gitignore", "*.LOG\n");
        repo.write("sub/app.log", "x\n");
        repo.write("build/out", "x\n");
        for (ignores_case, expected) in [
            (
                true,
                [
                    ("sub/some.key", Status::Hidden),
                    ("sub/keep.key", Status::Included),
                    ("sub/app.log", Status::Ignored),
                    ("build/out", Status::Included),
                ],
            ),
            (
                false,
                [
                    ("sub/some.key", Status::Included),
                    ("sub/keep.key", Status::Included),
                    ("sub/app.log", Status::Included),
                    ("build/out", Status::Included),
                ],
            ),
        ] {
            if !ignores_case && repo.path().join(".VERONAIGNORE").exists() {
                // The filter ignores case on such a volume all the same.
                continue;
            }
            let filter = PathVisibility::default().case_insensitive(ignores_case);
            assert_statuses(&hermetic(), &filter, &repo, &expected).await;
        }
    }

    #[tokio::test]
    async fn gitignore_rules() {
        assert_statuses(
            &hermetic(),
            &PathVisibility::default(),
            &sample_repo(),
            &[
                ("README.md", Status::Included),
                ("src/main.rs", Status::Included),
                ("app.log", Status::Ignored),
                // A negated pattern re-includes a file.
                ("keep.log", Status::Included),
                // Everything under an ignored directory is ignored.
                ("target/debug/app", Status::Ignored),
                ("target", Status::Ignored),
                // An anchored pattern only matches at its own level.
                ("root-only.txt", Status::Ignored),
                ("src/root-only.txt", Status::Included),
                // `.git/info/exclude` is honored.
                ("notes.excluded", Status::Ignored),
                // A nested `.gitignore` adds rules for its directory.
                ("src/gen/keep.rs", Status::Included),
            ],
        )
        .await;
    }

    #[tokio::test]
    async fn dot_ignore_rules() {
        let repo = sample_repo();
        let visibility = PathVisibility::default();
        // `.ignore` beats `.gitignore` in the same directory.
        let expected = [
            ("scratch/tmp.txt", Status::Ignored),
            ("src/gen/out.rs", Status::Included),
        ];
        assert_statuses(&hermetic(), &visibility, &repo, &expected).await;

        let options = IgnoreOptions {
            dot_ignore: false,
            ..hermetic()
        };
        let expected = [
            ("scratch/tmp.txt", Status::Included),
            ("src/gen/out.rs", Status::Ignored),
        ];
        assert_statuses(&options, &visibility, &repo, &expected).await;
    }

    #[tokio::test]
    async fn the_walk_leaves_out_what_the_model_may_not_see() {
        let repo = sample_repo();
        let options = hermetic();
        let expected = [
            ("secrets", Status::Hidden),
            ("secrets/key.txt", Status::Hidden),
            ("src/server.pem", Status::Hidden),
            (".env", Status::Hidden),
        ];
        assert_statuses(&options, &PathVisibility::default(), &repo, &expected).await;

        // The file name is configurable.
        repo.write(".agentignore", "README.md\n");
        let other = PathVisibility::from_ignore_files(vec![".agentignore".parse().expect("name")]);
        let expected = [
            ("README.md", Status::Hidden),
            ("secrets/key.txt", Status::Included),
        ];
        assert_statuses(&options, &other, &repo, &expected).await;

        // And can be turned off.
        let expected = [
            ("README.md", Status::Included),
            ("secrets/key.txt", Status::Included),
        ];
        assert_statuses(&options, &PathVisibility::everything(), &repo, &expected).await;
    }

    /// An ignore file that hides paths can also bring back into a listing what
    /// the search rules leave out.
    #[tokio::test]
    async fn a_negated_pattern_wins_over_the_search_rules() {
        let repo = sample_repo();
        repo.write(
            ".veronaignore",
            "secrets/\n!app.log\n!.github/\n!scratch/\n",
        );
        let expected = [
            ("app.log", Status::Included),
            (".github/workflows/ci.yml", Status::Included),
            ("scratch/tmp.txt", Status::Included),
            ("target", Status::Ignored),
            ("secrets/key.txt", Status::Hidden),
        ];
        assert_statuses(&hermetic(), &PathVisibility::default(), &repo, &expected).await;
    }

    #[tokio::test]
    async fn hidden_and_vcs_paths() {
        let repo = sample_repo();
        let visibility = PathVisibility::default();
        let expected = [
            (".github/workflows/ci.yml", Status::Ignored),
            (".git/HEAD", Status::Ignored),
        ];
        assert_statuses(&hermetic(), &visibility, &repo, &expected).await;

        let options = IgnoreOptions {
            skip_hidden: false,
            ..hermetic()
        };
        let expected = [
            (".github/workflows/ci.yml", Status::Included),
            (".git/HEAD", Status::Ignored),
            (".git", Status::Ignored),
        ];
        assert_statuses(&options, &visibility, &repo, &expected).await;
        assert!(!is_vcs_dir_name(OsStr::new(".GIT")));

        let options = IgnoreOptions {
            skip_hidden: false,
            skip_vcs_dirs: false,
            ..hermetic()
        };
        assert_statuses(
            &options,
            &visibility,
            &repo,
            &[(".git/HEAD", Status::Included)],
        )
        .await;
    }

    #[tokio::test]
    async fn gitignore_needs_a_repository_by_default() {
        let dir = Workspace::new();
        dir.write(".gitignore", "*.log\n");
        dir.write(".ignore", "*.tmp\n");
        dir.write("a.log", "");
        dir.write("a.tmp", "");
        let visibility = PathVisibility::default();
        let expected = [("a.log", Status::Included), ("a.tmp", Status::Ignored)];
        assert_statuses(&hermetic(), &visibility, &dir, &expected).await;

        let options = IgnoreOptions {
            require_git: false,
            ..hermetic()
        };
        assert_statuses(&options, &visibility, &dir, &[("a.log", Status::Ignored)]).await;
    }

    #[tokio::test]
    async fn rules_from_parent_directories_apply() {
        let repo = sample_repo();
        repo.write("src/debug.log", "");
        let src = repo.path().join("src");
        let options = IgnoreOptions {
            parents: false,
            ..hermetic()
        };
        // The option is for the search rules. What the model may not see does
        // not depend on where a walk starts.
        for (options, log) in [(hermetic(), Status::Ignored), (options, Status::Included)] {
            let found = statuses(&options, &PathVisibility::default(), &src).await;
            assert_eq!(found[Path::new("debug.log")], log);
            assert_eq!(found[Path::new("server.pem")], Status::Hidden);
        }
    }

    /// That holds for a search rule. An ignore file that hides paths must be
    /// valid as a whole (`visibility::tests`).
    #[tokio::test]
    async fn a_valid_pattern_beside_an_invalid_one_applies() {
        let dir = Workspace::new();
        dir.write(".ignore", "{a,b\nok.txt\n");
        dir.write("ok.txt", "");
        dir.write("other.txt", "");
        let expected = [("ok.txt", Status::Ignored), ("other.txt", Status::Included)];
        assert_statuses(&hermetic(), &PathVisibility::default(), &dir, &expected).await;
    }
}

/// Ignore files that are not regular files (#1322).
#[cfg(test)]
#[cfg(unix)]
mod irregular_files {
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use serde_json::{Value, json};
    use tokio_util::sync::CancellationToken;
    use verona_tools::context::ToolContext;
    use verona_tools::result::ToolResult;
    use verona_tools::tool::Tool;

    use super::*;
    use crate::glob::tests::{ONE_LEFT_OUT, Workspace, context, hermetic, one_unread};
    use crate::glob::{GlobConfig, GlobTool};
    use crate::grep::{GrepConfig, GrepTool};
    use crate::list::{ListConfig, ListTool};

    /// Every ignore file that a walk reads, by its place in a directory.
    const READ_BY_A_WALK: [&str; 4] = [
        ".veronaignore",
        ".ignore",
        ".gitignore",
        ".git/info/exclude",
    ];

    #[expect(
        clippy::disallowed_methods,
        reason = "a test helper that ends at once, and no crate here makes a pipe on macOS"
    )]
    fn mkfifo(path: &Path) {
        fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
        let made = std::process::Command::new("mkfifo").arg(path).status();
        assert!(made.expect("run mkfifo").success());
    }

    /// `glob`, `list` and `grep`, each with a call that comes to every file in
    /// `path`.
    fn walks(path: &str) -> [(Box<dyn Tool>, Value); 3] {
        let glob = GlobTool::with_config(GlobConfig {
            ignore: hermetic(),
            ..GlobConfig::default()
        });
        let list = ListTool::with_config(ListConfig {
            ignore: hermetic(),
            ..ListConfig::default()
        });
        let grep = GrepTool::with_config(GrepConfig {
            ignore: hermetic(),
            ..GrepConfig::default()
        });
        [
            (Box::new(glob), json!({"path": path, "pattern": "**/*"})),
            (Box::new(list), json!({"path": path, "depth": 9})),
            (Box::new(grep), json!({"path": path, "pattern": "x"})),
        ]
    }

    /// Runs a call and fails if it does not end soon. It runs on a thread that
    /// nothing waits for, because a walk that is blocked on a pipe also blocks
    /// the end of its runtime.
    #[expect(
        clippy::disallowed_methods,
        reason = "the thread is left behind if its call never ends, which recv_timeout reports"
    )]
    fn call_in_time(
        tool: Box<dyn Tool>,
        ctx: ToolContext,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        let name = tool.name().to_owned();
        let (send, ended) = mpsc::channel();
        thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            send.send(runtime.block_on(tool.call(&ctx, args)))
                .expect("the test receiver is waiting for the call");
        });
        ended
            .recv_timeout(Duration::from_secs(10))
            .unwrap_or_else(|_| panic!("{name} did not end"))
    }

    /// What the model gets from a call in `root`.
    fn answer(tool: Box<dyn Tool>, root: &Path, args: Value) -> ToolResult {
        call_in_time(tool, context(root), args).unwrap_or_else(ToolError::into_result)
    }

    /// What `glob`, `list` and `grep` say about `path`.
    fn walked(root: &Path, path: &str) -> [ToolResult; 3] {
        walks(path).map(|(tool, args)| answer(tool, root, args))
    }

    /// A walk does not open a pipe to read patterns from it, which would wait
    /// for a writer. It leaves out what is in the directory and says so.
    #[test]
    fn a_walk_opens_no_pipe_in_the_place_of_an_ignore_file() {
        for file in READ_BY_A_WALK {
            let repo = Workspace::new();
            repo.mkdir(".git");
            for path in ["a.txt", "sub/deep/b.txt", "sub/c.txt", "z.txt"] {
                repo.write(path, "x\n");
            }
            let file = format!("sub/{file}");
            mkfifo(&repo.path().join(&file));
            let notice = one_unread(&file, "it is not a regular file");
            let [glob, list, grep] = walked(repo.path(), ".");
            assert_eq!(glob.joined_text(), format!("a.txt\nz.txt\n\n{notice}"));
            // The directory itself keeps its place.
            assert_eq!(
                list.joined_text(),
                format!("a.txt\nsub/\nz.txt\n\n{notice}")
            );
            assert_eq!(grep.joined_text(), format!("a.txt\nz.txt\n{notice}"));
            for result in [glob, list] {
                assert_eq!(result.structured.expect("structured")["incomplete"], true);
            }

            // A listing that does not go into the directory needs no such file.
            let [_, (tool, _), _] = walks(".");
            let list = answer(tool, repo.path(), json!({"depth": 1}));
            assert_eq!(list.joined_text(), "a.txt\nsub/\nz.txt");
        }
    }

    /// The files that a walk needs for its start are those in it and above it.
    #[test]
    fn a_walk_does_not_start_below_a_pipe_in_the_place_of_an_ignore_file() {
        for name in READ_BY_A_WALK {
            for at in ["", "src"] {
                let repo = Workspace::new();
                repo.write("src/in/a.txt", "x\n");
                let file = Path::new(at).join(name);
                mkfifo(&repo.path().join(&file));
                let expected = format!(
                    "the ignore file `{}` cannot be read: it is not a regular file.",
                    file.display()
                );
                for result in walked(repo.path(), "src") {
                    let text = result.joined_text();
                    assert!(result.is_error && text.contains(&expected), "{text}");
                }
                // A call that does not apply the search rules needs only the
                // file that hides paths.
                let [(glob, _), (list, _), _] = walks("src");
                let args = [json!({"pattern": "in/*"}), json!({"depth": 2})];
                for (tool, mut args) in [glob, list].into_iter().zip(args) {
                    args["path"] = "src".into();
                    args["include_ignored"] = true.into();
                    let result = answer(tool, repo.path(), args);
                    let text = result.joined_text();
                    assert_eq!(result.is_error, name == ".veronaignore", "{text}");
                    assert_eq!(text.contains("src/in/a.txt"), !result.is_error, "{text}");
                }
            }
        }
    }

    /// Neither can block, and a file with search rules hides nothing. People
    /// link one to `/dev/null` to turn it off.
    #[test]
    fn a_directory_or_the_null_device_holds_no_search_rules() {
        use std::os::unix::fs::symlink;

        for at in ["", "sub"] {
            for name in [".ignore", ".gitignore", ".git/info/exclude"] {
                for is_dir in [true, false] {
                    let repo = Workspace::new();
                    repo.mkdir(".git");
                    repo.write("a.txt", "x\n");
                    repo.write("sub/b.txt", "x\n");
                    let file = Path::new(at).join(name);
                    if is_dir {
                        repo.mkdir(&file.display().to_string());
                    } else {
                        let file = repo.path().join(&file);
                        fs::create_dir_all(file.parent().expect("parent")).expect("create parent");
                        symlink("/dev/null", file).expect("link");
                    }
                    let [glob, list, grep] = walked(repo.path(), ".");
                    let file = file.display();
                    assert_eq!(glob.joined_text(), "a.txt\nsub/b.txt", "{file}");
                    assert_eq!(list.joined_text(), "a.txt\nsub/\nsub/b.txt", "{file}");
                    assert_eq!(grep.joined_text(), "a.txt\nsub/b.txt", "{file}");
                }
            }
        }
    }

    /// In a linked worktree, `.git` is a file that says where to look for
    /// `info/exclude`.
    #[test]
    fn a_walk_opens_no_pipe_on_the_way_to_the_exclude_file_of_a_worktree() {
        for pipe in ["admin/commondir", "admin/common/info/exclude"] {
            let git = Workspace::new();
            let git = git.path().canonicalize().expect("real path");
            mkfifo(&git.join(pipe));
            if pipe != "admin/commondir" {
                fs::write(git.join("admin/commondir"), "./common\n").expect("write");
            }
            let repo = Workspace::new();
            repo.write("a.txt", "x\n");
            repo.write("sub/b.txt", "x\n");
            let admin = git.join("admin");
            repo.write("sub/.git", &format!("gitdir: {}\n", admin.display()));
            let [_, list, _] = walked(repo.path(), ".");
            let text = list.joined_text();
            assert!(text.starts_with("a.txt\nsub/\n\n[Left out"), "{text}");
            assert!(text.contains("it is not a regular file"), "{text}");
        }
    }

    /// The notice names no file in a hidden directory, where the `.git` file
    /// of a linked worktree can lead.
    #[test]
    fn a_notice_names_no_pipe_in_a_hidden_directory() {
        let place = |admin: &str| {
            let repo = Workspace::new();
            repo.write(".veronaignore", "vault/\n");
            repo.write("sub/b.txt", "x\n");
            let real = repo.path().canonicalize().expect("real path");
            let to_admin = real.join(admin);
            repo.write("sub/.git", &format!("gitdir: {}\n", to_admin.display()));
            // As Git writes it.
            repo.write(&format!("{admin}/commondir"), "../..\n");
            repo
        };
        for (admin, pipe, named) in [
            (
                "vault/key/worktrees/one",
                "vault/key/info/exclude",
                "sub/.git/info/exclude",
            ),
            (
                "open/key/worktrees/one",
                "open/key/info/exclude",
                "open/key/info/exclude",
            ),
        ] {
            let repo = place(admin);
            mkfifo(&repo.path().join(pipe));
            let notice = one_unread(named, "it is not a regular file");
            for result in walked(repo.path(), ".") {
                let text = result.joined_text();
                assert!(text.contains(&notice), "{text}");
                assert!(!text.contains("vault"), "{text}");
            }
        }
    }

    /// Only what the walk would open counts, and only a file that is there and
    /// is not a regular one.
    #[test]
    fn a_walk_goes_past_a_pipe_that_it_would_not_open() {
        use std::os::unix::fs::symlink;

        let repo = Workspace::new();
        repo.mkdir(".git");
        repo.write(".gitignore", "target/\n");
        repo.write(".veronaignore", "secrets/\n");
        mkfifo(&repo.path().join("secrets/.gitignore"));
        mkfifo(&repo.path().join("target/.gitignore"));
        repo.write("rules", "b.txt\n");
        repo.write("sub/b.txt", "x\n");
        repo.write("sub/c.txt", "x\n");
        symlink("../rules", repo.path().join("sub/.gitignore")).expect("link");
        symlink("missing", repo.path().join("sub/.ignore")).expect("link");
        let [_, list, _] = walked(repo.path(), ".");
        assert_eq!(
            list.joined_text(),
            format!("rules\nsub/\nsub/c.txt\n\n{ONE_LEFT_OUT}")
        );
    }

    /// The end of a result whose walk could not read the file `file`.
    fn one_passed_over(file: &str, problem: ErrorKind) -> String {
        format!("[The patterns of `{file}` do not apply, because it cannot be read: {problem}.]")
    }

    /// Makes a link that leads to itself. Nobody can open it, a superuser
    /// included. Returns the kind of the error.
    fn link_to_itself(path: &Path) -> ErrorKind {
        fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
        std::os::unix::fs::symlink(path.file_name().expect("name"), path).expect("link");
        File::open(path).expect_err("a loop").kind()
    }

    /// The walk goes on without the patterns, and the result says so once.
    #[test]
    fn a_result_names_a_file_with_search_rules_that_cannot_be_opened() {
        for at in ["", "sub"] {
            for name in [".ignore", ".gitignore", ".git/info/exclude"] {
                let repo = Workspace::new();
                repo.mkdir(".git");
                repo.write("a.txt", "x\n");
                repo.write("sub/b.txt", "x\n");
                repo.write("sub/deep/c.txt", "x\n");
                let file = Path::new(at).join(name);
                let problem = link_to_itself(&repo.path().join(&file));
                let file = file.display().to_string();
                let notice = one_passed_over(&file, problem);
                let [glob, list, grep] = walked(repo.path(), ".");
                let files = "a.txt\nsub/b.txt\nsub/deep/c.txt";
                assert_eq!(glob.joined_text(), format!("{files}\n\n{notice}"));
                assert_eq!(
                    list.joined_text(),
                    format!("a.txt\nsub/\nsub/b.txt\nsub/deep/\nsub/deep/c.txt\n\n{notice}")
                );
                assert_eq!(grep.joined_text(), format!("{files}\n{notice}"));
                // Nothing is missing from the result.
                for result in [glob, list] {
                    assert_eq!(result.structured.expect("structured")["incomplete"], false);
                }

                // A call that does not need the file does not mention it.
                let [_, (list, _), _] = walks(".");
                let result = answer(list, repo.path(), json!({"depth": 1}));
                let is_named = result.joined_text().contains(&notice);
                assert_eq!(is_named, at.is_empty(), "{file}");
                let [(glob, mut args), ..] = walks(".");
                args["include_ignored"] = true.into();
                let text = answer(glob, repo.path(), args).joined_text();
                assert!(!text.contains("do not apply"), "{text}");
            }
        }
    }

    /// A superuser can read the file all the same, and then its patterns
    /// apply.
    #[test]
    fn a_result_names_a_gitignore_without_read_permission() {
        use std::os::unix::fs::PermissionsExt as _;

        for file in [".gitignore", "sub/.gitignore"] {
            let repo = Workspace::new();
            repo.mkdir(".git");
            repo.write("sub/a.log", "x\n");
            repo.write("sub/b.txt", "x\n");
            repo.write(file, "*.log\n");
            let path = repo.path().join(file);
            fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).expect("permissions");
            let is_read = File::open(&path).is_ok();
            let notice = one_passed_over(file, ErrorKind::PermissionDenied);
            for result in walked(repo.path(), ".") {
                let text = result.joined_text();
                assert_eq!(text.contains("sub/a.log"), !is_read, "{text}");
                assert_eq!(text.contains(&notice), !is_read, "{text}");
            }
        }
    }

    /// A file above the start counts when its patterns would apply there.
    /// Those of Git end at the top of the nearest repository.
    #[test]
    fn a_result_names_a_file_above_the_start_only_when_its_patterns_would_apply() {
        for (name, top, is_named) in [
            (".gitignore", Some(".git"), true),
            (".gitignore", Some("src/.git"), false),
            (".gitignore", None, false),
            (".ignore", Some("src/.git"), true),
            (".ignore", None, true),
        ] {
            let repo = Workspace::new();
            if let Some(top) = top {
                repo.mkdir(top);
            }
            repo.write("src/a.txt", "x\n");
            let problem = link_to_itself(&repo.path().join(name));
            let notice = one_passed_over(name, problem);
            for result in walked(repo.path(), "src") {
                let text = result.joined_text();
                assert!(text.starts_with("src/a.txt"), "{text}");
                assert_eq!(text.contains(&notice), is_named, "{name} {top:?}: {text}");
            }
        }
    }

    /// A read rule that does not allow the files with one name.
    #[derive(Debug)]
    struct Without(&'static str);

    impl ReadPathFilter for Without {
        fn allows(&self, path: &Path) -> bool {
            !path.ends_with(self.0)
        }
    }

    /// Neither a file that the model may not see nor a link that goes through
    /// one is named.
    #[test]
    fn a_result_names_no_unread_file_that_the_model_may_not_see() {
        use std::os::unix::fs::symlink;

        for (hidden, denied, is_named) in [
            ("none", "none", true),
            (".gitignore", "none", false),
            ("vault/", "none", false),
            ("none", ".gitignore", false),
            ("none", "vault/rules", false),
        ] {
            let repo = Workspace::new();
            repo.mkdir(".git");
            repo.write(".veronaignore", &format!("{hidden}\n"));
            repo.write("sub/b.txt", "x\n");
            let problem = link_to_itself(&repo.path().join("vault/rules"));
            symlink("../vault/rules", repo.path().join("sub/.gitignore")).expect("link");
            let notice = one_passed_over("sub/.gitignore", problem);
            for (tool, args) in walks("sub") {
                let ctx = context(repo.path()).with_read_filter(Arc::new(Without(denied)));
                let text = call_in_time(tool, ctx, args)
                    .expect("a result")
                    .joined_text();
                assert!(text.starts_with("sub/b.txt"), "{text}");
                assert_eq!(
                    text.contains(&notice),
                    is_named,
                    "{hidden} {denied}: {text}"
                );
                assert_eq!(text.contains("do not apply"), is_named, "{text}");
            }
        }
    }

    /// However many files there are, the note stays short.
    #[test]
    fn a_result_names_only_the_first_unread_files() {
        let repo = Workspace::new();
        let [problem, ..] = ["a", "b", "c", "d", "e"].map(|dir| {
            repo.write(&format!("{dir}/x.txt"), "x\n");
            link_to_itself(&repo.path().join(dir).join(".ignore"))
        });
        let notice = format!(
            "[The patterns of 5 ignore files do not apply, because they cannot be read. \
             `a/.ignore`: {problem}. `b/.ignore`: {problem}. `c/.ignore`: {problem}. And 2 more.]"
        );
        for result in walked(repo.path(), ".") {
            let text = result.joined_text();
            assert!(text.ends_with(&notice), "{text}");
        }
    }

    /// A read rule that waits, as a file system that does not answer would.
    #[derive(Debug)]
    struct Stuck(CancellationToken);

    impl ReadPathFilter for Stuck {
        fn allows(&self, _: &Path) -> bool {
            self.0.cancel();
            thread::sleep(Duration::from_secs(3600));
            true
        }
    }

    /// The walk cannot look at the token while it waits, so the call goes on
    /// without it.
    #[test]
    fn an_interrupt_ends_a_call_whose_walk_is_blocked() {
        for (tool, args) in walks(".") {
            let repo = Workspace::new();
            repo.write("a.txt", "x\n");
            let ctx = context(repo.path());
            let stuck = Stuck(ctx.cancellation().clone());
            let ctx = ctx.with_read_filter(Arc::new(stuck));
            assert_eq!(call_in_time(tool, ctx, args), Err(ToolError::Cancelled));
        }
    }
}
