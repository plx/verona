//! Ignore rules for the file tools.
//!
//! Owned by #63 (file access layer: encodings, binary detection, ignore
//! rules, read tracking).
//!
//! [`IgnoreOptions`] says which rules apply: `.gitignore` (with
//! `.git/info/exclude` and Git's global excludes file), `.ignore`, and an
//! agent-specific ignore file, [`DEFAULT_AGENT_IGNORE_FILE`] unless
//! configured otherwise. All three use gitignore syntax and apply to the
//! directory they are in and everything below it. A deeper file wins over a
//! shallower one, and within a directory the agent file wins over `.ignore`,
//! which wins over `.gitignore`.
//!
//! `.gitignore` and `.ignore` only keep files out of searches and listings.
//! The agent ignore file is a request to keep the agent away from a file
//! altogether, so the file tools refuse to read, create, change or delete a
//! path it excludes, even one the model names directly. Neither a permission
//! rule, a permission mode nor an approval changes that, since the tools
//! check it themselves after the permission layer has allowed the call: the
//! way to give the agent a file back is to change the agent ignore file.
//!
//! The options build every part of the same policy, so the tools agree:
//!
//! - [`IgnoreOptions::walk_builder`] returns a configured
//!   [`WalkBuilder`] for tools that walk a tree, such
//!   as glob, list and grep.
//! - [`IgnoreOptions::matcher`] returns an [`IgnoreMatcher`] that checks one
//!   path at a time against every rule, giving the same answers as a walk.
//!   It reports [`IgnoreStatus::AgentIgnored`] separately from
//!   [`IgnoreStatus::Ignored`]. Grep uses it to keep files that a `glob`
//!   filter names, which overrides the walker's rules, out of a search.
//! - [`IgnoreOptions::refuse_agent_ignored`] is the one check for tools that
//!   are handed a path: `read` and `view_image`, `edit`, `multi_edit`,
//!   `write` and `apply_patch`, and the starting path of `glob`, `list` and
//!   `grep`. It checks every hop of the path's resolution that [`link_hops`]
//!   reports: the path as spelled, with `.` and `..` resolved, each symbolic
//!   link on the way, where each one points, and the file the path finally
//!   leads to. So a link into an excluded directory is refused, and so is a
//!   chain of links that passes through one on the way back out.
//!
//! Path policies are checked at every hop of symbolic-link resolution, not
//! only at the two ends of a path. [`link_hops`] is the walk for that, and a
//! new path policy should use it too.
//!
//! File checkpoints (`verona-checkpoint`) read the agent ignore file
//! differently, on purpose: only [`DEFAULT_AGENT_IGNORE_FILE`] at the root of
//! the checkout, and none of these options. What a checkpoint excludes
//! decides what a later restore leaves alone, so it comes from the checkout
//! alone, the same way at capture and at restore, rather than from files
//! above the checkout ([`IgnoreOptions::parents`]) or from how a session
//! configured its tools. The root file pairs with `.worktreeinclude`, which
//! is also read only at the root.

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use ::ignore::{IncrementalIgnore, WalkBuilder};
use verona_exec::env::{Environment, Roots, normalize_lexically};
use verona_tools::result::ToolError;

/// The default name of the agent-specific ignore file.
pub const DEFAULT_AGENT_IGNORE_FILE: &str = ".veronaignore";

/// Version-control metadata directories, which the tools never look inside
/// when [`IgnoreOptions::skip_vcs_dirs`] is set.
pub const VCS_DIRS: &[&str] = &[".git", ".hg", ".jj", ".svn"];

/// Which ignore rules the file tools honor.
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
    /// The file name of the agent-specific ignore file, or `None` for no
    /// such file.
    pub agent_ignore_file: Option<String>,
    /// Apply Git's rules only inside a Git repository, as Git and ripgrep
    /// do. This keeps a stray `.gitignore` in a parent directory, such as
    /// the home directory, from hiding files in unrelated projects. The other
    /// ignore files apply everywhere.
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
            agent_ignore_file: Some(DEFAULT_AGENT_IGNORE_FILE.to_owned()),
            require_git: true,
            parents: true,
            skip_hidden: true,
            skip_vcs_dirs: true,
        }
    }
}

impl IgnoreOptions {
    /// A walker over `root` that skips everything these options ignore.
    ///
    /// The walker is otherwise left at its defaults, so callers can add
    /// sorting, depth limits, overrides or file types. It skips
    /// version-control directories with a
    /// [`filter_entry`](WalkBuilder::filter_entry) predicate; a caller that
    /// sets its own predicate replaces that one and should call
    /// [`is_vcs_dir_name`] itself.
    #[must_use]
    pub fn walk_builder(&self, root: impl AsRef<Path>) -> WalkBuilder {
        self.filtered_walk(root.as_ref(), None)
    }

    pub(crate) fn filtered_walk(
        &self,
        root: &Path,
        filter: Option<std::sync::Arc<dyn verona_tools::context::ReadPathFilter>>,
    ) -> WalkBuilder {
        let mut builder = self.builder(root);
        let skip_vcs = self.skip_vcs_dirs;
        if skip_vcs || filter.is_some() {
            builder.filter_entry(move |entry| {
                (!skip_vcs || !is_vcs_dir_name(entry.file_name()))
                    && filter
                        .as_ref()
                        .is_none_or(|policy| policy.allows(entry.path()))
            });
        }
        builder
    }

