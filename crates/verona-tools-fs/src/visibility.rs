//! Which paths the model may see (#869).
//!
//! [`PathVisibility`] is the one filter that every tool asks when it takes or
//! lists a path. It says whether the path is off limits and words the refusal,
//! and the tools know nothing else about it. Only this module knows that
//! ignore files decide: files of gitignore patterns under the names in the
//! `visibility.ignore_files` setting, `.veronaignore` alone by default. A more
//! flexible filter can replace them here without a change to any tool.
//!
//! A person hides a path to keep the model away from it altogether. So the
//! file tools refuse to read, create, change or delete a hidden path, even
//! one the model names directly, and leave it out of what they list. Neither
//! a permission rule, a permission mode nor an approval changes that: the
//! scheduler asks the filter before it asks a person, and the tools ask it
//! again when they run. The way to give the model a file back is to change the
//! ignore file. This is a guardrail for Verona's own tools, not a security
//! boundary: a shell command does not ask the filter, and the filter sees the
//! links in a path as they are when it is asked.
//!
//! # Rules
//!
//! - An ignore file applies to the directory it is in and everything below
//!   it, in any directory, those above the workspace roots included. A deeper
//!   file wins over a shallower one of the same name.
//! - Files of different names count separately: a path is hidden when the
//!   files of any one name exclude it. So adding a name can only hide more.
//! - Every name a path has on the way is checked, not only the two ends. For
//!   each hop of symbolic-link resolution ([`verona_types::links`]) that is
//!   the full name the hop gives the file ([`Hop::names`]). So a link into a
//!   hidden directory is refused, and so is a chain of links that passes
//!   through one on the way back out. The entries of a listed directory are
//!   checked under every name of that directory. A listing does not follow a
//!   link among them, so it can show a link that leads to a hidden file.
//! - A name is judged by the rules of the deepest root that contains it. One
//!   in no root is left to path protection.
//! - A refusal is the same whether or not the file exists. A listing says how
//!   many entries it left out and names none of them. That number depends
//!   only on the directories the walk looked into, never on what the call
//!   searched for, so a search pattern cannot be used to guess a name.
//!
//! # Who asks
//!
//! - [`PathVisibility::refuse`] is the check for a tool that was handed a
//!   path: `read` and `view_image`, `edit`, `multi_edit`, `write` and
//!   `apply_patch`, and `grep` for a single file.
//! - `PathVisibility::walk` is the check for the directory that `glob`, `list`
//!   or `grep` walks, and gives them the filter for its entries.
//! - [`PathVisibility::exclusion`] is for a caller that needs the answer and not
//!   an error: the suggestions that `read` makes, and the diagnostics after an
//!   edit.
//! - [`PathVisibility::exclusion_of`] is for a caller that has followed the
//!   links already, with the path policy in `verona-permissions`: the `lsp`
//!   tool.
//! - [`PathVisibility::reason_to_refuse`] is for the scheduler in
//!   `verona-core`, which refuses a call that names a hidden path before it
//!   asks anyone to approve it (#873).
//!
//! File checkpoints have a list of ignore files of their own, which
//! `verona-checkpoint` reads only at the root of the checkout.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use ::ignore::{DirEntry, IncrementalIgnore, WalkBuilder};
use verona_exec::env::{Environment, FileKind, Roots};
use verona_tools::result::ToolError;
use verona_types::IgnoreFileName;
use verona_types::links::{Hop, LinkWalk, MAX_LINK_HOPS, TooManyLinks};

/// Which paths the model may see. See the [module documentation](self).
///
/// A host builds one and gives it to every tool, so that they agree. The
/// default hides what a `.veronaignore` file excludes.
///
/// ```
/// use verona_tools_fs::visibility::PathVisibility;
/// use verona_types::IgnoreFileName;
///
/// let default = PathVisibility::default();
/// assert_eq!(default, PathVisibility::from_ignore_files(vec![IgnoreFileName::default()]));
/// assert_ne!(default, PathVisibility::everything());
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathVisibility {
    ignore_files: Vec<IgnoreFileName>,
}

impl Default for PathVisibility {
    fn default() -> Self {
        Self::from_ignore_files(vec![IgnoreFileName::default()])
    }
}

/// A name that a path has on the way to its file.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Name {
    /// The name, absolute and normalized.
    path: PathBuf,
    /// Whether it names a directory. Patterns that end in `/` need to know.
    is_dir: bool,
    /// Whether it names the file itself. Otherwise it is a directory that the
    /// path goes through and climbs out of with `..`.
    is_end: bool,
}

impl PathVisibility {
    /// Hides what the ignore files with these names exclude.
    #[must_use]
    pub const fn from_ignore_files(names: Vec<IgnoreFileName>) -> Self {
        Self {
            ignore_files: names,
        }
    }

    /// Hides nothing.
    #[must_use]
    pub const fn everything() -> Self {
        Self::from_ignore_files(Vec::new())
    }

