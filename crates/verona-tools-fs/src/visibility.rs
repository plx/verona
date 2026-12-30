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
//! - A line that the `ignore` crate and Git read differently, such as
//!   `{a,b}.env`, counts in both readings (#1475). A path is hidden when either
//!   reading of the files hides it. [`IgnorePatterns`] has the rules.
//! - A pattern, also one that starts with `!`, matches whatever the case and
//!   the Unicode composition where the file system ignores case (#1296). That
//!   is on macOS and Windows ([`NormalizedPath::HOST_IGNORES_CASE`]), and
//!   elsewhere when a directory also finds its ignore file under a name in
//!   another case. Each name of a path is judged both as given and as the
//!   file system spells it, so no other spelling of an entry that is there
//!   gets past.
//! - An ignore file that is there and cannot be read might hide anything in
//!   its directory and below it, so all of that is refused until a person
//!   fixes or removes the file (#1295). That goes for a file with a line that
//!   is not UTF-8 or not a valid pattern, too, whatever its other lines say,
//!   and for a directory that may not be searched, since it might have such a
//!   file. A file that is not there hides nothing.
//! - A walk needs the ignore files on the way to the directory it starts in
//!   and the ones in it. If one of those cannot be read, the call fails. One
//!   further down does not fail the walk, which leaves out everything in that
//!   directory and ends with a notice.
//! - A walk never opens an ignore file that is not a regular file, since a
//!   named pipe would keep it waiting for a writer (#1322). That goes for the
//!   files that only hold search rules, such as `.gitignore`, too: the walk
//!   treats one as it treats any ignore file that cannot be read. One of these
//!   that is a directory or `/dev/null` cannot block and hides nothing, so it
//!   counts as empty. The check comes right before the file is opened, so it
//!   does not see a file that something else takes the place of in between.
//! - A walk goes on without the patterns of a file with only search rules that
//!   it cannot open, and ends with a notice that names the file (#1546). It says
//!   nothing about one that the model may not see under each name that the file
//!   has on the way.
//! - A refusal or a notice names the unreadable file, never what is in it,
//!   since a pattern can spell out a hidden name. It names one only in a
//!   directory that the model may see.
//! - A path with more than [`MAX_LINK_HOPS`] links on the way, such as a loop,
//!   is always refused, since not every name can be checked. The names up to
//!   the limit still decide the words: when one of them is hidden, the refusal
//!   is the one for a hidden path and does not mention the links (#1515).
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
//!   an error: the suggestions that `read` makes, the diagnostics after an
//!   edit, and the scheduler when it tells a loop of links from a hidden path.
//! - [`PathVisibility::exclusion_of`] is for a caller that has followed the
//!   links already: the `lsp` tool, with the path policy in
//!   `verona-permissions`, and the notice after a rewind, which names changed
//!   files (`verona-core`, #1374).
//! - [`PathVisibility::reason_for_person`] makes the same check for the
//!   instruction loads of a session (`verona-core`, #797 and #1385). They leave
//!   a hidden file out, and `verona doctor` prints the reason. A person reads
//!   it, so it names the ignore file to change (#1402).
//! - [`PathVisibility::reason_to_refuse`] is for the scheduler in
//!   `verona-core`, which refuses a call that names a hidden path before it
//!   asks anyone to approve it (#873).
//!
//! File checkpoints have a list of ignore files of their own, which
//! `verona-checkpoint` reads only at the root of the checkout.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, ErrorKind};
use std::iter;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use ::ignore::{DirEntry, WalkBuilder};
use verona_config::ignore_patterns::{IgnorePatterns, Reading, ignores_case_in};
use verona_exec::env::{Environment, FileKind, Roots};
use verona_tools::context::ReadPathFilter;
use verona_tools::result::ToolError;
use verona_types::layout::GIT_MARKER;
use verona_types::links::{Hop, LinkWalk, MAX_LINK_HOPS, TooManyLinks};
use verona_types::{IgnoreFileName, NormalizedPath};

use crate::ignore::GIT_EXCLUDE;

mod spelling;

/// How many files a notice names when the patterns of several do not apply.
const MAX_NAMED_FILES: usize = 3;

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
    /// Whether every pattern ignores case. Otherwise a pattern does so only
    /// where the file system is seen to.
    ignores_case: bool,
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
    /// Whether the call looks inside it, so that the ignore files in it
    /// matter too.
    is_entered: bool,
}

impl PathVisibility {
    /// Hides what the ignore files with these names exclude.
    #[must_use]
    pub const fn from_ignore_files(names: Vec<IgnoreFileName>) -> Self {
        Self {
            ignore_files: names,
            ignores_case: NormalizedPath::HOST_IGNORES_CASE,
        }
    }

    /// Sets whether patterns ignore case wherever the ignore file is. Defaults
    /// to [`NormalizedPath::HOST_IGNORES_CASE`], as path protection does. When
    /// it is `false`, the patterns of an ignore file still ignore case if the
    /// directory of that file does.
    #[must_use]
    pub const fn case_insensitive(mut self, yes: bool) -> Self {
        self.ignores_case = yes;
        self
    }

    /// Hides nothing.
    #[must_use]
    pub const fn everything() -> Self {
        Self::from_ignore_files(Vec::new())
    }

    /// Whether this hides nothing at all, as [`everything`](Self::everything)
    /// does. The path of a link that loops may be shown then too, so ask before
    /// you follow the links for [`exclusion_of`](Self::exclusion_of).
    #[must_use]
    pub const fn hides_nothing(&self) -> bool {
        self.ignore_files.is_empty()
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
    /// loop, is refused too, since its hops cannot all be checked. If a name
    /// up to there is hidden, the refusal says only that. A path that an
    /// unreadable ignore file might hide is refused as well. An environment
    /// without [host files](Environment::has_host_files) has no ignore files to
    /// read, so nothing is refused there.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::PermissionDenied`], worded for the model, when
    /// the path is hidden or cannot be checked.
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
        self.follow(env, path, is_dir, false).await.err()
    }

    /// Checks every name that `path` has on the way, and what is in it when
    /// the call looks inside. Returns the rules for the names of the file
    /// itself, or how the path is hidden.
    async fn follow(
        &self,
        env: &dyn Environment,
        path: &Path,
        is_dir: bool,
        is_entered: bool,
    ) -> Result<Vec<Rules>, AgentExclusion> {
        if self.hides_nothing_in(env) {
            return Ok(Vec::new());
        }
        let (hops, followed) = link_hops(env, path).await;
        let names = names_of(&hops, is_dir, is_entered);
        // A hidden name comes before a loop, which would show that a link is
        // there.
        let rules = self.judge(env.roots(), names, followed.is_err()).await?;
        match followed {
            Ok(()) => Ok(rules),
            Err(TooManyLinks) => Err(AgentExclusion::TooManyLinks),
        }
    }