    /// A matcher for checking single paths under `root` against these
    /// options.
    ///
    /// `root` should be absolute. The matcher loads ignore files lazily and
    /// caches them, so build a new one to see changes to ignore files.
    #[must_use]
    pub fn matcher(&self, root: impl Into<PathBuf>) -> IgnoreMatcher {
        let root = root.into();
        let all = first_matcher(&self.builder(&root));
        let agent = self.agent_matcher(&root);
        IgnoreMatcher {
            root,
            all,
            agent,
            skip_vcs_dirs: self.skip_vcs_dirs,
            errors: Vec::new(),
        }
    }

    /// Refuses a path that a tool was handed when the agent ignore file
    /// excludes it.
    ///
    /// This is the check every path-taking file tool makes. The tools that
    /// read or change one file make it as soon as they have resolved the
    /// path, so the answer is the same whether or not the file exists.
    /// `path` is the path as [`Environment::resolve`] returns it: absolute,
    /// with `.` and `..` removed lexically. It is refused when the agent
    /// ignore file excludes any hop of its resolution, as [`link_hops`]
    /// reports them: the path as spelled, each symbolic link on the way,
    /// where each link points, and the file the path finally leads to. So a
    /// link into an excluded directory, a spelling through one, and a chain
    /// of links that passes through one on the way back out are all refused.
    /// A path with more than [`MAX_LINK_HOPS`] links on the way, such as a
    /// loop, is refused too, since its hops cannot all be checked. Each hop
    /// is checked against the rules of the deepest environment root that
    /// contains it; a hop in no root is left to path protection. `is_dir`
    /// says whether the tool expects a directory, for patterns that end in
    /// `/`; a hop that the rest of the path goes on below counts as a
    /// directory. `shown` names the path in the error, the way the model
    /// wrote it.
    ///
    /// An environment without [host files](Environment::has_host_files) has
    /// no ignore files to read, so nothing is refused there. No call is
    /// refused when [`agent_ignore_file`](Self::agent_ignore_file) is `None`.
    /// Like the rest of the agent ignore file, this is a guardrail for
    /// Verona's own file tools, not a security boundary: it looks at the
    /// links as they are when the tool checks the path.
    ///
    /// The refusal does not depend on the permission layer, so no permission
    /// rule, mode or approval lifts it. Only a change to the agent ignore
    /// file does.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::PermissionDenied`], worded for the model, when
    /// the agent ignore file excludes the path.
    pub async fn refuse_agent_ignored(
        &self,
        env: &dyn Environment,
        path: &Path,
        is_dir: bool,
        shown: &str,
        access: AgentAccess,
    ) -> Result<(), ToolError> {
        let Some(file) = &self.agent_ignore_file else {
            return Ok(());
        };
        match self.agent_exclusion(env, path, is_dir).await {
            None => Ok(()),
            Some(exclusion) => Err(agent_refusal(file, shown, exclusion, access, is_dir)),
        }
    }

    /// How the agent ignore file excludes `path`, or `None` when it does not.
    ///
    /// This is the check behind
    /// [`refuse_agent_ignored`](Self::refuse_agent_ignored), for a tool that
    /// needs the answer rather than an error, such as one that leaves
    /// excluded files out of a list of suggestions.
    pub async fn agent_exclusion(
        &self,
        env: &dyn Environment,
        path: &Path,
        is_dir: bool,
    ) -> Option<AgentExclusion> {
        if self.agent_ignore_file.is_none() || !env.has_host_files() {
            return None;
        }
        let Ok(hops) = link_hops(env, path).await else {
            return Some(AgentExclusion::TooManyLinks);
        };
        let options = self.clone();
        let roots = env.roots().clone();
        tokio::task::spawn_blocking(move || {
            // Several hops can share a path, such as the spelled path and the
            // end of a path without links, so each is checked once.
            let mut answers: Vec<(PathBuf, bool, bool)> = Vec::new();
            let mut excluded = |hop: &Hop| {
                let is_dir = hop.is_dir(is_dir);
                if let Some(&(_, _, answer)) = answers
                    .iter()
                    .find(|(path, dir, _)| *path == hop.path && *dir == is_dir)
                {
                    return answer;
                }
                let answer = options.agent_ignores(&roots, &hop.path, is_dir);
                answers.push((hop.path.clone(), is_dir, answer));
                answer
            };
            // The walk starts with the spelled path and ends where it leads.
            let (spelled, end) = (hops.first()?, hops.last()?);
            if excluded(spelled) {
                Some(AgentExclusion::Path)
            } else if excluded(end) {
                Some(AgentExclusion::Target)
            } else if hops.iter().any(excluded) {
                Some(AgentExclusion::Route)
            } else {
                None
            }
        })
        .await
        // The check itself failed, which only a panic does: refuse rather
        // than let the path through unchecked.
        .unwrap_or(Some(AgentExclusion::Path))
    }