    /// Refuses a hidden path that a tool was handed.
    ///
    /// The tools that read or change one file ask as soon as they have
    /// resolved the path, so the answer is the same whether or not the file
    /// exists. `path` is the path as [`Environment::resolve`] returns it:
    /// absolute, with `.` and `..` removed lexically. `is_dir` says whether
    /// the tool expects a directory. `shown` names the path in the error, the
    /// way the model wrote it.
    ///
    /// A path with more than [`MAX_LINK_HOPS`] links on the way, such as a
    /// loop, is refused too, since its hops cannot all be checked. An
    /// environment without [host files](Environment::has_host_files) has no
    /// ignore files to read, so nothing is refused there.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::PermissionDenied`], worded for the model, when
    /// the path is hidden.
    pub async fn refuse(
        &self,
        env: &dyn Environment,
        path: &Path,
        is_dir: bool,
        shown: &str,
        access: AgentAccess,
    ) -> Result<(), ToolError> {
        match self.exclusion(env, path, is_dir).await {
            None => Ok(()),
            Some(exclusion) => Err(self.refusal(shown, exclusion, access, is_dir)),
        }
    }

    /// How `path` is hidden, or `None` when the model may see it.
    ///
    /// This is the check behind [`refuse`](Self::refuse), for a tool that
    /// needs the answer rather than an error, such as one that leaves hidden
    /// files out of a list of suggestions.
    pub async fn exclusion(
        &self,
        env: &dyn Environment,
        path: &Path,
        is_dir: bool,
    ) -> Option<AgentExclusion> {
        if self.hides_nothing_in(env) {
            return None;
        }
        let Ok(hops) = link_hops(env, path).await else {
            return Some(AgentExclusion::TooManyLinks);
        };
        self.judge(env.roots(), names_of(&hops, is_dir)).await.err()
    }

    /// Why a call may not name `path`, in the words that [`refuse`](Self::refuse)
    /// gives a tool, or `None` when it may.
    ///
    /// This is for a caller that sees the call before its tool does, and so
    /// does not know whether the tool takes a file or a directory. Like `read`,
    /// it takes `path` for a file first, so the answer is the same whether or
    /// not the path exists. A path that is a directory now is checked as one
    /// too, since a pattern that ends in `/` matches nothing else.
    pub async fn reason_to_refuse(
        &self,
        env: &dyn Environment,
        path: &Path,
        shown: &str,
        access: AgentAccess,
    ) -> Option<String> {
        if self.hides_nothing_in(env) {
            return None;
        }
        if let Some(exclusion) = self.exclusion(env, path, false).await {
            return Some(self.reason(shown, exclusion, access, false));
        }
        // A path that cannot be looked at is left to the tool, which reports
        // why.
        let found = env.metadata(path).await;
        if !found.is_ok_and(|found| found.kind == FileKind::Dir) {
            return None;
        }
        let exclusion = self.exclusion(env, path, true).await?;
        Some(self.reason(shown, exclusion, access, true))
    }

    /// Whether nothing in `env` is hidden, whatever its path, because no
    /// ignore file is listed or none can be read there.
    fn hides_nothing_in(&self, env: &dyn Environment) -> bool {
        self.ignore_files.is_empty() || !env.has_host_files()
    }

