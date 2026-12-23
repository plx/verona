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

use std::ffi::OsStr;
use std::sync::Arc;

use ::ignore::WalkBuilder;
use verona_tools::context::ReadPathFilter;
use verona_types::layout::GIT_MARKER;

use crate::visibility::VisibleWalk;

/// Version-control metadata directories, which the tools never look inside
/// when [`IgnoreOptions::skip_vcs_dirs`] is set.
pub const VCS_DIRS: &[&str] = &[GIT_MARKER, ".hg", ".jj", ".svn"];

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
    /// A walker over the directory `visible` was made for. It skips what
    /// these options ignore, what `visible` hides and what `read_filter`, the
    /// session's permission rules, does not allow.
    ///
    /// The walker is otherwise left at its defaults, so callers can add
    /// sorting, depth limits, overrides or file types. It asks both filters
    /// with a [`filter_entry`](WalkBuilder::filter_entry) predicate, so a
    /// caller must not set another. An override can bring back an entry that
    /// these options ignore, but not one that a filter leaves out.
    pub(crate) fn filtered_walk(
        &self,
        visible: &VisibleWalk,
        read_filter: Option<Arc<dyn ReadPathFilter>>,
    ) -> WalkBuilder {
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
        let skip_vcs = self.skip_vcs_dirs;
        let visible = visible.clone();
        builder.filter_entry(move |entry| {
            let is_dir = entry.file_type().is_some_and(|kind| kind.is_dir());
            (!skip_vcs || !is_vcs_dir_name(entry.file_name()))
                && !visible.hides(entry.path(), is_dir)
                && read_filter
                    .as_ref()
                    .is_none_or(|policy| policy.allows(entry.path()))
        });
        builder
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
    use std::fs;
    use std::path::{Path, PathBuf};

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
            .filtered_walk(&visible, None)
            .build()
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