    /// Whether the agent ignore file excludes `path`, an absolute path, by
    /// the rules of the deepest of `roots` that contains it.
    ///
    /// The path is checked as given: it is normalized lexically, without
    /// following symbolic links. A path in no root, or a root itself, is not
    /// excluded. This reads ignore files, so call it off the async runtime;
    /// path-taking tools should call
    /// [`refuse_agent_ignored`](Self::refuse_agent_ignored), which checks
    /// every hop of symbolic-link resolution.
    #[must_use]
    pub fn agent_ignores(&self, roots: &Roots, path: &Path, is_dir: bool) -> bool {
        let Some(root) = roots
            .iter()
            .filter(|root| path.starts_with(root))
            .max_by_key(|root| root.components().count())
        else {
            return false;
        };
        let Some(mut agent) = self.agent_matcher(root) else {
            return false;
        };
        let Some(relative) = agent.normalize(path) else {
            return false;
        };
        !relative.as_os_str().is_empty() && agent.matched(&relative, is_dir).is_ignore()
    }

    /// A sentence for a tool description that tells the model which paths
    /// the agent ignore file puts off limits, or `None` when there is no
    /// agent ignore file. `refused` says what the tool will not do to them,
    /// such as `read` or `edited`.
    ///
    /// ```
    /// use verona_tools_fs::ignore::IgnoreOptions;
    ///
    /// let note = IgnoreOptions::default().agent_ignore_note("read").unwrap();
    /// assert!(note.starts_with("Paths that a .veronaignore file excludes cannot be read,"));
    /// let off = IgnoreOptions {
    ///     agent_ignore_file: None,
    ///     ..IgnoreOptions::default()
    /// };
    /// assert_eq!(off.agent_ignore_note("read"), None);
    /// ```
    #[must_use]
    pub fn agent_ignore_note(&self, refused: &str) -> Option<String> {
        self.agent_ignore_file.as_ref().map(|file| {
            format!(
                "Paths that a {file} file excludes cannot be {refused}, whatever the permission \
                 rules or approvals say. Do not reach them another way, such as with a shell \
                 command; ask the user to change {file} if you need one."
            )
        })
    }

    /// A matcher for the agent ignore files alone, without hidden-file
    /// filtering, or `None` when there is no agent ignore file.
    fn agent_matcher(&self, root: &Path) -> Option<IncrementalIgnore> {
        self.agent_ignore_file.as_ref().map(|name| {
            let mut builder = WalkBuilder::new(root);
            builder
                .standard_filters(false)
                .parents(self.parents)
                .add_custom_ignore_filename(name);
            first_matcher(&builder)
        })
    }

    /// A walk builder with every rule in these options except the
    /// version-control filter, which matchers apply themselves.
    fn builder(&self, root: &Path) -> WalkBuilder {
        let mut builder = WalkBuilder::new(root);
        builder
            .standard_filters(false)
            .hidden(self.skip_hidden)
            .parents(self.parents)
            .ignore(self.dot_ignore)
            .git_ignore(self.git_ignore)
            .git_exclude(self.git_ignore)
            .git_global(self.git_ignore && self.git_global)
            .require_git(self.require_git);
        if let Some(name) = &self.agent_ignore_file {
            builder.add_custom_ignore_filename(name);
        }
        builder
    }
}

/// The most symbolic links [`link_hops`] follows while resolving one path,
/// the limit Linux sets.
pub const MAX_LINK_HOPS: usize = 40;

/// Every path that resolving `path` in `env` passes through, following
/// symbolic links one at a time, as the operating system does.
///
/// # Every path policy checks every hop
///
/// A policy that decides whether a tool may touch a path checks each hop
/// this returns, not only the path as spelled and the file it finally leads
/// to. Otherwise a link to a link inside a place the policy guards, which
/// leads back out, would take the tool through that place unchecked. The
/// agent ignore check ([`IgnoreOptions::refuse_agent_ignored`]) is the first
/// policy that does this. A new path policy should use this walk the same
/// way, rather than check the two ends. Such a check is a guardrail for
/// Verona's own tools, not a security boundary: it sees the links as they
/// are during the walk, and confining what a process reaches is the
/// sandbox's job.
///
/// # The hops
///
/// `path` is a path as [`Environment::resolve`] returns it: absolute, with
/// `.` and `..` removed lexically. The hops are, in order:
///
/// 1. The path as spelled ([`HopKind::Spelled`]).
/// 2. For each symbolic link the walk meets, the link itself
///    ([`HopKind::Link`]) and where it points ([`HopKind::Target`]): its
///    target, read relative to the link's directory, with `.` and `..`
///    resolved lexically. The walk goes on through the target's own
///    components, so it meets the links within a target in turn, wherever
///    they are, inside the roots or not.
/// 3. Where the path finally leads ([`HopKind::Final`]).
///
/// The walk starts below the deepest root that holds `path`, taking the root
/// as the environment reports it. A component that is missing, is a file, or
/// cannot be read ends the walk, and the rest of the path is appended as
/// spelled: nothing below it is a link that a file operation could follow.
/// The hops need not exist, and several can share a path, such as the
/// spelled path and the end of a path without links.
///
/// The environment reads each link with [`Environment::read_link`].
///
/// # Errors
///
/// Returns [`TooManyLinks`] after [`MAX_LINK_HOPS`] links, for a loop of
/// links or a chain too long to follow. A policy should refuse such a path,
/// since it cannot check every hop.
pub async fn link_hops(env: &dyn Environment, path: &Path) -> Result<Vec<Hop>, TooManyLinks> {
    let mut hops = vec![Hop {
        path: path.to_path_buf(),
        kind: HopKind::Spelled,
        leads_on: false,
    }];
    // `resolved` is the part of the path walked so far, which has no links
    // in it, and `rest` is the part still to walk.
    let (mut resolved, mut rest) = env
        .roots()
        .iter()
        .filter_map(|root| Some((root, path.strip_prefix(root).ok()?)))
        .max_by_key(|(root, _)| root.components().count())
        .map_or_else(
            || (PathBuf::new(), path.to_path_buf()),
            |(root, rest)| (root.to_path_buf(), rest.to_path_buf()),
        );
    let mut links = 0;
    loop {
        let mut components = rest.components();
        let Some(component) = components.next() else {
            break;
        };
        let after = components.as_path().to_path_buf();
        match component {
            Component::Prefix(_) | Component::RootDir => resolved.push(component),
            Component::CurDir => {}
            // `resolved` has no links in it, so its lexical parent is the
            // real one.
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(name) => {
                let candidate = resolved.join(name);
                match env.read_link(&candidate).await {
                    Ok(Some(target)) => {
                        links += 1;
                        if links > MAX_LINK_HOPS {
                            return Err(TooManyLinks);
                        }
                        let leads_on = !after.as_os_str().is_empty();
                        let pointed = normalize_lexically(&resolved.join(&target));
                        hops.push(Hop {
                            path: candidate,
                            kind: HopKind::Link,
                            leads_on,
                        });
                        hops.push(Hop {
                            path: pointed,
                            kind: HopKind::Target,
                            leads_on,
                        });
                        rest = if after.as_os_str().is_empty() {
                            target
                        } else {
                            target.join(after)
                        };
                        continue;
                    }
                    Ok(None) => resolved = candidate,
                    Err(_) => {
                        resolved = candidate;
                        rest = after;
                        break;
                    }
                }
            }
        }
        rest = after;
    }
    hops.push(Hop {
        path: normalize_lexically(&resolved.join(rest)),
        kind: HopKind::Final,
        leads_on: false,
    });
    Ok(hops)
}