    /// Why a call may not name `path`, in the words that [`refuse`](Self::refuse)
    /// gives a tool, or `None` when it may.
    ///
    /// This is for a caller that sees the call before its tool does, and so
    /// does not know whether the tool takes a file or a directory. Like `read`,
    /// it takes `path` for a file first, so the answer is the same whether or
    /// not the path exists. A path that is a directory now is checked as one
    /// too, since a pattern that ends in `/` matches nothing else. The call is
    /// taken to look inside it, as `glob`, `list` and `grep` do.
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
        let exclusion = self.follow(env, path, true, true).await.err()?;
        Some(self.reason(shown, exclusion, access, true))
    }

    /// Whether nothing in `env` is hidden, whatever its path, because no
    /// ignore file is listed or none can be read there.
    fn hides_nothing_in(&self, env: &dyn Environment) -> bool {
        self.hides_nothing() || !env.has_host_files()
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
        let names = names_on_disk(names);
        let hidden = self.judge_blocking(roots, &names, false).err()?;
        Some(hidden.exclusion(roots))
    }

    /// Why the model may not see `shown`, in words for the person who can
    /// change that, or `None` when the model may see it.
    ///
    /// This is [`exclusion_of`](Self::exclusion_of) for a caller that reports
    /// to a person, and it takes `names` as that does. The reason gives the
    /// full path of the ignore file that decides. If several files hide the
    /// path, it names one of them. [`refusal`](Self::refusal) has the words
    /// for the model.
    #[must_use]
    pub fn reason_for_person<'a>(
        &self,
        roots: &Roots,
        names: impl IntoIterator<Item = &'a Path>,
        shown: &str,
    ) -> Option<String> {
        let names = names_on_disk(names);
        let (what, file) = match self.judge_blocking(roots, &names, false).err()? {
            Hidden::Excluded { spot, by } => {
                let file = by.display().to_string();
                let what = match spot {
                    Spot::Given => {
                        format!("`{shown}` is hidden from the model by the ignore file `{file}`")
                    }
                    Spot::End => format!(
                        "`{shown}` leads, through a symbolic link, to a path that the ignore \
                         file `{file}` hides from the model"
                    ),
                    Spot::Between => format!(
                        "`{shown}` follows symbolic links through a path that the ignore file \
                         `{file}` hides from the model"
                    ),
                };
                (what, file)
            }
            Hidden::Unreadable(UnreadableFile { path, problem }) => {
                let file = path.display();
                return Some(format!(
                    "`{shown}` cannot be checked, because the ignore file `{file}` cannot be \
                     read: {problem}. That file might hide the path from the model. Fix or \
                     remove `{file}`."
                ));
            }
        };
        Some(format!(
            "{what}. To let the model see the path, change `{file}`."
        ))
    }

    /// Runs [`judge_blocking`](Self::judge_blocking) off the async runtime.
    async fn judge(
        &self,
        roots: &Roots,
        names: Vec<Name>,
        is_cut: bool,
    ) -> Result<Vec<Rules>, AgentExclusion> {
        let (filter, roots) = (self.clone(), roots.clone());
        let judge = move || {
            let judged = filter.judge_blocking(&roots, &names, is_cut);
            judged.map_err(|hidden| hidden.exclusion(&roots))
        };
        tokio::task::spawn_blocking(judge)
            .await
            // The check itself failed, which only a panic does: refuse rather
            // than let the path through unchecked.
            .unwrap_or(Err(AgentExclusion::Path))
    }

    /// Checks each name of a path, the first of which is the path as spelled
    /// and the last where it leads, also as the file system spells it. Returns
    /// the rules for the names of the file itself, or how the path is hidden.
    /// This reads ignore files.
    ///
    /// `is_cut` says that the names stop at the limit on links. The last one is
    /// then not where the path leads, and which one it is depends on the length
    /// of a loop. The caller refuses such a path also when this returns rules.
    fn judge_blocking(
        &self,
        roots: &Roots,
        names: &[Name],
        is_cut: bool,
    ) -> Result<Vec<Rules>, Hidden> {
        let (mut judged, mut hidden) = (Vec::new(), Vec::new());
        let mut unreadable = None;
        for (at, name) in names.iter().enumerate() {
            // Several hops can give the path the same name.
            if names[..at].contains(name) {
                continue;
            }
            let stored = spelling::stored(&name.path);
            for path in iter::once(&name.path).chain(&stored) {
                let Some(mut rules) = self.rules_for(roots, path, is_cut) else {
                    continue;
                };
                let mut found = rules.hide(Path::new(""), name.is_dir);
                if found.is_ok() && name.is_entered {
                    found = rules.hide_inside(Path::new(""));
                }
                match found {
                    Ok(()) if name.is_end => judged.push(rules),
                    Ok(()) => {}
                    Err(Closed::Hidden { by }) => hidden.push((name, by)),
                    Err(Closed::Unreadable(file)) => unreadable = unreadable.or(Some(file)),
                }
            }
        }
        let hides = |name: Option<&Name>| {
            let mut hidden = hidden.iter();
            hidden.find_map(|(hidden, by)| (Some(*hidden) == name).then(|| by.clone()))
        };
        // What is hidden for certain comes first, so that nothing is said
        // about a file in a hidden directory.
        let (spot, by) = if let Some(by) = hides(names.first()) {
            (Spot::Given, by)
        } else if let Some((name, by)) = hidden.first().filter(|_| is_cut) {
            // As if the path ended at the first hidden name, with nothing there.
            let spot = if name.is_end {
                Spot::End
            } else {
                Spot::Between
            };
            (spot, by.clone())
        } else if let Some(by) = hides(names.last()) {
            (Spot::End, by)
        } else if let Some((_, by)) = hidden.first() {
            (Spot::Between, by.clone())
        } else {
            return unreadable.map_or(Ok(judged), |file| Err(Hidden::Unreadable(file)));
        };
        Err(Hidden::Excluded { spot, by })
    }

    /// The rules for `path`, an absolute path, and what is below it, or
    /// `None` when no root holds it. `is_cut` is as for
    /// [`judge_blocking`](Self::judge_blocking).
    fn rules_for(&self, roots: &Roots, path: &Path, is_cut: bool) -> Option<Rules> {
        let root = roots.deepest(path)?;
        let by_file = self
            .ignore_files
            .iter()
            .map(|file| Matcher::new(root, file, self.ignores_case, is_cut));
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
    /// the directory is hidden, or when an ignore file in it or on the way to
    /// it cannot be read.
    pub(crate) async fn walk(
        &self,
        env: &dyn Environment,
        dir: &Path,
        shown: &str,
    ) -> Result<VisibleWalk, ToolError> {
        match self.follow(env, dir, true, true).await {
            Ok(names) => Ok(VisibleWalk {
                dir: dir.to_path_buf(),
                ignores_case: self.ignores_case || names.iter().any(Rules::ignore_case),
                filter: self.clone(),
                roots: env.roots().clone(),
                names: Arc::new(Mutex::new(names)),
                closed: Arc::default(),
                unreadable: Arc::default(),
                passed_over: Arc::default(),
                unread_rules: Arc::default(),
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
            AgentExclusion::UnreadableFile { file, problem } => {
                return format!(
                    "`{shown}` cannot be checked, because the ignore file `{file}` cannot be \
                     read: {problem}. That file may ask to keep the agent away from the path, so \
                     the agent may not {verb}, and no permission rule or approval overrides that. \
                     Ask the user to fix or remove `{file}`."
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

/// The `names` of a path whose links the caller has followed, each taken for a
/// directory if it is one on the local disk.
fn names_on_disk<'a>(names: impl IntoIterator<Item = &'a Path>) -> Vec<Name> {
    names
        .into_iter()
        .map(|name| Name {
            path: name.to_path_buf(),
            is_dir: name.is_dir(),
            is_end: true,
            is_entered: false,
        })
        .collect()
}

/// Every name that `hops` give the file at the end of the path. `is_dir` says
/// whether that file is a directory, and `is_entered` whether the call looks
/// inside it.
fn names_of(hops: &[Hop], is_dir: bool, is_entered: bool) -> Vec<Name> {
    hops.iter()
        .flat_map(|hop| {
            // After its name for the file, a hop can give its own, which is a
            // directory that the rest of the path climbs out of.
            let names = hop.names().enumerate();
            names.map(|(at, path)| Name {
                path,
                is_dir: is_dir || at > 0,
                is_end: at == 0,
                is_entered: is_entered && at == 0,
            })
        })
        .collect()
}

/// How a path is hidden, with the ignore file that decides.
#[derive(Debug)]
enum Hidden {
    /// The ignore file `by` excludes a name of the path.
    Excluded { spot: Spot, by: PathBuf },
    /// An ignore file that cannot be read might exclude one.
    Unreadable(UnreadableFile),
}

/// Which name of a path is excluded.
#[derive(Clone, Copy, Debug)]
enum Spot {
    /// The path as given.
    Given,
    /// Where it leads, and not the path as given.
    End,
    /// Only one on the way.
    Between,
}

impl Hidden {
    /// The same for a tool, without the file that excludes the path.
    fn exclusion(self, roots: &Roots) -> AgentExclusion {
        match self {
            Self::Excluded { spot, .. } => match spot {
                Spot::Given => AgentExclusion::Path,
                Spot::End => AgentExclusion::Target,
                Spot::Between => AgentExclusion::Route,
            },
            Self::Unreadable(UnreadableFile { path, problem }) => AgentExclusion::UnreadableFile {
                file: roots.display(&path),
                problem,
            },
        }
    }
}

/// The rules that judge one name of a path, and what is below it.
#[derive(Debug)]
struct Rules {
    /// The name, relative to its root, and empty for the root itself.
    path: PathBuf,
    /// One matcher for each file name.
    by_file: Vec<Matcher>,
}

impl Rules {
    /// Is an error when any one matcher excludes the entry at `below` this
    /// name, or the name itself when `below` is empty, or might exclude it. A
    /// root itself is never hidden.
    fn hide(&mut self, below: &Path, is_dir: bool) -> Result<(), Closed> {
        self.ask(below, |matcher, path| matcher.excludes(path, is_dir))
    }

    /// The same for everything in the directory at `below`, which is not
    /// hidden itself. This is an error when an ignore file in it cannot be
    /// read.
    fn hide_inside(&mut self, below: &Path) -> Result<(), Closed> {
        self.ask(below, |matcher, path| matcher.rules_in(path).map(|_| ()))
    }

    /// Whether any pattern read so far ignores case.
    fn ignore_case(&self) -> bool {
        let read = self
            .by_file
            .iter()
            .flat_map(|matcher| matcher.dirs.values());
        read.flatten()
            .any(|patterns| patterns.layers().any(|layer| layer.patterns.ignore_case()))
    }

    /// Asks each matcher. One that excludes the path decides. Otherwise the
    /// unreadable file nearest the top is the answer, since files of another
    /// name might hide the directory that a deeper one is in.
    fn ask(
        &mut self,
        below: &Path,
        ask: impl Fn(&mut Matcher, &Path) -> Result<(), Closed>,
    ) -> Result<(), Closed> {
        let path = if below.as_os_str().is_empty() {
            self.path.clone()
        } else {
            self.path.join(below)
        };
        let mut unreadable: Option<UnreadableFile> = None;
        for matcher in &mut self.by_file {
            match ask(matcher, &path) {
                Ok(()) => {}
                Err(hidden @ Closed::Hidden { .. }) => return Err(hidden),
                Err(Closed::Unreadable(file)) => {
                    if unreadable
                        .as_ref()
                        .is_none_or(|top| file.depth() < top.depth())
                    {
                        unreadable = Some(file);
                    }
                }
            }
        }
        unreadable.map_or(Ok(()), |file| Err(Closed::Unreadable(file)))
    }
}

/// Matches paths in one root against the ignore files of one name: those in
/// the directories from the root down to the path, and those above the root.
/// It reads the files of a directory when it is first asked about a path in it,
/// and keeps them.
///
/// The `ignore` crate has a matcher like it, `IncrementalIgnore`. That one
/// passes over a file that it cannot read and does not say so.
#[derive(Debug)]
struct Matcher {
    file: IgnoreFileName,
    root: PathBuf,
    /// The root with its links resolved. The directories above this one count.
    real_root: PathBuf,
    /// Whether every pattern ignores case.
    ignores_case: bool,
    /// Whether the path is refused anyway, because the walk over its links gave
    /// up. Only then does a directory that is a loop count as one without an
    /// ignore file. Another path can have a name through a loop that the file
    /// system never enters, since a name takes `..` as it is spelled.
    is_cut: bool,
    /// What is known about each directory, relative to the root. A directory
    /// is here only when all those above it are and none of them is hidden.
    dirs: HashMap<PathBuf, DirRules>,
}

/// The patterns that apply in a directory. When it is closed, so is everything
/// in it.
type DirRules = Result<Patterns, Closed>;

/// Why the rules do not show a path.
#[derive(Clone, Debug)]
enum Closed {
    /// The ignore file `by` excludes the path or a directory above it.
    Hidden { by: PathBuf },
    /// An ignore file that cannot be read might exclude it.
    Unreadable(UnreadableFile),
}

/// The patterns of a directory's ignore file and of those above it.
#[derive(Clone, Debug, Default)]
struct Patterns(Option<Arc<Layer>>);

impl Patterns {
    /// The files, from the deepest up.
    fn layers(&self) -> impl Iterator<Item = &Layer> {
        iter::successors(self.0.as_deref(), |layer| layer.above.0.as_deref())
    }
}

/// The patterns of one ignore file.
#[derive(Debug)]
struct Layer {
    /// The path of the file.
    file: PathBuf,
    patterns: IgnorePatterns,
    /// Whether the file is above the root, and so matches paths by the name
    /// that the real root gives them.
    is_above_root: bool,
    /// Those of the files further up.
    above: Patterns,
}

impl Matcher {
    fn new(root: &Path, file: &IgnoreFileName, ignores_case: bool, is_cut: bool) -> Self {
        Self {
            file: file.clone(),
            root: root.to_path_buf(),
            // A root that is not there has no ignore files in it either.
            real_root: root.canonicalize().unwrap_or_else(|_| root.to_path_buf()),
            ignores_case,
            is_cut,
            dirs: HashMap::new(),
        }
    }

    /// Is an error when the files exclude `path`, which is relative to the
    /// root, or might. The deepest file with a pattern for it decides.
    fn excludes(&mut self, path: &Path, is_dir: bool) -> Result<(), Closed> {
        let Some(dir) = path.parent() else {
            // The root itself.
            return Ok(());
        };
        let patterns = self.rules_in(dir)?;
        self.check(&patterns, path, is_dir)
    }

    /// The patterns that apply in `dir`, which is relative to the root.
    fn rules_in(&mut self, dir: &Path) -> DirRules {
        if let Some(rules) = self.dirs.get(dir) {
            return rules.clone();
        }
        let down: Vec<&Path> = dir.ancestors().collect();
        let mut patterns = Patterns::default();
        for dir in down.into_iter().rev() {
            let rules = if let Some(rules) = self.dirs.get(dir) {
                rules.clone()
            } else {
                let rules = self.read(dir, patterns);
                self.dirs.insert(dir.to_path_buf(), rules.clone());
                rules
            };
            patterns = rules?;
        }
        Ok(patterns)
    }

    /// Reads the ignore file in `dir`, a directory in which `above` applies.
    /// The first one read is the root, together with the files above it.
    fn read(&self, dir: &Path, above: Patterns) -> DirRules {
        if !dir.as_os_str().is_empty() {
            self.check(&above, dir, true)?;
            return self.add(above, &self.root.join(dir), false);
        }
        let mut patterns = above;
        let parents: Vec<&Path> = self.real_root.ancestors().skip(1).collect();
        for parent in parents.into_iter().rev() {
            patterns = self.add(patterns, parent, true)?;
        }
        self.add(patterns, &self.root, false)
    }

    fn add(&self, above: Patterns, dir: &Path, is_above_root: bool) -> DirRules {
        let path = dir.join(self.file.as_str());
        let ignores_case = self.ignores_case || ignores_case_in(dir, self.file.as_str());
        match read_patterns(dir, &path, ignores_case) {
            Ok(patterns) if patterns.is_empty() => Ok(above),
            Ok(patterns) => Ok(Patterns(Some(Arc::new(Layer {
                file: path,
                patterns,
                is_above_root,
                above,
            })))),
            // No file can be in such a directory.
            Err(_) if self.is_cut && has_too_many_links(dir) => Ok(above),
            Err(problem) => Err(Closed::Unreadable(UnreadableFile { path, problem })),
        }
    }

    /// Is an error when `patterns` exclude `path` in any reading of them.
    fn check(&self, patterns: &Patterns, path: &Path, is_dir: bool) -> Result<(), Closed> {
        for reading in Reading::ALL {
            // The deepest file with a pattern for the path decides.
            let found = patterns.layers().find_map(|layer| {
                let root = if layer.is_above_root {
                    &self.real_root
                } else {
                    &self.root
                };
                let hides = layer.patterns.excludes(&root.join(path), is_dir, reading)?;
                Some(hides.then(|| layer.file.clone()))
            });
            if let Some(Some(by)) = found {
                return Err(Closed::Hidden { by });
            }
        }
        Ok(())
    }
}

/// An ignore file that is there and cannot be read, or not all of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UnreadableFile {
    path: PathBuf,
    /// What is wrong with it, for a sentence. It quotes nothing in the file.
    problem: String,
}

impl UnreadableFile {
    /// How far down the file is.
    fn depth(&self) -> usize {
        self.path.components().count()
    }
}

/// What is wrong with an ignore file that is not a regular file, or a link to
/// one. Opening a pipe would wait for a writer.
fn irregularity(found: &fs::Metadata) -> Option<&'static str> {
    if found.is_file() {
        None
    } else if found.is_dir() {
        Some("it is a directory")
    } else {
        Some("it is not a regular file")
    }
}

/// Whether a walk that opens the file for its patterns could wait for ever.
/// A directory gives an error at once and `/dev/null` is empty, so neither
/// says anything about what to leave out of a search.
fn could_block(found: &fs::Metadata) -> bool {
    !found.is_file() && !found.is_dir() && !is_null_device(found)
}

#[cfg(unix)]
fn is_null_device(found: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt as _;

    fs::metadata("/dev/null")
        .is_ok_and(|null| (null.dev(), null.ino()) == (found.dev(), found.ino()))
}

#[cfg(not(unix))]
const fn is_null_device(_found: &fs::Metadata) -> bool {
    false
}

/// The patterns in the ignore file at `path`, for the paths in `dir`. There
/// are none when there is no such file.
///
/// # Errors
///
/// Says what is wrong with a file that is there, when any of it cannot be
/// read, or that nobody can tell whether there is one.
fn read_patterns(dir: &Path, path: &Path, ignores_case: bool) -> Result<IgnorePatterns, String> {
    let is_missing = match fs::metadata(path) {
        Ok(found) => match irregularity(&found) {
            None => false,
            Some(problem) => return Err(problem.to_owned()),
        },
        Err(error) if error.kind() == ErrorKind::PermissionDenied => {
            // The file is there when it can be looked at without following a
            // link. Otherwise nobody can tell.
            return Err(if fs::symlink_metadata(path).is_ok() {
                error.to_string()
            } else {
                "it might not exist, but there is no permission to look in its directory".to_owned()
            });
        }
        // absent-ok: this is no absence, and the text says more than the error.
        Err(_) if fs::symlink_metadata(path).is_ok_and(|found| found.is_symlink()) => {
            return Err("it is a symbolic link that leads to no file".to_owned());
        }
        Err(error) if is_absence(&error) => true,
        Err(error) => return Err(error.to_string()),
    };
    let text = if is_missing {
        Vec::new()
    } else {
        match fs::read(path) {
            Ok(text) => text,
            // The file can go away before it is opened.
            Err(error) if is_absence(&error) => Vec::new(),
            Err(error) => return Err(error.to_string()),
        }
    };
    // A pattern can name a hidden path, so this gives the message, which says
    // which line is wrong, and not its source, which quotes the pattern.
    IgnorePatterns::parse(dir, &text, ignores_case).map_err(|error| error.to_string())
}

/// Whether the error means that there is no such file, and could not be one
/// at that path.
pub(crate) fn is_absence(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::NotFound
            | ErrorKind::NotADirectory
            | ErrorKind::InvalidFilename
            | ErrorKind::InvalidInput
    )
}

/// Whether `dir`, a path on the local disk, goes through more than
/// [`MAX_LINK_HOPS`] links, so that it leads to no directory.
fn has_too_many_links(dir: &Path) -> bool {
    local_link_hops(dir, None).1.is_err()
}

/// Every path that resolving `path` on the local disk passes through, as
/// [`link_hops`] finds them in an environment.
fn local_link_hops(path: &Path, root: Option<&Path>) -> (Vec<Hop>, Result<(), TooManyLinks>) {
    let mut followed = Ok(());
    let mut walk = LinkWalk::new(path, root);
    while let Some(entry) = walk.entry() {
        // absent-ok: an entry that is missing or cannot be read is no link to
        // follow.
        let target = fs::read_link(entry).ok();
        followed = walk.found(target);
        if followed.is_err() {
            break;
        }
    }
    (walk.finish().hops, followed)
}

/// The filter for the entries of one walk, from [`PathVisibility::walk`].
/// Clones share the rules they have read.
#[derive(Clone, Debug)]
pub(crate) struct VisibleWalk {
    dir: PathBuf,
    filter: PathVisibility,
    roots: Roots,
    /// Whether patterns ignore case in the directory it starts in.
    ignores_case: bool,
    /// The rules for each name of `dir`.
    names: Arc<Mutex<Vec<Rules>>>,
    /// The directories that the walk [does not go into](Self::close), each
    /// with the reason.
    closed: Arc<Mutex<HashMap<PathBuf, UnreadableFile>>>,
    /// The unreadable ignore files that the walk came to, one for each
    /// directory that it left out for that, in the order of the walk.
    unreadable: Arc<Mutex<Vec<UnreadableFile>>>,
    /// The files with search rules that the walk [passes
    /// over](Self::pass_over) once it goes into a directory.
    passed_over: Arc<Mutex<HashMap<PathBuf, Vec<UnreadableFile>>>>,
    /// Those of the directories that the walk went into, in its order.
    unread_rules: Arc<Mutex<Vec<UnreadableFile>>>,
}

impl VisibleWalk {
    /// The directory the walk starts in.
    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// Whether the walk leaves out the entry at `path`, under any name of the
    /// directory it starts in. That includes one that an unreadable ignore
    /// file might hide.
    pub(crate) fn hides(&self, path: &Path, is_dir: bool) -> bool {
        let Ok(below) = path.strip_prefix(&self.dir) else {
            // Not an entry of this walk, so there is nothing to judge it by.
            return true;
        };
        let mut names = self.names.lock().unwrap_or_else(PoisonError::into_inner);
        names
            .iter_mut()
            .any(|rules| rules.hide(below, is_dir).is_err())
    }

    /// The first ignore file that the walk needs in the directory `dir` and
    /// cannot read. The names of `dir` lead to the same files, so the first
    /// name, the one that the model wrote, is enough to say which.
    fn unreadable_in(&self, dir: &Path) -> Option<UnreadableFile> {
        let below = dir.strip_prefix(&self.dir).ok()?;
        let mut names = self.names.lock().unwrap_or_else(PoisonError::into_inner);
        names
            .iter_mut()
            .find_map(|rules| match rules.hide_inside(below) {
                Err(Closed::Unreadable(file)) => Some(file),
                Ok(()) | Err(Closed::Hidden { .. }) => None,
            })
    }

    /// The first ignore file that the walk would open in the directory `dir`
    /// and that is not a regular file. `search_files` are those that only hold
    /// search rules, and one of them counts only if [it could block the
    /// walk](could_block). This looks at the disk each time, so ask right
    /// before the walk goes on.
    pub(crate) fn irregular_in(
        &self,
        dir: &Path,
        search_files: Vec<PathBuf>,
    ) -> Option<UnreadableFile> {
        let own = self.filter.ignore_files.iter();
        let own = own.map(|file| (dir.join(file.as_str()), true));
        let search = search_files.into_iter().map(|path| (path, false));
        own.chain(search).find_map(|(path, hides_paths)| {
            // absent-ok: what cannot be looked at cannot block the walk.
            // `read_patterns` reports a file that hides paths and cannot be
            // read, and one that only holds search rules then adds none.
            let found = fs::metadata(&path).ok()?;
            if !hides_paths && !could_block(&found) {
                return None;
            }
            let problem = irregularity(&found)?.to_owned();
            let path = self.name_to_show(dir, path);
            Some(UnreadableFile { path, problem })
        })
    }

    /// The name to give for `path`, a file that the walk would open for the
    /// directory `dir`. The walk may show `dir`, and so a file in it. Git's
    /// exclude file is somewhere else, and in a linked worktree what leads to
    /// it can be in a hidden directory. It then goes by its usual name.
    fn name_to_show(&self, dir: &Path, path: PathBuf) -> PathBuf {
        if path.parent() == Some(dir) {
            return path;
        }
        // The way to it can have `..` in it, which would mislead the filter.
        let real = path
            .parent()
            // absent-ok: the file then goes by its usual name.
            .and_then(|parent| parent.canonicalize().ok())
            .zip(path.file_name())
            .map(|(parent, name)| parent.join(name));
        real.filter(|real| {
            let hidden = self.filter.exclusion_of(&self.roots, [real.as_path()]);
            hidden.is_none()
        })
        .unwrap_or_else(|| dir.join(GIT_MARKER).join(GIT_EXCLUDE))
    }

    /// Records that the walk shows the directory `dir` and does not go into
    /// it, because of `file`. [`hidden_in`](Self::hidden_in) then counts it.
    pub(crate) fn close(&self, dir: &Path, file: UnreadableFile) {
        let mut closed = self.closed.lock().unwrap_or_else(PoisonError::into_inner);
        closed.insert(dir.to_path_buf(), file);
    }

    /// Records that the patterns of `files`, which hold only search rules,
    /// do not apply when the walk goes into the directory `below`, because the
    /// files cannot be opened. The walk would read them for the directory
    /// `dir`. [`hidden_in`](Self::hidden_in) then keeps them for the notice.
    ///
    /// A file is left out when the model may not see it under any name that it
    /// has on the way, or `read_filter` does not allow one of these.
    pub(crate) fn pass_over(
        &self,
        below: &Path,
        dir: &Path,
        files: Vec<(PathBuf, ErrorKind)>,
        read_filter: Option<&dyn ReadPathFilter>,
    ) {
        for (path, problem) in files {
            let (hops, _) = local_link_hops(&path, self.roots.deepest(&path));
            let names: Vec<PathBuf> = hops.iter().flat_map(Hop::names).collect();
            let hidden = self
                .filter
                .exclusion_of(&self.roots, names.iter().map(PathBuf::as_path));
            let is_allowed =
                read_filter.is_none_or(|policy| names.iter().all(|name| policy.allows(name)));
            if hidden.is_some() || !is_allowed {
                continue;
            }
            let file = UnreadableFile {
                path: self.name_to_show(dir, path),
                problem: problem.to_string(),
            };
            let mut passed_over = self
                .passed_over
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            passed_over
                .entry(below.to_path_buf())
                .or_default()
                .push(file);
        }
    }

    /// The error, worded for the model, for a walk that cannot start because
    /// of `file`.
    pub(crate) fn cannot_start(&self, file: &UnreadableFile) -> ToolError {
        let dir = self.roots.display(&self.dir);
        let (file, problem) = (self.roots.display(&file.path), &file.problem);
        ToolError::failed(format!(
            "`{dir}` cannot be searched, because the ignore file `{file}` cannot be read: \
             {problem}. Ask the user to fix or remove `{file}`."
        ))
    }

    /// Tells `builder`, which applies the search rules, about the ignore
    /// files. A pattern in one that starts with `!` brings back into a listing
    /// what `.gitignore`, `.ignore` or the rule on hidden files leaves out.
    /// What the walk hides is for [`hides`](Self::hides) to say.
    ///
    /// The builder has one switch for the case of all its files. So where
    /// these patterns ignore case, `.gitignore` and `.ignore` do too, as
    /// `.gitignore` does for Git on such a file system. Without the switch, a
    /// file that a `!` pattern shows only in another case would be missing.
    pub(crate) fn add_search_rules(&self, builder: &mut WalkBuilder) {
        builder.ignore_case_insensitive(self.ignores_case);
        for file in &self.filter.ignore_files {
            builder.add_custom_ignore_filename(file.as_str());
        }
    }

    /// How many entries of the directory `entry` are hidden, when the walk
    /// goes into it. A hidden directory counts as one entry. A directory with
    /// an unreadable ignore file counts none, and is kept for
    /// [`unreadable_notice`](Self::unreadable_notice).
    ///
    /// Counting them here, and not where the walk drops them, keeps the
    /// number free of what the call searched for: a walk drops an entry that
    /// its search rules exclude before it asks this filter.
    pub(crate) fn hidden_in(&self, entry: &DirEntry, max_depth: Option<usize>) -> usize {
        let is_dir = |kind: Option<fs::FileType>| kind.is_some_and(|kind| kind.is_dir());
        // The start can be a link to a directory.
        let goes_in = (entry.depth() == 0 || is_dir(entry.file_type()))
            && max_depth.is_none_or(|max| entry.depth() < max);
        if !goes_in {
            return 0;
        }
        let passed_over = self
            .passed_over
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(entry.path());
        for file in passed_over.into_iter().flatten() {
            let mut unread = self
                .unread_rules
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            // The worktrees of a repository share its exclude file.
            if !unread.contains(&file) {
                unread.push(file);
            }
        }
        let closed = self
            .closed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(entry.path());
        if let Some(file) = closed {
            self.leave_out(file);
            return 0;
        }
        if self.filter.ignore_files.is_empty() {
            return 0;
        }
        let Ok(children) = fs::read_dir(entry.path()) else {
            // The walk reports a directory it cannot read.
            return 0;
        };
        if let Some(file) = self.unreadable_in(entry.path()) {
            self.leave_out(file);
            return 0;
        }
        children
            .flatten()
            .filter(|child| self.hides(&child.path(), is_dir(child.file_type().ok())))
            .count()
    }

    /// Keeps `file` for [`unreadable_notice`](Self::unreadable_notice).
    fn leave_out(&self, file: UnreadableFile) {
        let mut unreadable = self
            .unreadable
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        unreadable.push(file);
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

    /// Says that the walk so far left out directories because their ignore
    /// files cannot be read, and names the first of those files. `None` when
    /// it left out none.
    pub(crate) fn unreadable_notice(&self) -> Option<String> {
        let unreadable = self
            .unreadable
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let UnreadableFile { path, problem } = unreadable.first()?;
        let file = self.roots.display(path);
        Some(if unreadable.len() == 1 {
            format!(
                "Left out everything in 1 directory, because its ignore file cannot be read. \
                 `{file}`: {problem}. Ask the user to fix or remove it."
            )
        } else {
            format!(
                "Left out everything in {} directories, because their ignore files cannot be \
                 read. First: `{file}`: {problem}. Ask the user to fix or remove them.",
                unreadable.len()
            )
        })
    }

    /// Says that the patterns of files with search rules do not apply to the
    /// walk so far, because the files cannot be opened, and names the first of
    /// them. `None` when there are none.
    #[expect(
        clippy::let_underscore_must_use,
        reason = "fmt::Write for String cannot fail"
    )]
    pub(crate) fn unread_rules_notice(&self) -> Option<String> {
        let unread = self
            .unread_rules
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let file = |file: &UnreadableFile| self.roots.display(&file.path);
        match unread.as_slice() {
            [] => None,
            [one] => Some(format!(
                "The patterns of `{}` do not apply, because it cannot be read: {}.",
                file(one),
                one.problem
            )),
            several => {
                let mut notice = format!(
                    "The patterns of {} ignore files do not apply, because they cannot be read.",
                    several.len()
                );
                for one in several.iter().take(MAX_NAMED_FILES) {
                    let _ = write!(notice, " `{}`: {}.", file(one), one.problem);
                }
                let rest = several.len().saturating_sub(MAX_NAMED_FILES);
                if rest > 0 {
                    let _ = write!(notice, " And {rest} more.");
                }
                Some(notice)
            }
        }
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
/// The result is [`TooManyLinks`] after [`MAX_LINK_HOPS`] links, for a loop of
/// links or a chain too long to follow. A policy must refuse such a path, since
/// the hops are only those up to there.
pub async fn link_hops(env: &dyn Environment, path: &Path) -> (Vec<Hop>, Result<(), TooManyLinks>) {
    let mut followed = Ok(());
    let mut walk = LinkWalk::new(path, env.roots().deepest(path));
    while let Some(entry) = walk.entry() {
        let Ok(target) = env.read_link(entry).await else {
            break;
        };
        followed = walk.found(target);
        if followed.is_err() {
            break;
        }
    }
    (walk.finish().hops, followed)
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

/// How a path a tool was handed is hidden, or why it cannot be checked.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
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
    /// a loop does, so its hops cannot all be checked. None of the names up to
    /// there is hidden.
    TooManyLinks,
    /// An ignore file that might exclude the path is there and cannot be
    /// read.
    UnreadableFile {
        /// The ignore file, as [`Roots::display`] shows it.
        file: String,
        /// What is wrong with the file, to follow a colon. It quotes nothing
        /// that is in the file.
        problem: String,
    },
}

#[cfg(test)]
pub(crate) mod tests {
    use verona_exec::local::LocalEnvironment;
    use verona_types::links::HopKind;

    use super::*;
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

    /// The file that decides is the one to change: the deepest one with a
    /// pattern for the path, or the one that hides a directory above it.
    #[cfg(unix)]
    #[test]
    fn a_reason_for_a_person_names_the_ignore_file_to_change() {
        use std::os::unix::fs::symlink;

        let repo = sample_repo();
        repo.write("ws/.veronaignore", "vault/\n*.key\n");
        repo.write("ws/vault/.veronaignore", "!open.md\n");
        repo.write("ws/vault/open.md", "x\n");
        repo.write("ws/docs/.veronaignore", "!a.key\nnotes.md\n");
        repo.write("ws/docs/.other", "both.md\n");
        repo.write("ws/bad/.veronaignore", "[z-a]\n");
        repo.write(".veronaignore", "above.md\n");
        let base = repo.path().canonicalize().expect("a resolved directory");
        let root = base.join("ws");
        symlink("docs/notes.md", root.join("link")).expect("link");
        let roots = Roots::new(&root).expect("roots");
        let names =
            [".veronaignore", ".other"].map(|name| IgnoreFileName::new(name).expect("a name"));
        let filter = PathVisibility::from_ignore_files(names.into());
        let reason = |names: &[&str]| {
            let names: Vec<_> = names.iter().map(|name| root.join(name)).collect();
            filter.reason_for_person(&roots, names.iter().map(PathBuf::as_path), "it")
        };
        let base = base.display();

        for (name, file) in [
            ("vault/open.md", "ws/.veronaignore"),
            ("docs/b.key", "ws/.veronaignore"),
            ("docs/notes.md", "ws/docs/.veronaignore"),
            ("docs/both.md", "ws/docs/.other"),
            ("docs/above.md", ".veronaignore"),
        ] {
            let expected = format!(
                "`it` is hidden from the model by the ignore file `{base}/{file}`. To let the \
                 model see the path, change `{base}/{file}`."
            );
            assert_eq!(reason(&[name]), Some(expected), "{name}");
        }
        assert_eq!(reason(&["docs/a.key"]), None);

        let file = format!("{base}/ws/docs/.veronaignore");
        assert_eq!(
            reason(&["link", "docs/notes.md"]),
            Some(format!(
                "`it` leads, through a symbolic link, to a path that the ignore file `{file}` \
                 hides from the model. To let the model see the path, change `{file}`."
            ))
        );
        assert_eq!(
            reason(&["one", "docs/notes.md", "two"]),
            Some(format!(
                "`it` follows symbolic links through a path that the ignore file `{file}` hides \
                 from the model. To let the model see the path, change `{file}`."
            ))
        );
        let file = format!("{base}/ws/bad/.veronaignore");
        assert_eq!(
            reason(&["bad/new.md"]),
            Some(format!(
                "`it` cannot be checked, because the ignore file `{file}` cannot be read: line 1 \
                 is not a valid pattern. That file might hide the path from the model. Fix or \
                 remove `{file}`."
            ))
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
            let (hops, followed) =
                link_hops(&env, &env.resolve(Path::new(path)).expect("resolves")).await;
            followed.map(|()| hops)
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

    /// A hidden name gives the refusal it would give with nothing there, so a
    /// loop of links does not show that something is.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_hidden_loop_reads_as_nothing_there() {
        use std::os::unix::fs::symlink;

        let answers = async |looped: bool| {
            let repo = Workspace::new();
            repo.write(".veronaignore", "/secrets/\n/odd-1\n/even-1\n*.key\n");
            repo.mkdir("secrets");
            repo.mkdir("shut");
            fs::create_dir(repo.path().join("shut/.veronaignore")).expect("directory");
            let link = |target: &str, name: &str| {
                symlink(target, repo.path().join(name)).expect("link");
            };
            // Links that the model may see.
            link("secrets/x", "door");
            link("door", "door-to-door");
            link("odd-1", "to-odd");
            link("even-1", "to-even");
            link("secrets/x/../../open", "climb");
            if looped {
                link("x", "secrets/x");
                link("x", "shut/x");
                link("plain", "plain");
                // One name of the loop is hidden. These two differ in which
                // name the walk gives up at.
                link("odd-2", "odd-1");
                link("odd-1", "odd-2");
                link("even-2", "even-1");
                link("even-3", "even-2");
                link("even-1", "even-3");
            }
            let env = LocalEnvironment::new(repo.path()).expect("environment");
            let filter = PathVisibility::default();
            let mut answers = Vec::new();
            for path in [
                "secrets/x",
                "secrets/x/below",
                "door",
                "door/below",
                "door-to-door",
                "to-odd",
                "to-even",
                "climb",
                "odd-1",
                // A loop that the model may see, with a hidden name below it.
                "plain/a.key",
                // An ignore file that cannot be read might hide this one.
                "shut/x",
            ] {
                for access in [AgentAccess::Read, AgentAccess::Write] {
                    let text = refusal(&filter, &env, path, false, access).await;
                    let resolved = env.resolve(Path::new(path)).expect("resolves");
                    let reason = filter.reason_to_refuse(&env, &resolved, path, access).await;
                    let reason = reason.map(|reason| format!("Permission denied: {reason}"));
                    assert_eq!(text, reason, "{path}");
                    answers.push((path, text));
                }
                let start = env.resolve(Path::new(path)).expect("resolves");
                let walk = filter.walk(&env, &start, path).await;
                answers.push((path, walk.err().map(|error| error.to_string())));
            }
            answers
        };
        let (with_loops, with_nothing) = (answers(true).await, answers(false).await);
        for ((path, looped), (_, nothing)) in with_loops.iter().zip(&with_nothing) {
            // Nothing hidden is on the way to `climb` until a link is there.
            // It is refused, as with any other link there.
            if *path == "climb" {
                let looped = looped.as_deref().expect("refused");
                assert!(looped.contains("`climb` follows symbolic links through a path"));
                continue;
            }
            assert_eq!(looped, nothing, "{path}");
            assert!(looped.is_some(), "{path}");
        }
        let door = with_loops.iter().find(|(path, _)| *path == "door");
        let door = door.and_then(|(_, text)| text.as_deref()).expect("refused");
        assert!(door.contains("`door` leads, through a symbolic link, to a path"));
    }

    /// A loop that touches no hidden name is still refused as one, however the
    /// path goes on and whatever the tool does with it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_visible_loop_is_refused_as_a_loop() {
        use std::os::unix::fs::symlink;

        let repo = sample_repo();
        for (target, name) in [("b", "src/a"), ("a", "src/b"), ("src/a", "door")] {
            symlink(target, repo.path().join(name)).expect("link");
        }
        let env = LocalEnvironment::new(repo.path()).expect("environment");
        let filter = PathVisibility::default();
        for path in ["src/a", "src/a/below/x.txt", "door", "door/x.txt"] {
            for (is_dir, verb) in [(false, "read it"), (true, "look inside it")] {
                let expected = format!(
                    "Permission denied: `{path}` goes through more than 40 symbolic links, so it \
                     cannot be checked against .veronaignore and the agent may not {verb}. The \
                     links on the way may form a loop."
                );
                let text = refusal(&filter, &env, path, is_dir, AgentAccess::Read).await;
                assert_eq!(text.as_deref(), Some(expected.as_str()));
                if is_dir {
                    let start = env.resolve(Path::new(path)).expect("resolves");
                    let walk = filter.walk(&env, &start, path).await;
                    let error = walk.err().map(|error| error.to_string());
                    assert_eq!(error, Some(expected));
                }
            }
        }
    }

    /// A name takes `..` as it is spelled, so it can go through a loop that the
    /// file system never enters. Whether an ignore file hides that name is then
    /// unknown, and the path is refused, although it leads to a file.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_name_through_a_loop_refuses_a_path_that_leads_elsewhere() {
        use std::os::unix::fs::symlink;

        let repo = Workspace::new();
        repo.write("far/docs/notes.txt", "notes\n");
        repo.mkdir("far/deep");
        for (target, name) in [
            ("far/deep", "near"),
            ("docs", "docs"),
            // The file system reads `near/..` as `far`, not as the root.
            ("near/../docs/notes.txt", "door"),
        ] {
            symlink(target, repo.path().join(name)).expect("link");
        }
        let env = LocalEnvironment::new(repo.path()).expect("environment");
        assert!(fs::read(repo.path().join("door")).is_ok());

        let filter = PathVisibility::default();
        let text = refusal(&filter, &env, "door", false, AgentAccess::Read).await;
        let text = text.expect("refused");
        assert!(text.contains("the ignore file `docs/.veronaignore` cannot be read"));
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
            let (hops, followed) = link_hops(&env, &resolved).await;
            assert_eq!(followed, Ok(()), "{path}");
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

    /// With the option set, no spelling of a hidden name gets past the
    /// patterns, whether or not the file exists, and `!` brings back what it
    /// names in any case.
    #[tokio::test]
    async fn patterns_ignore_case_where_the_host_does() {
        let repo = Workspace::new();
        repo.write(
            ".veronaignore",
            "secrets/\n*.PEM\n!Public.pem\n/sub/\u{e9}tude/\nstra\u{df}e\n[[:upper:]]1\n\\!b[a-c]\n",
        );
        repo.write("secrets/key.txt", "x\n");
        repo.write("sub/.veronaignore", "!Shown.PEM\nEXTRA\n");
        // Patterns above the root count as well.
        let env = LocalEnvironment::new(repo.path().join("sub"))
            .and_then(|env| env.with_additional_root(repo.path()))
            .expect("environment");
        let top = env.roots().additional()[0].clone();
        let insensitive = PathVisibility::default().case_insensitive(true);
        let sensitive = PathVisibility::default().case_insensitive(false);
        // The file system decides what the option leaves open.
        let volume_ignores_case = repo.path().join(".VERONAIGNORE").exists();

        // Whether each path is hidden, and whether it is with regard to case.
        for (path, hidden, as_written) in [
            ("secrets/key.txt", true, true),
            ("SECRETS/key.txt", true, false),
            ("Secrets/new/file", true, false),
            ("server.pem", true, false),
            ("server.PEM", true, true),
            ("Public.pem", false, true),
            ("PUBLIC.PEM", false, true),
            ("sub/shown.pem", false, false),
            ("sub/other.pem", true, false),
            ("sub/extra", true, false),
            ("sub/\u{e9}tude/x", true, true),
            // The other ways to write it.
            ("sub/e\u{301}tude/x", true, false),
            ("sub/\u{c9}TUDE/x", true, false),
            ("SUB/E\u{301}TUDE/x", true, false),
            ("STRASSE", true, false),
            // A class of letters means the same as before.
            ("A1", true, true),
            ("a1", true, false),
            ("!B[A-C]", false, false),
            ("!BB", true, false),
            ("secrets-not", false, false),
            ("sub/etude/x", false, false),
        ] {
            let path = top.join(path);
            for (filter, expected) in [
                (&insensitive, hidden),
                (
                    &sensitive,
                    if volume_ignores_case {
                        hidden
                    } else {
                        // `!Public.pem` names nothing that `*.PEM` hides.
                        as_written && !path.ends_with("Public.pem")
                    },
                ),
            ] {
                let answer = filter.exclusion(&env, &path, false).await;
                assert_eq!(answer.is_some(), expected, "{}", path.display());
            }
        }
        assert_eq!(
            PathVisibility::default(),
            PathVisibility::default().case_insensitive(NormalizedPath::HOST_IGNORES_CASE)
        );
    }

    /// A pattern that only folding breaks does not make its file unreadable,
    /// which would refuse everything next to it.
    #[tokio::test]
    async fn folding_makes_no_pattern_invalid() {
        let repo = Workspace::new();
        repo.write(".veronaignore", "[\u{c0}-\u{17f}]*.txt\nsecrets/\n");
        let env = LocalEnvironment::new(repo.path()).expect("environment");
        let filter = PathVisibility::default().case_insensitive(true);
        for (path, expected) in [
            ("SECRETS/key", Some(AgentExclusion::Path)),
            ("\u{c9}tude.TXT", Some(AgentExclusion::Path)),
            // Only folding joins the letter and its accent.
            ("E\u{301}tude.txt", Some(AgentExclusion::Path)),
            ("notes.txt", None),
        ] {
            let found = exclusion(&filter, &env, path, false).await;
            assert_eq!(found, expected, "{path}");
        }
    }

    /// A range that is the wrong way round, and that folding would turn right.
    #[tokio::test]
    async fn folding_makes_no_invalid_pattern_valid() {
        let repo = Workspace::new();
        repo.write(".veronaignore", "[\u{17f}-\u{c0}]*.txt\n");
        let env = LocalEnvironment::new(repo.path()).expect("environment");
        for ignores_case in [false, true] {
            let filter = PathVisibility::default().case_insensitive(ignores_case);
            let found = exclusion(&filter, &env, "notes.md", false).await;
            let Some(AgentExclusion::UnreadableFile { problem, .. }) = found else {
                panic!("ignores case: {ignores_case}, {found:?}");
            };
            assert_eq!(problem, "line 1 is not a valid pattern");
        }
    }

    /// Folding takes some letters out of a range or a class, such as `ß`, which
    /// becomes `ss`. The spelling on the disk still counts.
    #[tokio::test]
    async fn folding_shows_nothing_that_the_pattern_hides_as_written() {
        for (pattern, path) in [
            ("[\u{c0}-\u{df}]*.txt", "\u{df}.txt"),
            ("[\u{c0}-\u{17f}]*.txt", "\u{17f}.txt"),
            ("[\u{100}-\u{148}]*.txt", "\u{130}.txt"),
            ("[!a-z]*.txt", "\u{df}.txt"),
            ("!\u{c9}.txt\n[\u{c0}-\u{df}]*.txt", "\u{df}.txt"),
        ] {
            let repo = Workspace::new();
            repo.write(".veronaignore", &format!("{pattern}\n"));
            let env = LocalEnvironment::new(repo.path()).expect("environment");
            for ignores_case in [false, true] {
                let filter = PathVisibility::default().case_insensitive(ignores_case);
                assert_eq!(
                    exclusion(&filter, &env, path, false).await,
                    Some(AgentExclusion::Path),
                    "{pattern} and {path}, ignores case: {ignores_case}"
                );
            }
        }
    }

    /// A directory that finds its ignore file under another case ignores case,
    /// whatever the host does by default. Two names for one file look the
    /// same as that, and two files do not.
    #[cfg(unix)]
    #[tokio::test]
    async fn patterns_ignore_case_where_the_directory_does() {
        for (same_file, hidden) in [(true, true), (false, false)] {
            let repo = Workspace::new();
            repo.write(".veronaignore", "secrets/\n*.key\n!KEEP.key\n");
            let other = repo.path().join(".VERONAIGNORE");
            if other.exists() {
                // A volume that ignores case, where there can be only one.
                continue;
            }
            if same_file {
                fs::hard_link(repo.path().join(".veronaignore"), other).expect("link");
            } else {
                fs::write(other, "").expect("write");
            }
            let env = LocalEnvironment::new(repo.path()).expect("environment");
            let filter = PathVisibility::default().case_insensitive(false);
            assert_eq!(
                exclusion(&filter, &env, "SECRETS/key.txt", false).await,
                hidden.then_some(AgentExclusion::Path)
            );
            let root = env.roots().primary();
            let walk = filter.walk(&env, root, ".").await.expect("may walk");
            assert_eq!(walk.hides(&root.join("SECRETS"), true), hidden);
            assert_eq!(walk.hides(&root.join("keep.key"), false), !hidden);
            // The search rules follow.
            assert_eq!(walk.ignores_case, hidden);
        }
    }

    /// The same on a disk that ignores case, as macOS volumes do by default.
    /// CI runs this on macOS.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_file_system_that_ignores_case_gives_no_way_around_the_filter() {
        use std::os::unix::fs::symlink;

        let repo = Workspace::new();
        repo.write(".veronaignore", "Vault/\n*.key\n!KEEP.key\n\u{e9}tude\n");
        repo.write("vault/note.txt", "x\n");
        repo.write("sub/some.key", "x\n");
        repo.write("sub/keep.key", "x\n");
        repo.write("e\u{301}tude", "x\n");
        if !repo.path().join("VAULT/note.txt").exists() {
            // A volume that tells case apart has no such spelling.
            return;
        }
        let env = LocalEnvironment::new(repo.path()).expect("environment");
        let root = env.roots().primary().to_path_buf();
        // Absolute links can spell the workspace in another case, too.
        let upper = PathBuf::from(root.to_str().expect("UTF-8").to_uppercase());
        symlink(upper.join("vault/note.txt"), root.join("door")).expect("link");
        symlink("../readme", root.join("vault/out")).expect("link");
        symlink(upper.join("VAULT/OUT"), root.join("chain")).expect("link");
        repo.write("readme", "x\n");

        // With the option off, the file system is asked instead.
        for filter in [
            PathVisibility::default().case_insensitive(true),
            PathVisibility::default().case_insensitive(false),
        ] {
            for (path, expected) in [
                ("vault/note.txt", Some(AgentExclusion::Path)),
                ("VAULT/note.txt", Some(AgentExclusion::Path)),
                ("VAULT/new.txt", Some(AgentExclusion::Path)),
                ("SUB/SOME.KEY", Some(AgentExclusion::Path)),
                ("\u{e9}tude", Some(AgentExclusion::Path)),
                ("e\u{301}tude", Some(AgentExclusion::Path)),
                ("\u{c9}TUDE", Some(AgentExclusion::Path)),
                ("door", Some(AgentExclusion::Target)),
                ("chain", Some(AgentExclusion::Route)),
                ("SUB/Keep.key", None),
                ("README", None),
            ] {
                assert_eq!(
                    exclusion(&filter, &env, path, false).await,
                    expected,
                    "{path}"
                );
            }
            let start = env.resolve(Path::new("SUB")).expect("resolves");
            let walk = filter.walk(&env, &start, "SUB").await.expect("may walk");
            assert!(walk.hides(&start.join("some.key"), false));
            assert!(!walk.hides(&start.join("keep.key"), false));
            let vault = env.resolve(Path::new("VAULT")).expect("resolves");
            assert!(filter.walk(&env, &vault, "VAULT").await.is_err());
        }
        // A link keeps the spelling it was given, as does a missing name.
        for (path, stored) in [
            ("VAULT/NOTE.TXT", "vault/note.txt"),
            ("VAULT/NEW", "vault/NEW"),
            ("VAULT/OUT", "vault/OUT"),
        ] {
            let found = spelling::stored(&upper.join(path));
            assert_eq!(found, Some(root.join(stored)), "{path}");
        }
    }

    /// The `ignore` crate and Git read some lines differently, and what either
    /// one hides is hidden (#1475). A `!` line shows a path only when it is
    /// shown in both readings.
    #[tokio::test]
    async fn a_path_is_hidden_when_either_reading_of_a_line_hides_it() {
        let repo = Workspace::new();
        repo.write(
            ".veronaignore",
            "secret{1}.txt\n{a,b}.env\n*.{pem,key}\n*.md\n!{a,b}.md\nopen{\n[\\]]x\n{\u{c9},b}.log\n",
        );
        repo.write(
            "sub/.veronaignore",
            "!*.{pem,key}\n!a.env\n!c.md\nold**/x\n",
        );
        let env = LocalEnvironment::new(repo.path()).expect("environment");
        let root = env.roots().primary();
        for ignores_case in [false, true] {
            let filter = PathVisibility::default().case_insensitive(ignores_case);
            let walk = filter.walk(&env, root, ".").await.expect("may walk");
            let mut cases = vec![
                ("secret{1}.txt", true),
                ("secret1.txt", true),
                ("secret2.txt", false),
                ("sub/{a,b}.env", true),
                ("b.env", true),
                ("c.env", false),
                ("{a,b}.env/file", true),
                ("server.key", true),
                ("server.{pem,key}", true),
                // `*.md` hides the first one in Git, and the second one in the
                // crate.
                ("a.md", true),
                ("{a,b}.md", true),
                // A line that is only good for Git.
                ("open{", true),
                ("open", false),
                ("]x", true),
                // A deeper file takes back in both readings what it names.
                ("sub/server.key", false),
                ("sub/server.{pem,key}", false),
                ("sub/a.env", false),
                ("sub/c.md", false),
                ("sub/a.md", true),
                ("sub/old/deep/x", true),
                ("sub/old/deep/y", false),
                ("\u{c9}.log", true),
                ("{\u{c9},b}.log", true),
                ("e\u{301}.txt", false),
            ];
            if ignores_case {
                cases.extend([
                    ("SECRET{1}.TXT", true),
                    ("SECRET1.TXT", true),
                    ("sub/SERVER.{PEM,KEY}", false),
                    ("OPEN{", true),
                    ("e\u{301}.LOG", true),
                    ("{e\u{301},B}.LOG", true),
                ]);
            }
            for (path, hidden) in cases {
                let found = exclusion(&filter, &env, path, false).await;
                assert_eq!(found.is_some(), hidden, "{path}, {ignores_case}: {found:?}");
                assert_eq!(walk.hides(&root.join(path), false), hidden, "{path}");
            }
        }
    }

    /// Before #1475 an ignore file with a single brace was unreadable, and all
    /// that it could hide was refused.
    #[tokio::test]
    async fn a_line_with_a_single_brace_hides_the_name_with_the_brace() {
        let repo = Workspace::new();
        repo.write(".veronaignore", "classified/{a\n");
        repo.write("classified/{a", "x\n");
        repo.write("classified/b", "x\n");
        let env = LocalEnvironment::new(repo.path()).expect("environment");
        let filter = PathVisibility::default();
        let path = "classified/{a";
        let refused = refusal(&filter, &env, path, false, AgentAccess::Read).await;
        let refused = refused.expect("refused");
        let reason = "`classified/{a` is excluded by a .veronaignore file, ";
        assert!(refused.contains(reason), "{refused}");
        let path = "classified/b";
        let shown = refusal(&filter, &env, path, false, AgentAccess::Read).await;
        assert_eq!(shown, None);
    }

    /// The ignore file in a hidden directory is not named under another
    /// spelling of the directory either.
    #[tokio::test]
    async fn no_spelling_makes_a_refusal_name_a_file_in_a_hidden_directory() {
        let repo = Workspace::new();
        repo.write(".veronaignore", "secrets/\n");
        // On a volume that tells case apart, this stands in for the same
        // directory.
        repo.mkdir("SECRETS/.veronaignore");
        let env = LocalEnvironment::new(repo.path()).expect("environment");
        let filter = PathVisibility::default().case_insensitive(true);
        for spelled in ["SECRETS/key", "secrets/key", "SECRETS"] {
            let resolved = env.resolve(Path::new(spelled)).expect("resolves");
            let reason = filter
                .reason_to_refuse(&env, &resolved, spelled, AgentAccess::Read)
                .await
                .expect("refused");
            let expected = format!("`{spelled}` is excluded by a .veronaignore file, ");
            assert!(reason.starts_with(&expected), "{reason}");
        }
    }

    /// Puts something unreadable at a path.
    #[cfg(unix)]
    pub(crate) type Spoil = fn(&Path);

    /// Each way to spoil the ignore file at a path, and what a refusal says is
    /// wrong with it. None depends on who runs the tests.
    #[cfg(unix)]
    pub(crate) const SPOILED: [(&str, Spoil); 6] = {
        use std::os::unix::fs::symlink;

        [
            ("it is a directory", |file| {
                fs::create_dir(file).expect("directory");
            }),
            ("it is not a regular file", |file| {
                symlink("/dev/null", file).expect("link");
            }),
            ("it is a symbolic link that leads to no file", |file| {
                symlink("missing", file).expect("link");
            }),
            ("it is a symbolic link that leads to no file", |file| {
                symlink(file.file_name().expect("name"), file).expect("link");
            }),
            ("line 2 is not UTF-8", |file| {
                fs::write(file, b"unrelated\ncaf\xe9/\nkey.txt\n").expect("write");
            }),
            ("line 2 is not a valid pattern", |file| {
                fs::write(file, "unrelated\nclassified/[b-a]\nkey.txt\n").expect("write");
            }),
        ]
    };

    /// The refusal of `path`, which the ignore file `file` might hide.
    #[cfg(unix)]
    fn unchecked(path: &str, file: &str, problem: &str, verb: &str) -> String {
        format!(
            "Permission denied: `{path}` cannot be checked, because the ignore file `{file}` \
             cannot be read: {problem}. That file may ask to keep the agent away from the path, \
             so the agent may not {verb}, and no permission rule or approval overrides that. Ask \
             the user to fix or remove `{file}`."
        )
    }

    /// Nobody knows what such a file hides, so every path that it could hide
    /// is refused, at any depth, and no other path is.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unreadable_ignore_file_refuses_what_it_could_hide() {
        for (problem, spoil) in SPOILED {
            let repo = sample_repo();
            repo.write("sub/deep/key.txt", "x\n");
            // A deeper file that would decide by itself does not help.
            repo.write("sub/deep/.veronaignore", "!key.txt\n");
            let file = "sub/.veronaignore";
            spoil(&repo.path().join(file));
            let env = LocalEnvironment::new(repo.path()).expect("environment");
            let filter = PathVisibility::default();
            let answer =
                async |path, is_dir, access| refusal(&filter, &env, path, is_dir, access).await;
            for (path, is_dir, access, verb) in [
                ("sub/deep/key.txt", false, AgentAccess::Read, "read it"),
                ("sub/missing", false, AgentAccess::Read, "read it"),
                ("sub/deep", true, AgentAccess::Read, "look inside it"),
                (
                    "sub/new.txt",
                    false,
                    AgentAccess::Write,
                    "create, change or delete it",
                ),
            ] {
                assert_eq!(
                    answer(path, is_dir, access).await,
                    Some(unchecked(path, file, problem, verb)),
                );
            }
            // The agent cannot repair the file itself.
            assert!(answer(file, false, AgentAccess::Write).await.is_some());
            for path in ["README.md", "src/main.rs", "sub"] {
                assert_eq!(answer(path, false, AgentAccess::Read).await, None, "{path}");
            }
            let excluded = answer("secrets/key.txt", false, AgentAccess::Read).await;
            assert!(excluded.is_some_and(|text| text.contains("is excluded by")));

            // The same for a caller that follows the links itself.
            let roots = env.roots();
            let key = roots.primary().join("sub/deep/key.txt");
            assert!(filter.exclusion_of(roots, [&*key]).is_some());
            let readme = roots.primary().join("README.md");
            assert_eq!(filter.exclusion_of(roots, [&*readme]), None);

            // A directory's own file matters to a tool that looks inside it,
            // and the scheduler takes any call on a directory for one.
            for (dir, refused) in [("sub", true), ("sub/deep", true), ("src", false)] {
                let expected = refused.then(|| unchecked(dir, file, problem, "look inside it"));
                let path = env.resolve(Path::new(dir)).expect("resolves");
                let walk = filter.walk(&env, &path, dir).await;
                assert_eq!(walk.err().map(|error| error.to_string()), expected, "{dir}");
                let reason = filter
                    .reason_to_refuse(&env, &path, dir, AgentAccess::Read)
                    .await;
                assert_eq!(reason.is_some(), refused, "{dir}: {reason:?}");
            }
        }
    }

    /// Without permission to read the file, too. A superuser can read it all
    /// the same, and then its patterns apply.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_ignore_file_without_read_permission_refuses_what_it_could_hide() {
        use std::os::unix::fs::PermissionsExt;

        let repo = sample_repo();
        let file = repo.path().join("src/.veronaignore");
        fs::write(&file, "main.rs\n").expect("write");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).expect("permissions");
        let env = LocalEnvironment::new(repo.path()).expect("environment");
        let filter = PathVisibility::default();
        let read = |path: &'static str| refusal(&filter, &env, path, false, AgentAccess::Read);
        let refused = read("src/main.rs").await.expect("refused");
        if fs::read(&file).is_ok() {
            assert!(refused.contains("is excluded by"), "{refused}");
            return;
        }
        assert!(
            refused
                .contains("the ignore file `src/.veronaignore` cannot be read: Permission denied"),
            "{refused}"
        );
        assert!(read("src/gen/out.rs").await.is_some());
        assert_eq!(read("README.md").await, None);
    }

    /// Nobody can tell whether a directory that may not be searched has an
    /// ignore file, so a refusal does not say that it has one.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_directory_that_may_not_be_searched_might_have_an_ignore_file() {
        use std::os::unix::fs::PermissionsExt;

        let repo = sample_repo();
        let dir = repo.path().join("src");
        let set = |mode| fs::set_permissions(&dir, fs::Permissions::from_mode(mode));
        set(0o600).expect("permissions");
        let is_searchable = fs::metadata(dir.join("main.rs")).is_ok();
        let env = LocalEnvironment::new(repo.path()).expect("environment");
        let filter = PathVisibility::default();
        let refused = refusal(&filter, &env, "src/main.rs", false, AgentAccess::Read).await;
        // So that the workspace can be removed.
        set(0o700).expect("permissions");
        // A superuser can search it, and finds no such file.
        let expected = (!is_searchable).then(|| {
            let problem = "it might not exist, but there is no permission to look in its directory";
            unchecked("src/main.rs", "src/.veronaignore", problem, "read it")
        });
        assert_eq!(refused, expected);
    }

    /// The files above the workspace count, and the root's own does.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unreadable_ignore_file_at_or_above_the_root_refuses_everything() {
        for (problem, spoil) in SPOILED {
            for at in ["", "src"] {
                let repo = sample_repo();
                fs::remove_file(repo.path().join(".veronaignore")).expect("remove");
                spoil(&repo.path().join(at).join(".veronaignore"));
                let env = LocalEnvironment::new(repo.path().join("src")).expect("environment");
                let shown = if at.is_empty() {
                    let above = env.roots().primary().parent().expect("parent");
                    above.join(".veronaignore").display().to_string()
                } else {
                    ".veronaignore".to_owned()
                };
                let filter = PathVisibility::default();
                for path in ["main.rs", "gen/out.rs", "new"] {
                    assert_eq!(
                        refusal(&filter, &env, path, false, AgentAccess::Read).await,
                        Some(unchecked(path, &shown, problem, "read it"))
                    );
                }
                let root = env.roots().primary();
                assert!(filter.walk(&env, root, ".").await.is_err());
                assert!(
                    PathVisibility::everything()
                        .walk(&env, root, ".")
                        .await
                        .is_ok()
                );
            }
        }
    }

    /// A refusal names the unreadable file only when the directory it is in is
    /// one that the model may see.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_refusal_names_no_unreadable_file_in_a_hidden_directory() {
        use std::os::unix::fs::symlink;

        let repo = Workspace::new();
        repo.write(".veronaignore", "/vault/\n/door/\n");
        repo.mkdir("vault/deep");
        repo.write("vault/deep/key.txt", "x\n");
        repo.write("open/deep/key.txt", "x\n");
        for dir in ["vault", "vault/deep", "open/deep"] {
            fs::create_dir(repo.path().join(dir).join(".veronaignore")).expect("directory");
        }
        let link = |target: &str, name: &str| {
            symlink(target, repo.path().join(name)).expect("link");
        };
        link("vault/deep/key.txt", "alias");
        link("open/deep", "way");
        // The last name is in a directory with an unreadable file, and the
        // one before it is hidden.
        link("open", "door");
        link("door/deep/key.txt", "through");
        let env = LocalEnvironment::new(repo.path()).expect("environment");
        let filter = PathVisibility::default();
        let read = |path: &'static str| refusal(&filter, &env, path, false, AgentAccess::Read);
        for path in ["vault/deep/key.txt", "vault/new", "alias", "through"] {
            let text = read(path).await.expect("refused");
            assert!(!text.contains("cannot be read"), "{path}: {text}");
        }
        // Each name of a path needs the files on its own way, and the first
        // one is the one that the model wrote.
        for (path, file) in [
            ("open/deep/key.txt", "open/deep/.veronaignore"),
            ("way/key.txt", "way/.veronaignore"),
        ] {
            assert_eq!(
                read(path).await,
                Some(unchecked(path, file, "it is a directory", "read it"))
            );
        }

        // Files of another name can hide the directory, so an unreadable one
        // of those comes first when it is further up.
        let two = files(&[".veronaignore", ".other"]);
        fs::create_dir(repo.path().join(".other")).expect("directory");
        assert_eq!(
            refusal(&two, &env, "open/deep/key.txt", false, AgentAccess::Read).await,
            Some(unchecked(
                "open/deep/key.txt",
                ".other",
                "it is a directory",
                "read it"
            ))
        );
        fs::remove_dir(repo.path().join(".other")).expect("remove");
        repo.write(".other", "open/\n");
        let text = refusal(&two, &env, "open/deep/key.txt", false, AgentAccess::Read)
            .await
            .expect("refused");
        assert!(text.contains("is excluded by"), "{text}");
    }

    /// Only a file that is there and cannot be read is a problem.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_missing_or_linked_ignore_file_is_no_problem() {
        use std::os::unix::fs::symlink;

        let repo = Workspace::new();
        repo.write("rules", "\u{feff}*.pem\n# {a,b\n");
        repo.write("sub/key.pem", "x\n");
        repo.write("sub/open", "x\n");
        repo.write("other/key.pem", "x\n");
        symlink("../rules", repo.path().join("sub/.veronaignore")).expect("link");
        repo.write("gone/x", "x\n");
        repo.mkdir("gone/.veronaignore");
        let env = LocalEnvironment::new(repo.path()).expect("environment");
        let filter = PathVisibility::default();
        let long = "n".repeat(5000);
        for (path, hidden) in [
            ("sub/key.pem", true),
            ("sub/open", false),
            ("other/key.pem", false),
            // Below a file, and below what no directory can be called.
            ("rules/x", false),
            (long.as_str(), false),
            (&format!("{long}/x"), false),
            ("nul\0/x", false),
        ] {
            let found = exclusion(&filter, &env, path, false).await;
            assert_eq!(found.is_some(), hidden, "{path}: {found:?}");
        }

        // A file that goes away before the walk gets there hides nothing.
        let root = env.roots().primary();
        let walk = filter.walk(&env, root, ".").await.expect("may walk");
        fs::remove_dir(root.join("gone/.veronaignore")).expect("remove");
        assert!(!walk.hides(&root.join("gone/x"), false));
        // One that the walk has read already keeps its say.
        assert!(walk.hides(&root.join("sub/key.pem"), false));
        fs::remove_file(root.join("sub/.veronaignore")).expect("remove");
        assert!(walk.hides(&root.join("sub/key.pem"), false));
    }

    #[test]
    fn a_notice_counts_and_names_no_entry() {
        let root = Workspace::new();
        let walk = |filter| VisibleWalk {
            dir: PathBuf::new(),
            filter,
            roots: Roots::new(root.path()).expect("absolute"),
            ignores_case: false,
            names: Arc::default(),
            closed: Arc::default(),
            unreadable: Arc::default(),
            passed_over: Arc::default(),
            unread_rules: Arc::default(),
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