    /// How a path is hidden whose links the caller has followed already, or
    /// `None` when the model may see it.
    ///
    /// `names` are the names the path has, absolute and in order: the path as
    /// given, the name each link on the way gives it, and the path it leads
    /// to. A path without links has one. They are names on the local disk,
    /// which this reads, so call it off the async runtime.
    #[must_use]
    pub fn exclusion_of<'a>(
        &self,
        roots: &Roots,
        names: impl IntoIterator<Item = &'a Path>,
    ) -> Option<AgentExclusion> {
        let names: Vec<Name> = names
            .into_iter()
            .map(|name| Name {
                path: name.to_path_buf(),
                is_dir: name.is_dir(),
                is_end: true,
            })
            .collect();
        self.judge_blocking(roots, &names).err()
    }

    /// Runs [`judge_blocking`](Self::judge_blocking) off the async runtime.
    async fn judge(&self, roots: &Roots, names: Vec<Name>) -> Result<Vec<Rules>, AgentExclusion> {
        let (filter, roots) = (self.clone(), roots.clone());
        tokio::task::spawn_blocking(move || filter.judge_blocking(&roots, &names))
            .await
            // The check itself failed, which only a panic does: refuse rather
            // than let the path through unchecked.
            .unwrap_or(Err(AgentExclusion::Path))
    }

    /// Checks each name of a path, the first of which is the path as spelled
    /// and the last where it leads. Returns the rules for the names of the
    /// file itself, or how the path is hidden. This reads ignore files.
    fn judge_blocking(&self, roots: &Roots, names: &[Name]) -> Result<Vec<Rules>, AgentExclusion> {
        let (mut judged, mut hidden) = (Vec::new(), Vec::new());
        for (at, name) in names.iter().enumerate() {
            // Several hops can give the path the same name.
            if names[..at].contains(name) {
                continue;
            }
            let Some(mut rules) = self.rules_for(roots, &name.path) else {
                continue;
            };
            if rules.hide(Path::new(""), name.is_dir) {
                hidden.push(name);
            } else if name.is_end {
                judged.push(rules);
            }
        }
        let is_hidden = |name: Option<&Name>| name.is_some_and(|name| hidden.contains(&name));
        if hidden.is_empty() {
            Ok(judged)
        } else if is_hidden(names.first()) {
            Err(AgentExclusion::Path)
        } else if is_hidden(names.last()) {
            Err(AgentExclusion::Target)
        } else {
            Err(AgentExclusion::Route)
        }
    }

    /// The rules for `path`, an absolute path, and what is below it, or
    /// `None` when no root holds it.
    fn rules_for(&self, roots: &Roots, path: &Path) -> Option<Rules> {
        let root = roots.deepest(path)?;
        let by_file = self.ignore_files.iter().map(|file| rules_in(root, file));
        Some(Rules {
            path: path.strip_prefix(root).ok()?.to_path_buf(),
            by_file: by_file.collect(),
        })
    }

    /// Checks the directory `dir` that a tool is about to walk, as
    /// [`refuse`](Self::refuse) does, and returns the filter for its entries.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::PermissionDenied`], worded for the model, when
    /// the directory is hidden.
    pub(crate) async fn walk(
        &self,
        env: &dyn Environment,
        dir: &Path,
        shown: &str,
    ) -> Result<VisibleWalk, ToolError> {
        let judged = if self.hides_nothing_in(env) {
            Ok(Vec::new())
        } else {
            match link_hops(env, dir).await {
                Ok(hops) => self.judge(env.roots(), names_of(&hops, true)).await,
                Err(TooManyLinks) => Err(AgentExclusion::TooManyLinks),
            }
        };
        match judged {
            Ok(names) => Ok(VisibleWalk {
                dir: dir.to_path_buf(),
                filter: self.clone(),
                names: Arc::new(Mutex::new(names)),
            }),
            Err(exclusion) => Err(self.refusal(shown, exclusion, AgentAccess::Read, true)),
        }
    }

    /// A sentence for a tool description that tells the model which paths are
    /// off limits, or `None` when nothing is hidden. `refused` says what the
    /// tool will not do to them, such as `read` or `edited`.
    ///
    /// ```
    /// use verona_tools_fs::visibility::PathVisibility;
    ///
    /// let note = PathVisibility::default().note("read").unwrap();
    /// assert!(note.starts_with("Paths that a .veronaignore file excludes cannot be read,"));
    /// assert_eq!(PathVisibility::everything().note("read"), None);
    /// ```
    #[must_use]
    pub fn note(&self, refused: &str) -> Option<String> {
        self.sources().map(|file| {
            format!(
                "Paths that a {file} file excludes cannot be {refused}, whatever the permission \
                 rules or approvals say. Do not reach them another way, such as with a shell \
                 command; ask the user to change {file} if you need one."
            )
        })
    }

    /// The error, worded for the model, for a path that this filter hides.
    #[must_use]
    pub fn refusal(
        &self,
        shown: &str,
        exclusion: AgentExclusion,
        access: AgentAccess,
        is_dir: bool,
    ) -> ToolError {
        ToolError::permission_denied(self.reason(shown, exclusion, access, is_dir))
    }

    /// The sentence in [`refusal`](Self::refusal).
    fn reason(
        &self,
        shown: &str,
        exclusion: AgentExclusion,
        access: AgentAccess,
        is_dir: bool,
    ) -> String {
        let file = self.sources().unwrap_or_default();
        let verb = match (access, is_dir) {
            (AgentAccess::Read, false) => "read it",
            (AgentAccess::Read, true) => "look inside it",
            (AgentAccess::Write, _) => "create, change or delete it",
        };
        let what = match exclusion {
            AgentExclusion::Path => format!("`{shown}` is excluded by a {file} file"),
            AgentExclusion::Target => format!(
                "`{shown}` leads, through a symbolic link, to a path a {file} file excludes"
            ),
            AgentExclusion::Route => {
                format!("`{shown}` follows symbolic links through a path a {file} file excludes")
            }
            AgentExclusion::TooManyLinks => {
                return format!(
                    "`{shown}` goes through more than {MAX_LINK_HOPS} symbolic links, so it \
                     cannot be checked against {file} and the agent may not {verb}. The links on \
                     the way may form a loop."
                );
            }
        };
        format!(
            "{what}, so the agent may not {verb}. That file asks to keep the agent away from the \
             path, and no permission rule or approval overrides it. Ask the user to change {file} \
             if you need this path."
        )
    }

    /// The names of the ignore files for a sentence, such as `.one`, or
    /// `.one, .two or .three`.
    fn sources(&self) -> Option<String> {
        let names: Vec<&str> = self
            .ignore_files
            .iter()
            .map(IgnoreFileName::as_str)
            .collect();
        let (last, others) = names.split_last()?;
        Some(if others.is_empty() {
            (*last).to_owned()
        } else {
            format!("{} or {last}", others.join(", "))
        })
    }
}