/// One path that resolving a path passes through, as [`link_hops`] reports
/// it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Hop {
    /// The path, absolute, with `.` and `..` resolved. It need not exist,
    /// and it can lie outside the environment's roots.
    pub path: PathBuf,
    /// What the path is to the resolution.
    pub kind: HopKind,
    /// Whether the resolution goes on below this hop, so that it is a
    /// directory on the way rather than the end of the path. Only a
    /// [`HopKind::Link`] or [`HopKind::Target`] hop can be.
    pub leads_on: bool,
}

impl Hop {
    /// Whether to check the hop as a directory, given whether the whole
    /// path names one. Rules such as gitignore patterns that end in `/` need
    /// to know.
    #[must_use]
    pub const fn is_dir(&self, path_is_dir: bool) -> bool {
        self.leads_on || path_is_dir
    }
}

/// What a [`Hop`] is to the resolution of a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HopKind {
    /// The path as spelled. It is always the first hop.
    Spelled,
    /// A symbolic link the walk met and followed, where the link itself is.
    Link,
    /// Where a link points: its target, read relative to the link's
    /// directory. It follows the link's own hop.
    Target,
    /// Where the path leads once every link is followed. It is always the
    /// last hop.
    Final,
}

/// [`link_hops`] gave up after [`MAX_LINK_HOPS`] symbolic links: the path
/// goes through a loop of links, or a chain too long to follow.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, thiserror::Error)]
#[error("too many levels of symbolic links")]
pub struct TooManyLinks;

/// What a tool wants to do with a path it was handed. It words the refusal
/// of a path the agent ignore file excludes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AgentAccess {
    /// Reading a file, or listing or searching a directory.
    Read,
    /// Creating, changing, moving or deleting a file.
    Write,
}

/// How the agent ignore file excludes a path a tool was handed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AgentExclusion {
    /// The path itself, as spelled, is excluded.
    Path,
    /// The path is not excluded as spelled, but the file or directory it
    /// leads to through symbolic links is.
    Target,
    /// Neither the path as spelled nor the file it leads to is excluded, but
    /// a hop between them is: a symbolic link on the way, or where one
    /// points. A link to a link inside an excluded directory, which leads
    /// back out, is one.
    Route,
    /// The path goes through more than [`MAX_LINK_HOPS`] symbolic links, as
    /// a loop does, so its hops cannot all be checked.
    TooManyLinks,
}

/// The error for a path the agent ignore file named `file` excludes.
fn agent_refusal(
    file: &str,
    shown: &str,
    exclusion: AgentExclusion,
    access: AgentAccess,
    is_dir: bool,
) -> ToolError {
    let verb = match (access, is_dir) {
        (AgentAccess::Read, false) => "read it",
        (AgentAccess::Read, true) => "look inside it",
        (AgentAccess::Write, _) => "create, change or delete it",
    };
    let what = match exclusion {
        AgentExclusion::Path => format!("`{shown}` is excluded by a {file} file"),
        AgentExclusion::Target => {
            format!("`{shown}` leads, through a symbolic link, to a path a {file} file excludes")
        }
        AgentExclusion::Route => {
            format!("`{shown}` follows symbolic links through a path a {file} file excludes")
        }
        AgentExclusion::TooManyLinks => {
            return ToolError::permission_denied(format!(
                "`{shown}` goes through more than {MAX_LINK_HOPS} symbolic links, so it cannot be \
                 checked against {file} and the agent may not {verb}. The links on the way may \
                 form a loop."
            ));
        }
    };
    ToolError::permission_denied(format!(
        "{what}, so the agent may not {verb}. That file asks to keep the agent away from the \
         path, and no permission rule or approval overrides it. Ask the user to change {file} \
         if you need this path."
    ))
}

/// Builds the matcher for a builder's single root.
#[expect(
    clippy::expect_used,
    reason = "both callers build from WalkBuilder::new with one root and add no other"
)]
fn first_matcher(builder: &WalkBuilder) -> IncrementalIgnore {
    builder
        .build_matchers()
        .into_iter()
        .next()
        .expect("a walk builder made with one root builds one matcher")
}

/// Whether `name` is a version-control metadata directory name
/// ([`VCS_DIRS`]).
#[must_use]
pub fn is_vcs_dir_name(name: &OsStr) -> bool {
    VCS_DIRS.iter().any(|vcs| name == OsStr::new(vcs))
}

/// The outcome of checking one path with an [`IgnoreMatcher`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IgnoreStatus {
    /// No rule excludes the path.
    Included,
    /// A `.gitignore` or `.ignore` rule, hidden-file filtering, or the
    /// version-control filter excludes the path. Searches and listings skip
    /// it, but a tool may still read it when asked for it by name.
    Ignored,
    /// The agent ignore file excludes the path. Tools should neither read
    /// nor change it.
    AgentIgnored,
    /// The path is not under the matcher's root, so its rules do not apply.
    /// Whether the path may be touched at all is for path protection to
    /// decide.
    OutsideRoot,
}

impl IgnoreStatus {
    /// Whether a walk over the root would skip the path. Paths outside the
    /// root are not skipped by this matcher.
    #[must_use]
    pub const fn is_ignored(self) -> bool {
        matches!(self, Self::Ignored | Self::AgentIgnored)
    }
}

/// Checks single paths against the ignore rules under one root, giving the
/// same answers as a walk from [`IgnoreOptions::walk_builder`].
#[derive(Debug)]
pub struct IgnoreMatcher {
    root: PathBuf,
    /// Every rule, as a walk applies them.
    all: IncrementalIgnore,
    /// Only the agent ignore files, without hidden-file filtering.
    agent: Option<IncrementalIgnore>,
    skip_vcs_dirs: bool,
    errors: Vec<::ignore::Error>,
}