/// Every name that `hops` give the file at the end of the path. `is_dir` says
/// whether that file is a directory.
fn names_of(hops: &[Hop], is_dir: bool) -> Vec<Name> {
    hops.iter()
        .flat_map(|hop| {
            // After its name for the file, a hop can give its own, which is a
            // directory that the rest of the path climbs out of.
            let names = hop.names().enumerate();
            names.map(|(at, path)| Name {
                path,
                is_dir: is_dir || at > 0,
                is_end: at == 0,
            })
        })
        .collect()
}

/// The rules that judge one name of a path, and what is below it.
#[derive(Debug)]
struct Rules {
    /// The name, relative to its root, and empty for the root itself.
    path: PathBuf,
    /// One matcher for each file name, relative to the root. Each reads the
    /// files of that name in every directory down to a path, and above the
    /// root, when it is asked about one, and keeps them.
    by_file: Vec<IncrementalIgnore>,
}

impl Rules {
    /// Whether any one matcher excludes the entry at `below` this name, or
    /// the name itself when `below` is empty. A root itself is never hidden.
    fn hide(&mut self, below: &Path, is_dir: bool) -> bool {
        let path = if below.as_os_str().is_empty() {
            self.path.clone()
        } else {
            self.path.join(below)
        };
        !path.as_os_str().is_empty()
            && self
                .by_file
                .iter_mut()
                .any(|rules| rules.matched(&path, is_dir).is_ignore())
    }
}

/// The matcher for the ignore files named `file` in `root`, in the
/// directories below it and in those above it.
#[expect(
    clippy::expect_used,
    reason = "a builder made with WalkBuilder::new has the one root"
)]
fn rules_in(root: &Path, file: &IgnoreFileName) -> IncrementalIgnore {
    let mut builder = WalkBuilder::new(root);
    builder
        .standard_filters(false)
        .parents(true)
        .add_custom_ignore_filename(file.as_str());
    let mut matchers = builder.build_matchers();
    matchers.pop().expect("one matcher for each root")
}

/// The filter for the entries of one walk, from [`PathVisibility::walk`].
/// Clones share the rules they have read.
#[derive(Clone, Debug)]
pub(crate) struct VisibleWalk {
    dir: PathBuf,
    filter: PathVisibility,
    /// The rules for each name of `dir`.
    names: Arc<Mutex<Vec<Rules>>>,
}

impl VisibleWalk {
    /// The directory the walk starts in.
    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// Whether the walk leaves out the entry at `path`, under any name of the
    /// directory it starts in.
    pub(crate) fn hides(&self, path: &Path, is_dir: bool) -> bool {
        let Ok(below) = path.strip_prefix(&self.dir) else {
            // Not an entry of this walk, so there is nothing to judge it by.
            return true;
        };
        let mut names = self.names.lock().unwrap_or_else(PoisonError::into_inner);
        names.iter_mut().any(|rules| rules.hide(below, is_dir))
    }

    /// Tells `builder`, which applies the search rules, about the ignore
    /// files. A pattern in one that starts with `!` brings back into a listing
    /// what `.gitignore`, `.ignore` or the rule on hidden files leaves out.
    /// What the walk hides is for [`hides`](Self::hides) to say.
    pub(crate) fn add_search_rules(&self, builder: &mut WalkBuilder) {
        for file in &self.filter.ignore_files {
            builder.add_custom_ignore_filename(file.as_str());
        }
    }

    /// How many entries of the directory `entry` are hidden, when the walk
    /// goes into it. A hidden directory counts as one entry.
    ///
    /// Counting them here, and not where the walk drops them, keeps the
    /// number free of what the call searched for: a walk drops an entry that
    /// its search rules exclude before it asks this filter.
    pub(crate) fn hidden_in(&self, entry: &DirEntry, max_depth: Option<usize>) -> usize {
        let is_dir = |kind: Option<fs::FileType>| kind.is_some_and(|kind| kind.is_dir());
        // The start can be a link to a directory.
        let goes_in = (entry.depth() == 0 || is_dir(entry.file_type()))
            && max_depth.is_none_or(|max| entry.depth() < max);
        if self.filter.ignore_files.is_empty() || !goes_in {
            return 0;
        }
        let Ok(children) = fs::read_dir(entry.path()) else {
            // The walk reports a directory it cannot read.
            return 0;
        };
        children
            .flatten()
            .filter(|child| self.hides(&child.path(), is_dir(child.file_type().ok())))
            .count()
    }

    /// Says how many entries a listing left out, or `None` for none. It
    /// names no entry.
    pub(crate) fn notice(&self, hidden: usize) -> Option<String> {
        let file = self.filter.sources().filter(|_| hidden > 0)?;
        let entries = if hidden == 1 { "entry" } else { "entries" };
        Some(format!(
            "Left out {hidden} {entries} that a {file} file excludes."
        ))
    }
}

/// Every path that resolving `path` in `env` passes through, following
/// symbolic links one at a time with the walk that every path policy shares
/// ([`verona_types::links`]).
///
/// `path` is a path as [`Environment::resolve`] returns it: absolute, with
/// `.` and `..` removed lexically. The walk starts below the deepest root
/// that holds `path`, taking the root as the environment reports it, and
/// reads each link with [`Environment::read_link`], inside the roots or not.
/// An entry that is missing, lies below a file or cannot be read ends the
/// walk, and the rest of the path is appended as spelled.
///
/// # Errors
///
/// Returns [`TooManyLinks`] after [`MAX_LINK_HOPS`] links, for a loop of
/// links or a chain too long to follow. A policy should refuse such a path,
/// since it cannot check every hop.
pub async fn link_hops(env: &dyn Environment, path: &Path) -> Result<Vec<Hop>, TooManyLinks> {
    let mut walk = LinkWalk::new(path, env.roots().deepest(path));
    while let Some(entry) = walk.entry() {
        let Ok(target) = env.read_link(entry).await else {
            break;
        };
        walk.found(target)?;
    }
    Ok(walk.finish().hops)
}

/// What a tool wants to do with a path it was handed. It words the refusal of
/// a hidden path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AgentAccess {
    /// Reading a file, or listing or searching a directory.
    Read,
    /// Creating, changing, moving or deleting a file.
    Write,
}

/// How a path a tool was handed is hidden.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AgentExclusion {
    /// The path itself, as spelled, is excluded.
    Path,
    /// The path is not excluded as spelled, but the file or directory it
    /// leads to through symbolic links is.
    Target,
    /// Neither the path as spelled nor the file it leads to is excluded, but
    /// a name it has between them is: a symbolic link on the way, where one
    /// points, or the file's name through one of those. A link to a link
    /// inside an excluded directory, which leads back out, is one.
    Route,
    /// The path goes through more than [`MAX_LINK_HOPS`] symbolic links, as
    /// a loop does, so its hops cannot all be checked.
    TooManyLinks,
}

#[cfg(test)]
mod tests {
    use verona_exec::local::LocalEnvironment;
    use verona_types::NormalizedPath;
    use verona_types::links::HopKind;

    use super::*;
    #[cfg(unix)]
    use crate::glob::tests::Workspace;
    use crate::ignore::tests::{all_paths, sample_repo};

    fn files(names: &[&str]) -> PathVisibility {
        let names = names.iter().map(|name| name.parse().expect("file name"));
        PathVisibility::from_ignore_files(names.collect())
    }

    async fn exclusion(
        filter: &PathVisibility,
        env: &dyn Environment,
        path: &str,
        is_dir: bool,
    ) -> Option<AgentExclusion> {
        let resolved = env.resolve(Path::new(path)).expect("resolves");
        filter.exclusion(env, &resolved, is_dir).await
    }

    /// The model-facing refusal for `path` in `env`, or `None` when the path
    /// is allowed.
    async fn refusal(
        filter: &PathVisibility,
        env: &dyn Environment,
        path: &str,
        is_dir: bool,
        access: AgentAccess,
    ) -> Option<String> {
        let resolved = env.resolve(Path::new(path)).expect("resolves");
        filter
            .refuse(env, &resolved, is_dir, path, access)
            .await
            .err()
            .map(|error| error.to_string())
    }

    #[tokio::test]
    async fn refusals_cover_every_spelling_of_an_excluded_path() {
        let repo = sample_repo();
        let env = LocalEnvironment::new(repo.path()).expect("environment");
        let filter = PathVisibility::default();
        let read = |path: &'static str| refusal(&filter, &env, path, false, AgentAccess::Read);

        assert_eq!(
            read("secrets/key.txt").await.as_deref(),
            Some(
                "Permission denied: `secrets/key.txt` is excluded by a .veronaignore file, so the \
                 agent may not read it. That file asks to keep the agent away from the path, and \
                 no permission rule or approval overrides it. Ask the user to change .veronaignore \
                 if you need this path."
            )
        );
        for excluded in [
            "src/../secrets/key.txt",
            "./secrets/key.txt",
            "src/server.pem",
            ".env",
            // The answer does not depend on whether the file exists.
            "secrets/missing.txt",
        ] {
            assert!(read(excluded).await.is_some(), "{excluded}");
        }
        // `.gitignore`, `.ignore` and hidden files only keep files out of
        // searches.
        for allowed in [
            "README.md",
            "app.log",
            "scratch/tmp.txt",
            ".github/workflows/ci.yml",
            "secrets-not",
        ] {
            assert_eq!(read(allowed).await, None, "{allowed}");
        }

        let dir = refusal(&filter, &env, "secrets", true, AgentAccess::Read).await;
        assert!(dir.is_some_and(|message| message.contains("may not look inside it")));
        let write = refusal(&filter, &env, "secrets/new.txt", false, AgentAccess::Write).await;
        assert!(
            write.is_some_and(|message| message.contains("may not create, change or delete it"))
        );

        let off = PathVisibility::everything();
        assert_eq!(
            refusal(&off, &env, "secrets/key.txt", false, AgentAccess::Read).await,
            None
        );
    }