impl IgnoreMatcher {
    /// The root that relative paths are resolved against.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Checks `path`, which may be absolute or relative to the root, and is
    /// a directory when `is_dir` is set.
    ///
    /// The path is normalized lexically: `.` and `..` are resolved without
    /// following symbolic links, the way ignore rules see paths. A path is
    /// ignored when it or any directory above it, up to the root, is
    /// ignored. The root itself is always included.
    pub fn check(&mut self, path: impl AsRef<Path>, is_dir: bool) -> IgnoreStatus {
        let path = path.as_ref();
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.root.join(path)
        };
        let Some(relative) = self.all.normalize(&absolute) else {
            return IgnoreStatus::OutsideRoot;
        };
        if relative.as_os_str().is_empty() {
            return IgnoreStatus::Included;
        }
        if let Some(agent) = &mut self.agent {
            let (matched, error) = agent.matched_with_errors(&relative, is_dir);
            self.errors.extend(error);
            if matched.is_ignore() {
                return IgnoreStatus::AgentIgnored;
            }
        }
        if self.skip_vcs_dirs
            && relative.components().any(
                |component| matches!(component, Component::Normal(name) if is_vcs_dir_name(name)),
            )
        {
            return IgnoreStatus::Ignored;
        }
        let (matched, error) = self.all.matched_with_errors(&relative, is_dir);
        self.errors.extend(error);
        if matched.is_ignore() {
            IgnoreStatus::Ignored
        } else {
            IgnoreStatus::Included
        }
    }

    /// Takes the errors met while loading ignore files so far, such as an
    /// unreadable file or an invalid pattern. Valid rules still apply when a
    /// file has some invalid ones.
    pub fn take_errors(&mut self) -> Vec<::ignore::Error> {
        std::mem::take(&mut self.errors)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use verona_exec::local::LocalEnvironment;

    use super::*;

    /// A temporary directory, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let name = format!(
                "verona-ignore-test-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            );
            let path = std::env::temp_dir().join(name);
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn write(&self, relative: &str, contents: &str) {
            let path = self.0.join(relative);
            fs::create_dir_all(path.parent().expect("has parent")).expect("create parent");
            fs::write(path, contents).expect("write file");
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Options that do not depend on the machine's Git configuration.
    fn hermetic() -> IgnoreOptions {
        IgnoreOptions {
            git_global: false,
            ..IgnoreOptions::default()
        }
    }

    /// A repository exercising every kind of rule.
    fn sample_repo() -> TempDir {
        let dir = TempDir::new();
        fs::create_dir_all(dir.0.join(".git/info")).expect("create .git");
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

    fn status(matcher: &mut IgnoreMatcher, path: &str) -> IgnoreStatus {
        matcher.check(path, false)
    }

    #[test]
    fn gitignore_rules() {
        let repo = sample_repo();
        let mut matcher = hermetic().matcher(&repo.0);
        assert_eq!(status(&mut matcher, "README.md"), IgnoreStatus::Included);
        assert_eq!(status(&mut matcher, "src/main.rs"), IgnoreStatus::Included);
        assert_eq!(status(&mut matcher, "app.log"), IgnoreStatus::Ignored);
        // A negated pattern re-includes a file.
        assert_eq!(status(&mut matcher, "keep.log"), IgnoreStatus::Included);
        // Everything under an ignored directory is ignored.
        assert_eq!(
            status(&mut matcher, "target/debug/app"),
            IgnoreStatus::Ignored
        );
        assert_eq!(matcher.check("target", true), IgnoreStatus::Ignored);
        // An anchored pattern only matches at its own level.
        assert_eq!(status(&mut matcher, "root-only.txt"), IgnoreStatus::Ignored);
        assert_eq!(
            status(&mut matcher, "src/root-only.txt"),
            IgnoreStatus::Included
        );
        // `.git/info/exclude` is honored.
        assert_eq!(
            status(&mut matcher, "notes.excluded"),
            IgnoreStatus::Ignored
        );
        // A nested `.gitignore` adds rules for its directory.
        assert_eq!(
            status(&mut matcher, "src/gen/keep.rs"),
            IgnoreStatus::Included
        );
        assert!(matcher.take_errors().is_empty());
    }

    #[test]
    fn dot_ignore_rules() {
        let repo = sample_repo();
        let mut matcher = hermetic().matcher(&repo.0);
        assert_eq!(
            status(&mut matcher, "scratch/tmp.txt"),
            IgnoreStatus::Ignored
        );
        // `.ignore` beats `.gitignore` in the same directory.
        assert_eq!(
            status(&mut matcher, "src/gen/out.rs"),
            IgnoreStatus::Included
        );

        let options = IgnoreOptions {
            dot_ignore: false,
            ..hermetic()
        };
        let mut matcher = options.matcher(&repo.0);
        assert_eq!(
            status(&mut matcher, "scratch/tmp.txt"),
            IgnoreStatus::Included
        );
        assert_eq!(
            status(&mut matcher, "src/gen/out.rs"),
            IgnoreStatus::Ignored
        );
    }

    #[test]
    fn agent_ignore_rules() {
        let repo = sample_repo();
        let mut matcher = hermetic().matcher(&repo.0);
        assert_eq!(
            status(&mut matcher, "secrets/key.txt"),
            IgnoreStatus::AgentIgnored
        );
        assert_eq!(
            status(&mut matcher, "src/server.pem"),
            IgnoreStatus::AgentIgnored
        );
        // Agent rules win over hidden-file filtering.
        assert_eq!(status(&mut matcher, ".env"), IgnoreStatus::AgentIgnored);
        assert!(status(&mut matcher, ".env").is_ignored());

        // The file name is configurable.
        repo.write(".agentignore", "README.md\n");
        let options = IgnoreOptions {
            agent_ignore_file: Some(".agentignore".to_owned()),
            ..hermetic()
        };
        let mut matcher = options.matcher(&repo.0);
        assert_eq!(
            status(&mut matcher, "README.md"),
            IgnoreStatus::AgentIgnored
        );
        assert_eq!(
            status(&mut matcher, "secrets/key.txt"),
            IgnoreStatus::Included
        );

        // And can be turned off.
        let options = IgnoreOptions {
            agent_ignore_file: None,
            ..hermetic()
        };
        let mut matcher = options.matcher(&repo.0);
        assert_eq!(
            status(&mut matcher, "secrets/key.txt"),
            IgnoreStatus::Included
        );
    }

    #[test]
    fn hidden_and_vcs_paths() {
        let repo = sample_repo();
        let mut matcher = hermetic().matcher(&repo.0);
        assert_eq!(
            status(&mut matcher, ".github/workflows/ci.yml"),
            IgnoreStatus::Ignored
        );
        assert_eq!(status(&mut matcher, ".git/HEAD"), IgnoreStatus::Ignored);

        let options = IgnoreOptions {
            skip_hidden: false,
            ..hermetic()
        };
        let mut matcher = options.matcher(&repo.0);
        assert_eq!(
            status(&mut matcher, ".github/workflows/ci.yml"),
            IgnoreStatus::Included
        );
        assert_eq!(status(&mut matcher, ".git/HEAD"), IgnoreStatus::Ignored);
        assert_eq!(matcher.check(".git", true), IgnoreStatus::Ignored);

        let options = IgnoreOptions {
            skip_hidden: false,
            skip_vcs_dirs: false,
            ..hermetic()
        };
        let mut matcher = options.matcher(&repo.0);
        assert_eq!(status(&mut matcher, ".git/HEAD"), IgnoreStatus::Included);
    }

    #[test]
    fn gitignore_needs_a_repository_by_default() {
        let dir = TempDir::new();
        dir.write(".gitignore", "*.log\n");
        dir.write(".ignore", "*.tmp\n");
        let mut matcher = hermetic().matcher(&dir.0);
        assert_eq!(status(&mut matcher, "a.log"), IgnoreStatus::Included);
        assert_eq!(status(&mut matcher, "a.tmp"), IgnoreStatus::Ignored);

        let options = IgnoreOptions {
            require_git: false,
            ..hermetic()
        };
        let mut matcher = options.matcher(&dir.0);
        assert_eq!(status(&mut matcher, "a.log"), IgnoreStatus::Ignored);
    }

    #[test]
    fn rules_from_parent_directories_apply() {
        let repo = sample_repo();
        let root = repo.0.join("src");
        let mut matcher = hermetic().matcher(&root);
        assert_eq!(
            status(&mut matcher, "server.pem"),
            IgnoreStatus::AgentIgnored
        );
        assert_eq!(status(&mut matcher, "debug.log"), IgnoreStatus::Ignored);

        let options = IgnoreOptions {
            parents: false,
            ..hermetic()
        };
        let mut matcher = options.matcher(&root);
        assert_eq!(status(&mut matcher, "server.pem"), IgnoreStatus::Included);
    }

    #[test]
    fn path_forms() {
        let repo = sample_repo();
        let mut matcher = hermetic().matcher(&repo.0);
        assert_eq!(matcher.root(), repo.0);
        let absolute = repo.0.join("app.log");
        assert_eq!(matcher.check(&absolute, false), IgnoreStatus::Ignored);
        assert_eq!(
            status(&mut matcher, "./src/../app.log"),
            IgnoreStatus::Ignored
        );
        assert_eq!(matcher.check("", true), IgnoreStatus::Included);
        assert_eq!(
            status(&mut matcher, "../elsewhere.txt"),
            IgnoreStatus::OutsideRoot
        );
        assert_eq!(
            matcher.check("/definitely/not/here", false),
            IgnoreStatus::OutsideRoot
        );
        assert!(!IgnoreStatus::OutsideRoot.is_ignored());
    }

    #[test]
    fn invalid_patterns_are_reported() {
        let dir = TempDir::new();
        dir.write(".ignore", "{a,b\nok.txt\n");
        let mut matcher = hermetic().matcher(&dir.0);
        assert_eq!(status(&mut matcher, "ok.txt"), IgnoreStatus::Ignored);
        let errors = matcher.take_errors();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(matcher.take_errors().is_empty());
    }

    #[test]
    fn agent_ignores_agrees_with_the_matcher() {
        let repo = sample_repo();
        let options = hermetic();
        let roots = Roots::new(&repo.0).expect("roots");
        let mut matcher = options.matcher(&repo.0);
        for (path, is_dir) in all_paths(&repo.0) {
            assert_eq!(
                options.agent_ignores(&roots, &repo.0.join(&path), is_dir),
                matcher.check(&path, is_dir) == IgnoreStatus::AgentIgnored,
                "{}",
                path.display()
            );
        }
        // A root itself, and a path in no root, are not excluded.
        assert!(!options.agent_ignores(&roots, &repo.0, true));
        assert!(!options.agent_ignores(&roots, Path::new("/definitely/not/here"), false));
        let off = IgnoreOptions {
            agent_ignore_file: None,
            ..hermetic()
        };
        assert!(!off.agent_ignores(&roots, &repo.0.join("secrets/key.txt"), false));

        // The deepest root that holds a path decides, with the rules above it
        // when `parents` is set.
        let roots = Roots::new(std::env::temp_dir().join("verona-elsewhere"))
            .and_then(|roots| roots.with_additional(repo.0.join("src")))
            .expect("roots");
        let pem = repo.0.join("src/server.pem");
        assert!(options.agent_ignores(&roots, &pem, false));
        let options = IgnoreOptions {
            parents: false,
            ..hermetic()
        };
        assert!(!options.agent_ignores(&roots, &pem, false));
    }

    /// The model-facing refusal for `path` in `env`, or `None` when the path
    /// is allowed.
    async fn refusal(
        options: &IgnoreOptions,
        env: &dyn Environment,
        path: &str,
        is_dir: bool,
        access: AgentAccess,
    ) -> Option<String> {
        let resolved = env.resolve(Path::new(path)).expect("resolves");
        options
            .refuse_agent_ignored(env, &resolved, is_dir, path, access)
            .await
            .err()
            .map(|error| error.to_string())
    }

    #[tokio::test]
    async fn refusals_cover_every_spelling_of_an_excluded_path() {
        let repo = sample_repo();
        let env = LocalEnvironment::new(&repo.0).expect("environment");
        let options = hermetic();
        let read = |path: &'static str| refusal(&options, &env, path, false, AgentAccess::Read);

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

        let dir = refusal(&options, &env, "secrets", true, AgentAccess::Read).await;
        assert!(dir.is_some_and(|message| message.contains("may not look inside it")));
        let write = refusal(&options, &env, "secrets/new.txt", false, AgentAccess::Write).await;
        assert!(
            write.is_some_and(|message| message.contains("may not create, change or delete it"))
        );

        let off = IgnoreOptions {
            agent_ignore_file: None,
            ..hermetic()
        };
        assert_eq!(
            refusal(&off, &env, "secrets/key.txt", false, AgentAccess::Read).await,
            None
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refusals_follow_symbolic_links() {
        use std::os::unix::fs::symlink;

        let repo = sample_repo();
        symlink(repo.0.join("secrets/key.txt"), repo.0.join("alias")).expect("link");
        symlink("secrets", repo.0.join("door")).expect("link");
        symlink("secrets/ghost.txt", repo.0.join("ghost")).expect("link");
        symlink("../README.md", repo.0.join("secrets/out")).expect("link");
        symlink("README.md", repo.0.join("readme-link")).expect("link");
        let env = LocalEnvironment::new(&repo.0).expect("environment");
        let options = hermetic();

        for (path, exclusion) in [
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
            let resolved = env.resolve(Path::new(path)).expect("resolves");
            assert_eq!(
                options.agent_exclusion(&env, &resolved, false).await,
                Some(exclusion),
                "{path}"
            );
        }
        let message = refusal(&options, &env, "alias", false, AgentAccess::Read)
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
            refusal(&options, &env, "readme-link", false, AgentAccess::Read).await,
            None
        );
        assert!(
            refusal(&options, &env, "door", true, AgentAccess::Read)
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
        symlink("../README.md", repo.0.join("secrets/out")).expect("link");
        symlink("secrets/out", repo.0.join("chain")).expect("link");
        // A relative target is read from the link's own directory.
        symlink("../secrets", repo.0.join("src/up")).expect("link");
        let env = LocalEnvironment::new(&repo.0).expect("environment");
        let root = env.roots().primary().to_path_buf();
        let hop = |path: &str, kind, leads_on| Hop {
            path: normalize_lexically(&root.join(path)),
            kind,
            leads_on,
        };
        let walk = async |path: &str| {
            link_hops(&env, &env.resolve(Path::new(path)).expect("resolves")).await
        };

        assert_eq!(
            walk("chain").await,
            Ok(vec![
                hop("chain", HopKind::Spelled, false),
                hop("chain", HopKind::Link, false),
                hop("secrets/out", HopKind::Target, false),
                hop("secrets/out", HopKind::Link, false),
                hop("README.md", HopKind::Target, false),
                hop("README.md", HopKind::Final, false),
            ])
        );
        // A link the rest of the path goes on below is a directory on the
        // way, and a missing file ends the walk.
        assert_eq!(
            walk("src/up/missing/new.txt").await,
            Ok(vec![
                hop("src/up/missing/new.txt", HopKind::Spelled, false),
                hop("src/up", HopKind::Link, true),
                hop("secrets", HopKind::Target, true),
                hop("secrets/missing/new.txt", HopKind::Final, false),
            ])
        );
        // A path without links has only its two ends.
        assert_eq!(
            walk("README.md").await,
            Ok(vec![
                hop("README.md", HopKind::Spelled, false),
                hop("README.md", HopKind::Final, false),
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
        let link = |target: &str, name: &str| symlink(target, repo.0.join(name)).expect("link");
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
        let env = LocalEnvironment::new(&repo.0).expect("environment");
        let options = hermetic();

        let last_allowed = format!("hop-{}", MAX_LINK_HOPS - 1);
        let too_long = format!("hop-{MAX_LINK_HOPS}");
        for (path, exclusion) in [
            ("chain", Some(AgentExclusion::Route)),
            ("src/key", Some(AgentExclusion::Target)),
            ("loop-a", Some(AgentExclusion::TooManyLinks)),
            (too_long.as_str(), Some(AgentExclusion::TooManyLinks)),
            ("allowed-chain", None),
            ("src/notes", None),
            (last_allowed.as_str(), None),
        ] {
            let resolved = env.resolve(Path::new(path)).expect("resolves");
            assert_eq!(
                options.agent_exclusion(&env, &resolved, false).await,
                exclusion,
                "{path}"
            );
        }
        assert_eq!(
            refusal(&options, &env, "chain", false, AgentAccess::Read)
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
            refusal(&options, &env, "loop-a", false, AgentAccess::Write)
                .await
                .as_deref(),
            Some(
                "Permission denied: `loop-a` goes through more than 40 symbolic links, so it \
                 cannot be checked against .veronaignore and the agent may not create, change or \
                 delete it. The links on the way may form a loop."
            )
        );
    }

    /// Every file and directory under `root`, relative to it, found without
    /// any ignore rules.
    fn all_paths(root: &Path) -> Vec<(PathBuf, bool)> {
        let mut found = Vec::new();
        let mut pending = vec![root.to_path_buf()];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(&dir).expect("read dir") {
                let path = entry.expect("dir entry").path();
                let is_dir = path.is_dir();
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

    #[test]
    fn matcher_agrees_with_walker() {
        let repo = sample_repo();
        for skip_hidden in [true, false] {
            for skip_vcs_dirs in [true, false] {
                let options = IgnoreOptions {
                    skip_hidden,
                    skip_vcs_dirs,
                    ..hermetic()
                };
                let walked: BTreeSet<PathBuf> = options
                    .walk_builder(&repo.0)
                    .build()
                    .map(|entry| {
                        let entry = entry.expect("walk entry");
                        entry
                            .path()
                            .strip_prefix(&repo.0)
                            .expect("under root")
                            .to_path_buf()
                    })
                    .collect();
                let mut matcher = options.matcher(&repo.0);
                for (path, is_dir) in all_paths(&repo.0) {
                    let status = matcher.check(&path, is_dir);
                    assert_eq!(
                        walked.contains(&path),
                        !status.is_ignored(),
                        "{} with {options:?}: matcher says {status:?}",
                        path.display()
                    );
                }
            }
        }
    }
}