    /// A caller that does not know what the path is gets the words that a tool
    /// gives, and no hint about what is there.
    #[tokio::test]
    async fn a_reason_to_refuse_is_the_tools_own_and_hints_at_nothing() {
        let repo = sample_repo();
        repo.write(".veronaignore", "secrets/\nprivate*\n");
        repo.write("private/key.txt", "x\n");
        let env = LocalEnvironment::new(repo.path()).expect("environment");
        let filter = PathVisibility::default();
        let reason = async |filter: &PathVisibility, path: &str, access| {
            let resolved = env.resolve(Path::new(path)).expect("resolves");
            filter.reason_to_refuse(&env, &resolved, path, access).await
        };
        for (path, is_dir, access) in [
            ("secrets/key.txt", false, AgentAccess::Read),
            ("secrets/new.txt", false, AgentAccess::Write),
            // A pattern that ends in `/` matches only a directory.
            ("secrets", true, AgentAccess::Read),
            ("private", false, AgentAccess::Read),
            ("private-missing", false, AgentAccess::Read),
        ] {
            let refusal = refusal(&filter, &env, path, is_dir, access).await;
            let reason = reason(&filter, path, access).await;
            assert_eq!(
                refusal.as_deref(),
                reason.map(|r| format!("Permission denied: {r}")).as_deref(),
                "{path}"
            );
            assert!(refusal.is_some(), "{path}");
        }
        for path in ["README.md", "src", "missing", "app.log"] {
            assert_eq!(
                reason(&filter, path, AgentAccess::Read).await,
                None,
                "{path}"
            );
        }
        let off = PathVisibility::everything();
        assert_eq!(reason(&off, "secrets", AgentAccess::Read).await, None);
    }

    /// The deepest root that holds a path decides, with the rules above it.
    #[tokio::test]
    async fn ignore_files_above_the_root_apply() {
        let repo = sample_repo();
        let env = LocalEnvironment::new(repo.path().join("src/gen"))
            .and_then(|env| env.with_additional_root(repo.path().join("src")))
            .expect("environment");
        let filter = PathVisibility::default();
        let pem = env.roots().additional()[0].join("server.pem");
        assert_eq!(
            filter.exclusion(&env, &pem, false).await,
            Some(AgentExclusion::Path)
        );
        assert_eq!(
            filter.exclusion_of(env.roots(), [&*pem]),
            Some(AgentExclusion::Path)
        );
        // A root itself, and a path in no root, are not excluded.
        assert_eq!(exclusion(&filter, &env, ".", true).await, None);
        assert_eq!(
            filter.exclusion_of(env.roots(), [Path::new("/definitely/not/here.pem")]),
            None
        );
    }

    /// Files of different names count separately, so adding one never brings
    /// back what another excludes, in whichever order they are listed.
    #[tokio::test]
    async fn an_added_ignore_file_can_only_hide_more() {
        let repo = sample_repo();
        repo.write(".other", "!secrets/\n!.env\n!*.pem\nREADME.md\n");
        repo.write("src/.other", "!*\n");
        let env = LocalEnvironment::new(repo.path()).expect("environment");
        let one = PathVisibility::default();
        for names in [[".veronaignore", ".other"], [".other", ".veronaignore"]] {
            let both = files(&names);
            let walk = both
                .walk(&env, env.roots().primary(), ".")
                .await
                .expect("may walk");
            for (path, is_dir) in all_paths(env.roots().primary()) {
                let path = env.roots().primary().join(path);
                let before = one.exclusion(&env, &path, is_dir).await;
                let after = both.exclusion(&env, &path, is_dir).await;
                let added = path.ends_with("README.md");
                assert_eq!(
                    after.is_some(),
                    before.is_some() || added,
                    "{}",
                    path.display()
                );
                assert_eq!(
                    walk.hides(&path, is_dir),
                    after.is_some(),
                    "{}",
                    path.display()
                );
            }
        }
        let message = refusal(
            &files(&[".veronaignore", ".other", ".third"]),
            &env,
            "README.md",
            false,
            AgentAccess::Read,
        )
        .await
        .expect("refused");
        assert!(
            message.contains("is excluded by a .veronaignore, .other or .third file, so"),
            "{message}"
        );
        assert!(
            message.ends_with(
                "Ask the user to change .veronaignore, .other or .third if you need this path."
            ),
            "{message}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refusals_follow_symbolic_links() {
        use std::os::unix::fs::symlink;

        let repo = sample_repo();
        symlink(
            repo.path().join("secrets/key.txt"),
            repo.path().join("alias"),
        )
        .expect("link");
        symlink("secrets", repo.path().join("door")).expect("link");
        symlink("secrets/ghost.txt", repo.path().join("ghost")).expect("link");
        symlink("../README.md", repo.path().join("secrets/out")).expect("link");
        symlink("README.md", repo.path().join("readme-link")).expect("link");
        let env = LocalEnvironment::new(repo.path()).expect("environment");
        let filter = PathVisibility::default();

        for (path, expected) in [
            // A link to an excluded file, and paths through a link to an
            // excluded directory, whether or not the file exists.
            ("alias", AgentExclusion::Target),
            ("door/key.txt", AgentExclusion::Target),
            ("door/new.txt", AgentExclusion::Target),
            // A dangling link is followed to where a write would create the
            // file.
            ("ghost", AgentExclusion::Target),
            // A link inside an excluded directory is excluded as spelled,
            // wherever it leads.
            ("secrets/out", AgentExclusion::Path),
        ] {
            assert_eq!(
                exclusion(&filter, &env, path, false).await,
                Some(expected),
                "{path}"
            );
        }
        let message = refusal(&filter, &env, "alias", false, AgentAccess::Read)
            .await
            .expect("refused");
        assert!(
            message.starts_with(
                "Permission denied: `alias` leads, through a symbolic link, to a path a \
                 .veronaignore file excludes, so the agent may not read it."
            ),
            "{message}"
        );
        assert_eq!(
            refusal(&filter, &env, "readme-link", false, AgentAccess::Read).await,
            None
        );
        assert!(
            refusal(&filter, &env, "door", true, AgentAccess::Read)
                .await
                .is_some()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn link_hops_follow_one_link_at_a_time() {
        use std::os::unix::fs::symlink;

        let repo = sample_repo();
        // An allowed link to a link inside an excluded directory, which leads
        // back out to an allowed file.
        symlink("../README.md", repo.path().join("secrets/out")).expect("link");
        symlink("secrets/out", repo.path().join("chain")).expect("link");
        // A relative target is read from the link's own directory.
        symlink("../secrets", repo.path().join("src/up")).expect("link");
        let env = LocalEnvironment::new(repo.path()).expect("environment");
        let root = env.roots().primary().to_path_buf();
        let hop = |path: &str, kind, rest: &str| Hop {
            path: NormalizedPath::new(root.join(path)).into_path_buf(),
            kind,
            rest: rest.into(),
        };
        let walk = async |path: &str| {
            link_hops(&env, &env.resolve(Path::new(path)).expect("resolves")).await
        };

        assert_eq!(
            walk("chain").await,
            Ok(vec![
                hop("chain", HopKind::Spelled, ""),
                hop("chain", HopKind::Link, ""),
                hop("secrets/out", HopKind::Target, ""),
                hop("secrets/out", HopKind::Link, ""),
                hop("README.md", HopKind::Target, ""),
                hop("README.md", HopKind::Final, ""),
            ])
        );
        // A link the rest of the path goes on below is a directory on the
        // way, and a missing file ends the walk.
        assert_eq!(
            walk("src/up/missing/new.txt").await,
            Ok(vec![
                hop("src/up/missing/new.txt", HopKind::Spelled, ""),
                hop("src/up", HopKind::Link, "missing/new.txt"),
                hop("secrets", HopKind::Target, "missing/new.txt"),
                hop("secrets/missing/new.txt", HopKind::Final, ""),
            ])
        );
        // A path without links has only its two ends.
        assert_eq!(
            walk("README.md").await,
            Ok(vec![
                hop("README.md", HopKind::Spelled, ""),
                hop("README.md", HopKind::Final, ""),
            ])
        );
        assert_eq!(walk(".").await.map(|hops| hops.len()), Ok(2));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refusals_check_every_hop() {
        use std::os::unix::fs::symlink;

        let repo = sample_repo();
        // Anchored, so only the file at the root is excluded.
        repo.write(".veronaignore", "secrets/\n.env\n*.pem\n/notes.txt\n");
        repo.write("notes.txt", "x\n");
        repo.write("src/notes.txt", "x\n");
        let link =
            |target: &str, name: &str| symlink(target, repo.path().join(name)).expect("link");
        link("../README.md", "secrets/out");
        link("secrets/out", "chain");
        link("README.md", "readme-link");
        link("readme-link", "allowed-chain");
        // A relative target is read from the link's own directory. Read from
        // the root instead, `src/key` would leave the workspace and
        // `src/notes` would reach the excluded `notes.txt`.
        link("../secrets/key.txt", "src/key");
        link("notes.txt", "src/notes");
        link("loop-b", "loop-a");
        link("loop-a", "loop-b");
        // A chain of exactly as many links as the walk follows, and one more.
        link("README.md", "hop-0");
        for n in 1..=MAX_LINK_HOPS {
            link(&format!("hop-{}", n - 1), &format!("hop-{n}"));
        }
        let env = LocalEnvironment::new(repo.path()).expect("environment");
        let filter = PathVisibility::default();

        let last_allowed = format!("hop-{}", MAX_LINK_HOPS - 1);
        let too_long = format!("hop-{MAX_LINK_HOPS}");
        for (path, expected) in [
            ("chain", Some(AgentExclusion::Route)),
            ("src/key", Some(AgentExclusion::Target)),
            ("loop-a", Some(AgentExclusion::TooManyLinks)),
            (too_long.as_str(), Some(AgentExclusion::TooManyLinks)),
            ("allowed-chain", None),
            ("src/notes", None),
            (last_allowed.as_str(), None),
        ] {
            assert_eq!(
                exclusion(&filter, &env, path, false).await,
                expected,
                "{path}"
            );
        }
        assert_eq!(
            refusal(&filter, &env, "chain", false, AgentAccess::Read)
                .await
                .as_deref(),
            Some(
                "Permission denied: `chain` follows symbolic links through a path a .veronaignore \
                 file excludes, so the agent may not read it. That file asks to keep the agent \
                 away from the path, and no permission rule or approval overrides it. Ask the \
                 user to change .veronaignore if you need this path."
            )
        );
        assert_eq!(
            refusal(&filter, &env, "loop-a", false, AgentAccess::Write)
                .await
                .as_deref(),
            Some(
                "Permission denied: `loop-a` goes through more than 40 symbolic links, so it \
                 cannot be checked against .veronaignore and the agent may not create, change or \
                 delete it. The links on the way may form a loop."
            )
        );
    }

    /// A rule on a path that goes through a link hides the file under every
    /// name that the links give it, and only under those.
    #[cfg(unix)]
    #[tokio::test]
    async fn refusals_check_the_full_name_at_every_hop() {
        use std::os::unix::fs::symlink;

        let repo = Workspace::new();
        repo.write(".veronaignore", "/vault/private/\n/secrets/\n");
        repo.write("pub/private/x", "x\n");
        repo.write("pub/open", "x\n");
        repo.write("README.md", "x\n");
        repo.mkdir("secrets/deep");
        let link = |target: &str, name: &str| {
            symlink(target, repo.path().join(name)).expect("link");
        };
        link("pub", "vault");
        link("vault", "a");
        link("a/private/x", "direct");
        // The target climbs back out of a hidden directory, whose name is in
        // none of the names of the file.
        link("secrets/deep", "deep");
        link("deep/../../README.md", "climb");
        let env = LocalEnvironment::new(repo.path()).expect("environment");
        let filter = PathVisibility::default();

        for (path, expected) in [
            ("vault/private/x", Some(AgentExclusion::Path)),
            ("a/private/x", Some(AgentExclusion::Route)),
            ("a/private/new", Some(AgentExclusion::Route)),
            ("direct", Some(AgentExclusion::Route)),
            ("climb", Some(AgentExclusion::Route)),
            // The rule names the path through the link and not this one.
            ("pub/private/x", None),
            ("a/open", None),
            ("vault/open", None),
        ] {
            assert_eq!(
                exclusion(&filter, &env, path, false).await,
                expected,
                "{path}"
            );
            // The same answer for a caller that follows the links itself.
            let resolved = env.resolve(Path::new(path)).expect("resolves");
            let hops = link_hops(&env, &resolved).await.expect("few links");
            let names: Vec<PathBuf> = hops.iter().flat_map(Hop::names).collect();
            let names = names.iter().map(PathBuf::as_path);
            assert_eq!(filter.exclusion_of(env.roots(), names), expected, "{path}");
        }
        for (path, expected) in [("a/private", Some(AgentExclusion::Route)), ("a", None)] {
            assert_eq!(
                exclusion(&filter, &env, path, true).await,
                expected,
                "{path}"
            );
        }
    }

    /// A walk checks its entries under every name of the directory it starts
    /// in, so it agrees with `read` about each of them.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_walk_through_a_link_hides_what_a_read_refuses() {
        use std::os::unix::fs::symlink;

        let repo = Workspace::new();
        repo.write(".veronaignore", "/vault/private/\n/pub/real\n/a/spelled\n");
        for name in ["private/x", "real", "spelled", "open"] {
            repo.write(&format!("pub/{name}"), "x\n");
        }
        symlink("pub", repo.path().join("vault")).expect("link");
        symlink("vault", repo.path().join("a")).expect("link");
        // The way to `pub` goes through a directory it climbs out of again,
        // whose rules are about other files.
        repo.write("other/deep/.veronaignore", "open\n");
        symlink("other/deep", repo.path().join("deep")).expect("link");
        symlink("deep/../../pub", repo.path().join("climb")).expect("link");
        let env = LocalEnvironment::new(repo.path()).expect("environment");
        let filter = PathVisibility::default();
        for (dir, hidden) in [
            ("a", ["private", "real", "spelled"].as_slice()),
            ("vault", &["private", "real"]),
            ("pub", &["real"]),
            ("climb", &["real"]),
        ] {
            let start = env.resolve(Path::new(dir)).expect("resolves");
            let walk = filter.walk(&env, &start, dir).await.expect("may walk");
            for (name, is_dir) in [
                ("private", true),
                ("real", false),
                ("spelled", false),
                ("open", false),
            ] {
                let path = start.join(name);
                assert_eq!(
                    walk.hides(&path, is_dir),
                    hidden.contains(&name),
                    "{dir}/{name}"
                );
                assert_eq!(
                    filter.exclusion(&env, &path, is_dir).await.is_some(),
                    hidden.contains(&name),
                    "{dir}/{name}"
                );
            }
            // Another walk's entry is not shown.
            assert!(walk.hides(env.roots().primary(), true));
        }
    }

    #[test]
    fn a_notice_counts_and_names_no_entry() {
        let walk = |filter| VisibleWalk {
            dir: PathBuf::new(),
            filter,
            names: Arc::default(),
        };
        let one = walk(PathVisibility::default());
        assert_eq!(one.notice(0), None);
        assert_eq!(
            one.notice(1).as_deref(),
            Some("Left out 1 entry that a .veronaignore file excludes.")
        );
        let two = walk(files(&[".veronaignore", ".other"]));
        assert_eq!(
            two.notice(2).as_deref(),
            Some("Left out 2 entries that a .veronaignore or .other file excludes.")
        );
    }
}
