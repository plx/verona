//! The glob tool: find files by path pattern without drowning the context.
//!
//! Owned by #82: Glob and list tools.
//!
//! [`GlobTool`] walks a directory with the shared ignore rules
//! ([`IgnoreOptions`] and [`PathVisibility`]) and matches each file's path,
//! relative to that directory, against a glob pattern compiled with `globset`.
//! It returns at most a capped number of paths, relative to the workspace
//! root, in a stated order:
//!
//! - [`GlobSort::Path`], the default, sorts by path component by component,
//!   the order a sorted directory walk visits files in. It is deterministic,
//!   so repeated calls give the same answer.
//! - [`GlobSort::Modified`] puts the most recently modified files first,
//!   breaking ties by path.
//!
//! When more files match than the cap allows, the result ends with a notice
//! that says how many matched and how to see the rest. When the walk left out
//! entries that the model may not see, another notice says how many, without
//! names.
//!
//! The helpers shared with the list tool ([`crate::list`]) live here too:
//! getting the environment from the call context, resolving the directory to
//! walk, running the walk off the async runtime, and reporting paths relative
//! to the workspace root.

use std::cmp::Reverse;
use std::fmt::Write as _;
use std::iter;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use globset::{GlobBuilder, GlobMatcher};
use ignore::Error;
use serde::{Deserialize, Deserializer, de};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use verona_exec::env::{EnvError, Environment, FileKind, ResolvedPath, Roots};
use verona_tools::context::ToolContext;
use verona_tools::meta::{FileAccess, ToolMeta};
use verona_tools::result::{ToolError, ToolResult};
use verona_tools::tool::Tool;
use verona_types::BuiltinTool;

use crate::ignore::IgnoreOptions;
use crate::visibility::{PathVisibility, VisibleWalk};

/// The order glob results are reported in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GlobSort {
    /// By path, component by component, as a sorted directory walk visits
    /// files.
    #[default]
    Path,
    /// Most recently modified first, ties broken by path.
    Modified,
}

impl GlobSort {
    /// The argument value that selects this order.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Path => "path",
            Self::Modified => "modified",
        }
    }

    /// How this order is described to the model.
    const fn description(self) -> &'static str {
        match self {
            Self::Path => "sorted by path",
            Self::Modified => "most recently modified first",
        }
    }
}

/// Settings for [`GlobTool`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GlobConfig {
    /// The ignore rules applied unless a call sets `include_ignored`.
    pub ignore: IgnoreOptions,
    /// Which paths the model may see, whatever a call sets.
    pub visibility: PathVisibility,
    /// How many paths a call returns when it does not set `limit`.
    pub default_limit: usize,
    /// The most paths a call returns. Larger requests are lowered to it.
    pub max_limit: usize,
    /// The most directory entries one call visits. A walk that reaches it
    /// stops, and the result says it may be incomplete.
    pub max_scanned: usize,
}

impl Default for GlobConfig {
    fn default() -> Self {
        Self {
            ignore: IgnoreOptions::default(),
            visibility: PathVisibility::default(),
            default_limit: 100,
            max_limit: 1000,
            max_scanned: 200_000,
        }
    }
}

/// Finds files whose paths match a glob pattern.
///
/// The call context must carry an `Arc<dyn Environment>` with host files
/// because the walk reads the local file system directly to
/// apply ignore rules as it goes.
#[derive(Clone, Debug)]
pub struct GlobTool {
    config: GlobConfig,
    limit: WalkLimit,
}

impl Default for GlobTool {
    fn default() -> Self {
        Self::with_config(GlobConfig::default())
    }
}

impl GlobTool {
    /// A glob tool with the default settings.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A glob tool with these settings.
    ///
    /// # Panics
    /// A host must supply a positive default and maximum result count.
    #[must_use]
    pub const fn with_config(config: GlobConfig) -> Self {
        let limit = WalkLimit::new(config.default_limit, config.max_limit);
        Self { config, limit }
    }

    /// The tool's settings.
    #[must_use]
    pub const fn config(&self) -> &GlobConfig {
        &self.config
    }
}

/// The arguments of one glob call.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GlobArgs {
    pattern: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default, deserialize_with = "WalkLimit::argument")]
    limit: Option<usize>,
    #[serde(default)]
    sort: GlobSort,
    #[serde(default)]
    include_ignored: bool,
}

const GLOB_DESCRIPTION: &str = "\
Finds files whose paths match a glob pattern, such as `**/*.rs` or `src/**/test_*.py`.

The pattern is matched against each file's path relative to `path` (default: the workspace root). \
`*` and `?` match within one path segment, `**` matches any number of directories, `{a,b}` matches \
either alternative, and `[abc]` matches one character from a set. So `*.rs` finds Rust files directly \
in `path`, and `**/*.rs` finds them at any depth.

Files excluded by .gitignore or .ignore files, and hidden files, are skipped unless \
`include_ignored` is true. Files that you may not see are always left out, and a notice \
says how many entries that was.

Returns matching file paths relative to the workspace root, sorted by path, or most recently \
modified first with `sort: \"modified\"`. At most `limit` paths are returned; when more match, the \
result says how many. Use the grep tool to search file contents and the list tool to explore \
directories.";

#[async_trait]
impl Tool for GlobTool {
    fn name(&self) -> &'static str {
        BuiltinTool::Glob.name()
    }

    fn description(&self) -> &'static str {
        GLOB_DESCRIPTION
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "The glob pattern, relative to `path`, such as `**/*.rs`.",
                },
                "path": {
                    "type": "string",
                    "description": "The directory to search, absolute or relative to the workspace root. Defaults to the workspace root.",
                },
                "limit": self.limit.schema("The most paths to return."),
                "sort": {
                    "type": "string",
                    "enum": ["path", "modified"],
                    "description": "`path` (the default) sorts by path; `modified` puts the most recently modified files first.",
                },
                "include_ignored": {
                    "type": "boolean",
                    "description": "Also search hidden files and files excluded by .gitignore or .ignore files. Defaults to false.",
                },
            },
            "required": ["pattern"],
            "additionalProperties": false,
        })
    }

    fn output_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "paths": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "The matching paths returned, relative to the workspace root, in the stated order.",
                },
                "total": {
                    "type": "integer",
                    "description": "How many files matched, including those not returned.",
                },
                "truncated": {
                    "type": "boolean",
                    "description": "Whether some matching paths were left out.",
                },
                "incomplete": incomplete_schema(),
                "excluded": excluded_schema(),
                "sort": {"type": "string", "enum": ["path", "modified"]},
            },
            "required": ["paths", "total", "truncated", "incomplete", "excluded", "sort"],
        }))
    }

    fn meta(&self) -> ToolMeta {
        ToolMeta::read_only().with_files(FileAccess::Walk)
    }

    fn missing_path_text(&self, given: &str, _displayed: &str) -> Option<String> {
        Some(missing(given))
    }

    #[expect(
        clippy::let_underscore_must_use,
        reason = "fmt::Write for String cannot fail"
    )]
    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        let args: GlobArgs = parse_args(args)?;
        let pattern = normalize_pattern(&args.pattern)?;
        let matcher = GlobBuilder::new(&pattern)
            .literal_separator(true)
            .backslash_escape(true)
            .empty_alternates(true)
            .build()
            .map_err(|err| {
                ToolError::invalid_arguments(format!("`pattern` is not a valid glob: {err}"))
            })?
            .compile_matcher();
        let limit = self.limit.resolve("limit", args.limit)?;

        let env = environment(ctx)?;
        let path_arg = args.path.as_deref().unwrap_or(".");
        let dir = resolve_dir(env.as_ref(), path_arg).await?;
        let ignore = walk_options(&self.config.ignore, args.include_ignored);
        let filter = &self.config.visibility;
        let visible = unless_cancelled(ctx, filter.walk(env.as_ref(), &dir, path_arg)).await?;
        ctx.check_cancelled()?;

        let scan = GlobScan {
            read_filter: ctx.read_filter(),
            visible: visible.clone(),
            matcher,
            ignore,
            max_depth: pattern_depth(&pattern),
            sort: args.sort,
            limit,
            max_scanned: self.config.max_scanned,
        };
        let cancel = ctx.cancellation().clone();
        let found = unless_cancelled(ctx, run_blocking(move || scan.run(&cancel))).await?;

        let paths: Vec<String> = found
            .paths
            .iter()
            .map(|path| env.roots().display(path))
            .collect();
        let shown_dir = env.roots().display(&dir);
        let truncated = found.total > paths.len();

        let mut text = String::new();
        if paths.is_empty() {
            let _ = write!(text, "No files match `{pattern}` in `{shown_dir}`.");
            if !args.include_ignored {
                text.push_str(
                    " Hidden and ignored files were skipped; set `include_ignored` to search them too.",
                );
            }
        } else {
            text.push_str(&paths.join("\n"));
        }
        if truncated {
            let _ = write!(
                text,
                "\n\n[Showing {} of {} matching files, {}. Narrow the pattern or the path to see the rest.]",
                paths.len(),
                found.total,
                args.sort.description(),
            );
        }
        if found.incomplete {
            let _ = write!(
                text,
                "\n\n[Stopped after visiting {} entries, so other files may match. Narrow the pattern or the path.]",
                self.config.max_scanned,
            );
        }
        if let Some(notice) = visible.notice(found.excluded) {
            let _ = write!(text, "\n\n[{notice}]");
        }
        let unreadable = visible.unreadable_notice();
        for notice in visible.unread_rules_notice().iter().chain(&unreadable) {
            let _ = write!(text, "\n\n[{notice}]");
        }
        if let Some(notice) =
            walk_errors_notice(env.roots(), found.errors, found.first_error.as_ref())
        {
            let _ = write!(text, "\n\n{notice}");
        }

        Ok(ToolResult::text(text).with_structured(json!({
            "paths": paths,
            "total": found.total,
            "truncated": truncated,
            "incomplete": found.incomplete || unreadable.is_some(),
            "excluded": found.excluded,
            "sort": args.sort.as_str(),
        })))
    }
}

/// Removes a leading `./` from a pattern and refuses patterns that cannot
/// match a path below the search directory.
fn normalize_pattern(pattern: &str) -> Result<String, ToolError> {
    let mut pattern = pattern.trim();
    while let Some(rest) = pattern.strip_prefix("./") {
        pattern = rest;
    }
    if pattern.is_empty() {
        return Err(ToolError::invalid_arguments("`pattern` must not be empty"));
    }
    if pattern.starts_with('/') || Path::new(pattern).is_absolute() {
        return Err(ToolError::invalid_arguments(
            "`pattern` must be relative to `path`; put the directory to search in `path`",
        ));
    }
    if pattern.split('/').any(|segment| segment == "..") {
        return Err(ToolError::invalid_arguments(
            "`pattern` must not contain `..`; put the directory to search in `path`",
        ));
    }
    Ok(pattern.to_owned())
}

/// The deepest a walk must go to find every match of `pattern`, or `None`
/// when `**` lets it match at any depth.
///
/// Without `**`, every path segment of a match comes from a segment of the
/// pattern, so a match is at most as deep as the pattern has segments.
/// Counting every `/`, including those inside `{a,b}` alternatives, gives an
/// upper bound.
fn pattern_depth(pattern: &str) -> Option<usize> {
    if pattern.contains("**") {
        None
    } else {
        Some(pattern.matches('/').count() + 1)
    }
}

/// One glob walk, ready to run on a blocking thread.
struct GlobScan {
    read_filter: Option<Arc<dyn verona_tools::context::ReadPathFilter>>,
    visible: VisibleWalk,
    matcher: GlobMatcher,
    ignore: IgnoreOptions,
    max_depth: Option<usize>,
    sort: GlobSort,
    limit: usize,
    max_scanned: usize,
}

/// What a glob walk found.
#[derive(Debug, Default)]
struct GlobFound {
    /// The paths kept, in the requested order, at most the limit.
    paths: Vec<PathBuf>,
    /// How many files matched.
    total: usize,
    /// Whether the walk stopped at the scan limit.
    incomplete: bool,
    /// How many entries the walk left out because the model may not see them,
    /// whether or not they match.
    excluded: usize,
    /// How many errors the walk met.
    errors: usize,
    /// The first of them.
    first_error: Option<Error>,
}

impl GlobScan {
    fn run(self, cancel: &CancellationToken) -> Result<GlobFound, ToolError> {
        let walk = self
            .ignore
            .filtered_walk(&self.visible, self.read_filter, |builder| {
                builder
                    .follow_links(false)
                    .max_depth(self.max_depth)
                    .sort_by_file_name(Ord::cmp);
            })?;

        let mut found = GlobFound::default();
        // Matches with their modification times, for `GlobSort::Modified`.
        let mut by_time: Vec<(Option<SystemTime>, PathBuf)> = Vec::new();
        let mut scanned = 0_usize;
        for entry in walk {
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    found.errors += 1;
                    found.first_error.get_or_insert(err);
                    continue;
                }
            };
            if entry.depth() == 0 {
                found.excluded += self.visible.hidden_in(&entry, self.max_depth);
                continue;
            }
            scanned += 1;
            if scanned > self.max_scanned {
                found.incomplete = true;
                break;
            }
            if entry.file_type().is_none_or(|kind| kind.is_dir()) {
                found.excluded += self.visible.hidden_in(&entry, self.max_depth);
                continue;
            }
            let Ok(relative) = entry.path().strip_prefix(self.visible.dir()) else {
                continue;
            };
            if !self.matcher.is_match(slash_path(relative)) {
                continue;
            }
            found.total += 1;
            match self.sort {
                GlobSort::Path => {
                    if found.paths.len() < self.limit {
                        found.paths.push(entry.into_path());
                    }
                }
                GlobSort::Modified => {
                    // absent-ok: a file without a known time sorts as the
                    // oldest.
                    let modified = entry.metadata().ok().and_then(|meta| meta.modified().ok());
                    by_time.push((modified, entry.into_path()));
                    if by_time.len() >= self.limit.saturating_mul(2).max(64) {
                        keep_newest(&mut by_time, self.limit);
                    }
                }
            }
        }
        if self.sort == GlobSort::Modified {
            keep_newest(&mut by_time, self.limit);
            found.paths = by_time.into_iter().map(|(_, path)| path).collect();
        }
        Ok(found)
    }
}

/// Sorts newest first, ties by path, and keeps the first `limit`. A missing
/// time sorts as the oldest.
fn keep_newest(entries: &mut Vec<(Option<SystemTime>, PathBuf)>, limit: usize) {
    entries.sort_by(|(a_time, a_path), (b_time, b_path)| {
        Reverse(a_time)
            .cmp(&Reverse(b_time))
            .then_with(|| a_path.cmp(b_path))
    });
    entries.truncate(limit);
}

// Helpers shared with the list tool.

/// Parses a call's arguments into `T`, explaining a mismatch to the model.
pub(crate) fn parse_args<T: for<'de> Deserialize<'de>>(args: Value) -> Result<T, ToolError> {
    serde_json::from_value(args).map_err(|err| ToolError::invalid_arguments(err.to_string()))
}

/// A host ceiling bounds the walk. The schema accepts any positive count
/// that fits the argument type, even when the walk will stop earlier (#1016).
#[derive(Clone, Copy, Debug)]
pub(crate) struct WalkLimit {
    default: usize,
    cap: usize,
}

impl WalkLimit {
    pub(crate) const fn new(default: usize, cap: usize) -> Self {
        assert!(
            default > 0 && cap > 0,
            "walk defaults and ceilings must be positive"
        );
        Self {
            default: if default < cap { default } else { cap },
            cap,
        }
    }

    pub(crate) fn schema(self, purpose: &str) -> Value {
        json!({
            "type": "integer",
            "minimum": 1,
            "maximum": usize::MAX,
            "description": format!("{purpose} Defaults to {}. Requests above {} are clamped to that limit.", self.default, self.cap),
        })
    }

    /// JSON Schema treats `1.0` as an integer. Preserve the full unsigned
    /// range without rounding integer inputs through a floating-point value.
    /// Only omission uses the default, so an explicit null fails here.
    pub(crate) fn argument<'de, D: Deserializer<'de>>(de: D) -> Result<Option<usize>, D::Error> {
        let number = serde_json::Number::deserialize(de)?;
        let value = number.as_u64().or_else(|| {
            let n = number.as_f64()?;
            if !(0.0..2.0_f64.powi(64)).contains(&n) || n.fract() != 0.0 {
                return None;
            }
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "the range and fraction checks prove an exact integer in [0, 2^64)"
            )]
            let count = n as u64;
            Some(count)
        });
        value
            .and_then(|n| usize::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| de::Error::custom("expected an integer in the supported range"))
    }

    pub(crate) fn resolve(self, field: &str, requested: Option<usize>) -> Result<usize, ToolError> {
        match requested {
            None => Ok(self.default),
            Some(0) => Err(ToolError::invalid_arguments(format!(
                "`{field}` must be at least 1"
            ))),
            Some(count) => Ok(count.min(self.cap)),
        }
    }
}

/// The workspace must support direct host file walks.
pub(crate) fn environment(ctx: &ToolContext) -> Result<Arc<dyn Environment>, ToolError> {
    let env = ctx.environment_as::<Arc<dyn Environment>>()?;
    if !env.has_host_files() {
        return Err(ToolError::failed(format!(
            "This tool walks the local file system, and the current environment is {}.",
            env.kind()
        )));
    }
    Ok(Arc::clone(env))
}

/// What `glob`, `list` and `grep` say about a path with nothing there.
pub(crate) fn missing(shown: &str) -> String {
    format!("`{shown}` does not exist.")
}

/// Resolves the directory a call walks, checking that it is within the
/// environment's roots and is a directory.
pub(crate) async fn resolve_dir(
    env: &dyn Environment,
    path: &str,
) -> Result<ResolvedPath, ToolError> {
    let fail = |err: EnvError| match err {
        EnvError::OutsideRoots { .. } | EnvError::EscapesRoots { .. } => {
            ToolError::permission_denied(format!(
                "`{path}` is outside the workspace ({}).",
                err.describe(env.roots())
            ))
        }
        EnvError::NotFound { .. } => ToolError::failed(missing(path)),
        EnvError::InvalidPath { reason, .. } => {
            ToolError::invalid_arguments(format!("`path` is invalid: {reason}"))
        }
        other @ (EnvError::IsADirectory { .. }
        | EnvError::NotADirectory { .. }
        | EnvError::PermissionDenied { .. }
        | EnvError::Unsupported { .. }
        | EnvError::Io { .. }
        | EnvError::Backend(_)
        | EnvError::Process(_)) => ToolError::failed(format!(
            "Cannot open `{path}`: {}.",
            other.describe(env.roots())
        )),
    };
    let resolved = env.resolve(Path::new(path)).map_err(fail)?;
    let metadata = env.metadata(&resolved).await.map_err(fail)?;
    if metadata.kind == FileKind::Dir {
        Ok(resolved)
    } else {
        Err(ToolError::failed(format!(
            "`{path}` is a file, not a directory."
        )))
    }
}

/// The output schema of a listing's `excluded` count.
pub(crate) fn excluded_schema() -> Value {
    json!({
        "type": "integer",
        "description": "How many entries of the directories visited were left out because you may not see them, whatever the call searched for. A directory counts as one.",
    })
}

pub(crate) fn incomplete_schema() -> Value {
    json!({
        "type": "boolean",
        "description": "Whether the walk stopped early, or left out a directory whose ignore file cannot be read, so `total` and `excluded` are lower bounds.",
    })
}

/// The search rules for one call: the configured ones, or with
/// `include_ignored`, only the version-control filter.
pub(crate) fn walk_options(base: &IgnoreOptions, include_ignored: bool) -> IgnoreOptions {
    if include_ignored {
        IgnoreOptions {
            git_ignore: false,
            git_global: false,
            dot_ignore: false,
            skip_hidden: false,
            ..base.clone()
        }
    } else {
        base.clone()
    }
}

/// Waits for `step`, or until the call is cancelled. A step that waits for the
/// file system cannot look at the token. Its blocking thread is then left
/// behind and stops once it can, so `step` must change nothing.
pub(crate) async fn unless_cancelled<T>(
    ctx: &ToolContext,
    step: impl Future<Output = Result<T, ToolError>>,
) -> Result<T, ToolError> {
    let ended = ctx.cancellation().run_until_cancelled(step).await;
    ended.unwrap_or(Err(ToolError::Cancelled))
}

/// Runs a walk on a blocking thread, so it does not stall the runtime.
pub(crate) async fn run_blocking<T, F>(walk: F) -> Result<T, ToolError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, ToolError> + Send + 'static,
{
    tokio::task::spawn_blocking(walk)
        .await
        .map_err(|err| ToolError::failed(format!("The directory walk failed: {err}")))?
}

/// A relative path joined with `/`, whatever the platform's separator.
pub(crate) fn slash_path(relative: &Path) -> String {
    let mut out = String::new();
    for component in relative.components() {
        if let Component::Normal(name) = component {
            if !out.is_empty() {
                out.push('/');
            }
            out.push_str(&name.to_string_lossy());
        }
    }
    out
}

/// An error met during a walk: the entry's display path and what went wrong.
/// The `ignore` crate's own text has the absolute path, twice.
pub(crate) fn walk_error(roots: &Roots, error: &Error) -> String {
    match error {
        Error::WithPath { path, err } => {
            format!("{}: {}", roots.display(path), walk_error(roots, err))
        }
        Error::WithDepth { err, .. } => walk_error(roots, err),
        Error::Io(error) => {
            // This wraps an error that names the path again. The system's own
            // error is the last cause.
            let error: &dyn std::error::Error = error;
            let causes = iter::successors(Some(error), |error| error.source());
            causes.last().unwrap_or(error).to_string()
        }
        // No walk gives these: none follows a link into a loop, and what is
        // wrong in an ignore file stays with the entry.
        Error::Loop { .. }
        | Error::Partial(_)
        | Error::WithLineNumber { .. }
        | Error::Glob { .. }
        | Error::UnrecognizedFileType(_)
        | Error::InvalidDefinition => error.to_string(),
    }
}

/// A notice about errors met during a walk, or `None` when there were none.
pub(crate) fn walk_errors_notice(
    roots: &Roots,
    errors: usize,
    first: Option<&Error>,
) -> Option<String> {
    let first = walk_error(roots, first?);
    let what = if errors == 1 {
        "1 problem".to_owned()
    } else {
        format!("{errors} problems")
    };
    Some(format!(
        "[Met {what} while walking, such as unreadable directories or invalid ignore rules. First: {first}]"
    ))
}

#[cfg(test)]
pub(crate) mod tests {
    use std::fs;
    use std::time::Duration;

    use verona_exec::local::LocalEnvironment;
    use verona_tools::context::{EnvironmentHandle, test_operation_id};

    use super::*;
    #[cfg(unix)]
    use crate::visibility::tests::SPOILED;

    /// A temporary workspace, removed on drop.
    pub(crate) struct Workspace(tempfile::TempDir);

    impl Workspace {
        pub(crate) fn new() -> Self {
            Self(tempfile::tempdir().expect("create temp dir"))
        }

        pub(crate) fn path(&self) -> &Path {
            self.0.path()
        }

        pub(crate) fn write(&self, relative: &str, contents: &str) {
            let path = self.path().join(relative);
            fs::create_dir_all(path.parent().expect("has parent")).expect("create parent");
            fs::write(path, contents).expect("write file");
        }

        pub(crate) fn mkdir(&self, relative: &str) {
            fs::create_dir_all(self.path().join(relative)).expect("create dir");
        }
    }

    /// The end of a listing whose walk met one hidden entry.
    pub(crate) const ONE_LEFT_OUT: &str = "[Left out 1 entry that a .veronaignore file excludes.]";

    /// The end of a listing whose walk came to one unreadable ignore file.
    #[cfg(unix)]
    pub(crate) fn one_unread(file: &str, problem: &str) -> String {
        format!(
            "[Left out everything in 1 directory, because its ignore file cannot be read. \
             `{file}`: {problem}. Ask the user to fix or remove it.]"
        )
    }

    /// Ignore options that do not depend on the machine's Git configuration.
    pub(crate) fn hermetic() -> IgnoreOptions {
        IgnoreOptions {
            git_global: false,
            ..IgnoreOptions::default()
        }
    }

    /// A context whose environment is rooted at `root`.
    pub(crate) fn context(root: &Path) -> ToolContext {
        let env: Arc<dyn Environment> =
            Arc::new(LocalEnvironment::new(root).expect("local environment"));
        ToolContext::new(test_operation_id(1)).with_environment(EnvironmentHandle::new(env))
    }

    /// A repository with ignored, hidden, agent-ignored and nested files.
    fn sample_repo() -> Workspace {
        let dir = Workspace::new();
        dir.mkdir(".git");
        dir.write(".gitignore", "target/\n*.log\n");
        dir.write(".veronaignore", "secrets/\n");
        dir.write(".hidden.rs", "\n");
        dir.write("build.rs", "\n");
        dir.write("debug.log", "\n");
        dir.write("README.md", "\n");
        dir.write("src/lib.rs", "\n");
        dir.write("src/main.rs", "\n");
        dir.write("src/a/deep.rs", "\n");
        dir.write("src/a-b.rs", "\n");
        dir.write("src/notes.txt", "\n");
        dir.write("target/debug/out.rs", "\n");
        dir.write("secrets/key.rs", "\n");
        dir.write(".github/workflows/ci.yml", "\n");
        dir
    }

    fn tool() -> GlobTool {
        GlobTool::with_config(GlobConfig {
            ignore: hermetic(),
            ..GlobConfig::default()
        })
    }

    async fn glob(root: &Path, args: Value) -> ToolResult {
        match tool().call(&context(root), args).await {
            Ok(result) => result,
            Err(err) => err.into_result(),
        }
    }

    fn paths(result: &ToolResult) -> Vec<String> {
        let structured = result.structured.as_ref().expect("structured result");
        serde_json::from_value(structured["paths"].clone()).expect("paths")
    }

    #[tokio::test]
    async fn recursive_pattern_respects_ignore_rules_and_sorts_by_path() {
        let repo = sample_repo();
        let result = glob(repo.path(), json!({"pattern": "**/*.rs"})).await;
        assert!(!result.is_error, "{}", result.joined_text());
        // `src/a/deep.rs` comes before `src/a-b.rs`: paths sort component
        // by component, not as plain strings.
        let expected = [
            "build.rs",
            "src/a/deep.rs",
            "src/a-b.rs",
            "src/lib.rs",
            "src/main.rs",
        ];
        assert_eq!(paths(&result), expected);
        assert_eq!(
            result.joined_text(),
            format!("{}\n\n{ONE_LEFT_OUT}", expected.join("\n"))
        );
        let structured = result.structured.expect("structured");
        assert_eq!(structured["total"], 5);
        assert_eq!(structured["excluded"], 1);
        assert_eq!(structured["truncated"], false);
        assert_eq!(structured["sort"], "path");
    }

    #[tokio::test]
    async fn star_stays_within_one_segment() {
        let repo = sample_repo();
        let result = glob(repo.path(), json!({"pattern": "*.rs"})).await;
        assert_eq!(paths(&result), ["build.rs"]);
        let result = glob(repo.path(), json!({"pattern": "src/*.rs"})).await;
        assert_eq!(paths(&result), ["src/a-b.rs", "src/lib.rs", "src/main.rs"]);
        let result = glob(repo.path(), json!({"pattern": "./src/{lib,main}.rs"})).await;
        assert_eq!(paths(&result), ["src/lib.rs", "src/main.rs"]);
    }

    #[tokio::test]
    async fn include_ignored_shows_hidden_and_gitignored_but_not_agent_ignored() {
        let repo = sample_repo();
        let result = glob(
            repo.path(),
            json!({"pattern": "**/*.rs", "include_ignored": true}),
        )
        .await;
        assert_eq!(
            paths(&result),
            [
                ".hidden.rs",
                "build.rs",
                "src/a/deep.rs",
                "src/a-b.rs",
                "src/lib.rs",
                "src/main.rs",
                "target/debug/out.rs",
            ]
        );
        let result = glob(
            repo.path(),
            json!({"pattern": ".github/**", "include_ignored": true}),
        )
        .await;
        assert_eq!(paths(&result), [".github/workflows/ci.yml"]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_link_to_an_agent_ignored_directory_is_not_walked() {
        let repo = sample_repo();
        std::os::unix::fs::symlink("secrets", repo.path().join("door")).expect("link");
        for path in ["secrets", "door"] {
            let result = glob(repo.path(), json!({"pattern": "**", "path": path})).await;
            assert!(
                result.joined_text().starts_with("Permission denied:"),
                "{path}: {}",
                result.joined_text()
            );
        }
    }

    /// One unreadable ignore file does not fail a walk that starts above it.
    /// The walk leaves out what is in that directory, and says so.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unreadable_ignore_file_below_the_start_leaves_out_its_directory() {
        for (problem, spoil) in SPOILED {
            let repo = sample_repo();
            spoil(&repo.path().join("src/a/.veronaignore"));
            let notice = one_unread("src/a/.veronaignore", problem);
            let result = glob(repo.path(), json!({"pattern": "src/**/*.rs"})).await;
            assert_eq!(
                result.joined_text(),
                format!("src/a-b.rs\nsrc/lib.rs\nsrc/main.rs\n\n{ONE_LEFT_OUT}\n\n{notice}")
            );
            let structured = result.structured.expect("structured result");
            assert_eq!(structured["incomplete"], true);
            assert_eq!(structured["excluded"], 1);

            // A walk that does not go into the directory does not need it.
            let result = glob(repo.path(), json!({"pattern": "src/*.rs"})).await;
            assert_eq!(
                result.joined_text(),
                format!("src/a-b.rs\nsrc/lib.rs\nsrc/main.rs\n\n{ONE_LEFT_OUT}")
            );
            assert_eq!(
                result.structured.expect("structured result")["incomplete"],
                false
            );

            // A walk that starts there does.
            let result = glob(repo.path(), json!({"pattern": "*", "path": "src/a"})).await;
            let text = result.joined_text();
            assert!(result.is_error, "{text}");
            assert!(
                text.starts_with(&format!(
                    "Permission denied: `src/a` cannot be checked, because the ignore file \
                     `src/a/.veronaignore` cannot be read: {problem}."
                )),
                "{text}"
            );
        }
    }

    /// The count is of what the walk left out, not of what matched, so a
    /// pattern cannot be used to guess the name of a hidden file.
    #[tokio::test]
    async fn the_count_of_hidden_entries_says_nothing_about_their_names() {
        let repo = sample_repo();
        repo.write(".veronaignore", "secrets/\n*.pem\n.env\n");
        repo.write("server.pem", "x");
        repo.write(".env", "x");
        repo.write("src/a/deep.pem", "x");
        repo.write("target/client.pem", "x");
        for (pattern, excluded) in [
            // Only the root is walked.
            ("*.pem", 3),
            ("server*", 3),
            ("zzz*", 3),
            ("**/deep.pem", 4),
            ("**/zzz.pem", 4),
        ] {
            let result = glob(repo.path(), json!({"pattern": pattern})).await;
            assert_eq!(paths(&result), Vec::<String>::new(), "{pattern}");
            let text = result.joined_text();
            assert!(
                text.ends_with(&format!(
                    "\n\n[Left out {excluded} entries that a .veronaignore file excludes.]"
                )),
                "{pattern}: {text}"
            );
            for name in ["secrets", ".env", "client"] {
                assert!(!text.contains(name), "{pattern}: {text}");
            }
            let structured = result.structured.expect("structured");
            assert_eq!(structured["excluded"], excluded, "{pattern}");
            assert_eq!(structured["total"], 0, "{pattern}");
        }
        // The walk goes into one more directory.
        let args = json!({"pattern": "**/*.pem", "include_ignored": true});
        let result = glob(repo.path(), args).await;
        assert_eq!(result.structured.expect("structured")["excluded"], 5);

        // Nothing is left out when nothing is hidden.
        let open = GlobTool::with_config(GlobConfig {
            ignore: hermetic(),
            visibility: PathVisibility::everything(),
            ..GlobConfig::default()
        });
        let result = open
            .call(&context(repo.path()), json!({"pattern": "*.pem"}))
            .await
            .expect("runs");
        assert_eq!(result.joined_text(), "server.pem");
        assert_eq!(result.structured.expect("structured")["excluded"], 0);
    }

    /// The walk reads an ignore file with the `ignore` crate, too, which cannot
    /// use each line (#1475). The listing says nothing about that.
    #[tokio::test]
    async fn a_listing_leaves_out_names_with_braces_and_quotes_no_pattern() {
        let repo = Workspace::new();
        repo.write(".veronaignore", "hidden{\nsecret{1}.txt\n!shown.log\n");
        repo.write(".ignore", "*.log\n");
        for name in ["hidden{", "secret{1}.txt", "secret1.txt", "shown.log", "x"] {
            repo.write(name, "x\n");
        }
        let result = glob(repo.path(), json!({"pattern": "*"})).await;
        assert_eq!(paths(&result), ["shown.log", "x"]);
        assert_eq!(
            result.joined_text(),
            "shown.log\nx\n\n[Left out 3 entries that a .veronaignore file excludes.]"
        );
    }

    #[tokio::test]
    async fn path_scopes_the_search_and_results_stay_workspace_relative() {
        let repo = sample_repo();
        let result = glob(repo.path(), json!({"pattern": "*.rs", "path": "src"})).await;
        assert_eq!(paths(&result), ["src/a-b.rs", "src/lib.rs", "src/main.rs"]);
        let absolute = repo.path().join("src/a");
        let result = glob(
            repo.path(),
            json!({"pattern": "**", "path": absolute.to_str().expect("utf-8")}),
        )
        .await;
        assert_eq!(paths(&result), ["src/a/deep.rs"]);
    }

    #[tokio::test]
    async fn results_are_capped_with_a_notice() {
        let repo = sample_repo();
        let result = glob(repo.path(), json!({"pattern": "**/*.rs", "limit": 2})).await;
        assert!(!result.is_error);
        assert_eq!(paths(&result), ["build.rs", "src/a/deep.rs"]);
        let text = result.joined_text();
        assert!(
            text.ends_with(&format!(
                "[Showing 2 of 5 matching files, sorted by path. Narrow the pattern or the path to see the rest.]\n\n{ONE_LEFT_OUT}"
            )),
            "{text}"
        );
        let structured = result.structured.expect("structured");
        assert_eq!(structured["total"], 5);
        assert_eq!(structured["truncated"], true);

        // A limit above the maximum is lowered to it.
        let small = GlobTool::with_config(GlobConfig {
            ignore: hermetic(),
            max_limit: 1,
            ..GlobConfig::default()
        });
        let result = small
            .call(
                &context(repo.path()),
                json!({"pattern": "**/*.rs", "limit": 50}),
            )
            .await
            .expect("runs");
        assert_eq!(paths(&result), ["build.rs"]);
    }

    #[tokio::test]
    async fn scan_limit_stops_the_walk_with_a_notice() {
        let repo = sample_repo();
        let tool = GlobTool::with_config(GlobConfig {
            ignore: hermetic(),
            max_scanned: 3,
            ..GlobConfig::default()
        });
        let result = tool
            .call(&context(repo.path()), json!({"pattern": "**"}))
            .await
            .expect("runs");
        let structured = result.structured.as_ref().expect("structured");
        assert_eq!(structured["incomplete"], true);
        assert!(
            result
                .joined_text()
                .contains("[Stopped after visiting 3 entries"),
            "{}",
            result.joined_text()
        );
    }

    #[tokio::test]
    async fn modified_sort_puts_newest_first() {
        let dir = Workspace::new();
        // Only the files' relative order matters, so a fixed past time,
        // 2026-01-01T00:00:00Z, serves as the base.
        let base = SystemTime::UNIX_EPOCH + Duration::from_hours(490_896);
        for (index, name) in ["b.txt", "a.txt", "c.txt", "d.txt"].iter().enumerate() {
            dir.write(name, "x");
            let file = fs::File::options()
                .write(true)
                .open(dir.path().join(name))
                .expect("open");
            let offset = [30, 10, 20, 20][index];
            file.set_modified(base + Duration::from_secs(offset))
                .expect("set mtime");
        }
        let result = glob(dir.path(), json!({"pattern": "*.txt", "sort": "modified"})).await;
        // c and d share a time, so the path breaks the tie.
        assert_eq!(paths(&result), ["b.txt", "c.txt", "d.txt", "a.txt"]);
        let result = glob(
            dir.path(),
            json!({"pattern": "*.txt", "sort": "modified", "limit": 2}),
        )
        .await;
        assert_eq!(paths(&result), ["b.txt", "c.txt"]);
        assert!(
            result
                .joined_text()
                .contains("[Showing 2 of 4 matching files, most recently modified first.")
        );
    }

    #[tokio::test]
    async fn no_matches_explains_what_was_skipped() {
        let repo = sample_repo();
        let result = glob(repo.path(), json!({"pattern": "**/*.log"})).await;
        assert!(!result.is_error);
        assert_eq!(paths(&result), Vec::<String>::new());
        assert_eq!(
            result.joined_text(),
            format!(
                "No files match `**/*.log` in `.`. Hidden and ignored files were skipped; set `include_ignored` to search them too.\n\n{ONE_LEFT_OUT}"
            )
        );
    }

    #[tokio::test]
    async fn bad_arguments_and_paths_are_errors() {
        let repo = sample_repo();
        let cases = [
            (json!({}), "Invalid arguments: missing field `pattern`"),
            (
                json!({"pattern": ""}),
                "Invalid arguments: `pattern` must not be empty",
            ),
            (
                json!({"pattern": "a/{b"}),
                "Invalid arguments: `pattern` is not a valid glob",
            ),
            (
                json!({"pattern": "/etc/*"}),
                "Invalid arguments: `pattern` must be relative",
            ),
            (
                json!({"pattern": "../*"}),
                "Invalid arguments: `pattern` must not contain `..`",
            ),
            (
                json!({"pattern": "*", "limit": 0}),
                "Invalid arguments: `limit` must be at least 1",
            ),
            (
                json!({"pattern": "*", "bogus": 1}),
                "Invalid arguments: unknown field `bogus`",
            ),
            (
                json!({"pattern": "*", "path": "missing"}),
                "`missing` does not exist.",
            ),
            (
                json!({"pattern": "*", "path": "README.md"}),
                "`README.md` is a file, not a directory.",
            ),
            (
                json!({"pattern": "*", "path": "./README.md/x"}),
                "Cannot open `./README.md/x`: `README.md/x` is not a directory.",
            ),
            (
                json!({"pattern": "*", "path": "/"}),
                "Permission denied: `/` is outside the workspace",
            ),
        ];
        for (args, expected) in cases {
            let result = glob(repo.path(), args.clone()).await;
            assert!(result.is_error, "{args}");
            assert!(
                result.joined_text().starts_with(expected),
                "{args}: {}",
                result.joined_text()
            );
        }
    }

    /// The error has the shape that a directory gives which cannot be opened,
    /// for a user of any rights.
    #[test]
    fn a_walk_error_has_the_display_path_once() {
        let repo = sample_repo();
        let env = LocalEnvironment::new(repo.path()).expect("environment");
        let gone = env.roots().primary().join("src/gone");
        let error = ignore::WalkBuilder::new(&gone)
            .build()
            .find_map(Result::err)
            .expect("nothing to walk");
        let cause = fs::metadata(&gone).expect_err("nothing there");
        assert_eq!(
            walk_error(env.roots(), &error),
            format!("src/gone: {cause}")
        );
    }

    /// Each walking tool names a directory that it cannot list, but not one
    /// that is hidden. A superuser can list them all, and then none is named.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unlistable_directory_is_named_by_its_display_path() {
        use crate::grep::{GrepConfig, GrepTool};
        use crate::list::{ListConfig, ListTool};
        use std::os::unix::fs::PermissionsExt as _;

        let repo = sample_repo();
        repo.mkdir("src/locked");
        repo.mkdir("secrets");
        let set = |mode| {
            for dir in ["src/locked", "secrets"] {
                let dir = repo.path().join(dir);
                fs::set_permissions(dir, fs::Permissions::from_mode(mode)).expect("permissions");
            }
        };
        // The walk may look for an ignore file in it, but not list it.
        set(0o100);
        let is_listable = fs::read_dir(repo.path().join("src/locked")).is_ok();
        let list = ListTool::with_config(ListConfig {
            ignore: hermetic(),
            ..ListConfig::default()
        });
        let grep = GrepTool::with_config(GrepConfig {
            ignore: hermetic(),
            ..GrepConfig::default()
        });
        let met = "Met 1 problem while walking, such as unreadable directories or invalid \
                   ignore rules. First";
        let calls: [(&dyn Tool, _, _); 3] = [
            (&tool(), json!({"pattern": "**"}), met),
            (&list, json!({"depth": 3}), met),
            (
                &grep,
                json!({"pattern": "x"}),
                "Could not search 1 file. First error",
            ),
        ];
        let mut results = Vec::new();
        for (tool, args, notice) in calls {
            let result = tool.call(&context(repo.path()), args).await;
            results.push((tool.name(), result, notice));
        }
        // So that the workspace can be removed.
        set(0o700);
        for (name, result, notice) in results {
            let text = result.expect("walks").joined_text();
            let expected = format!("[{notice}: src/locked: Permission denied (os error 13)]");
            let start = format!("[{notice}: ");
            let met_error = text.lines().find(|line| line.starts_with(&start));
            assert_eq!(
                met_error,
                (!is_listable).then_some(expected.as_str()),
                "{name}: {text}"
            );
        }
    }

    /// A link out of the workspace is named as the model sees it, and where it
    /// leads by the full path.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_directory_link_out_of_the_workspace_is_refused_by_its_display_path() {
        let repo = sample_repo();
        let outside = Workspace::new();
        std::os::unix::fs::symlink(outside.path(), repo.path().join("src/out")).expect("link");
        let result = glob(repo.path(), json!({"pattern": "*", "path": "src/out"})).await;
        let target = outside.path().canonicalize().expect("canonical");
        assert_eq!(
            result.joined_text(),
            format!(
                "Permission denied: `src/out` is outside the workspace (`src/out` leads to \
                 `{}`, outside the environment's roots).",
                target.display()
            )
        );
    }

    #[tokio::test]
    async fn needs_an_environment_and_honors_cancellation() {
        let result = tool()
            .call(
                &ToolContext::new(test_operation_id(1)),
                json!({"pattern": "*"}),
            )
            .await;
        assert!(matches!(result, Err(ToolError::Failed { .. })));

        let repo = sample_repo();
        let ctx = context(repo.path());
        ctx.cancellation().cancel();
        let result = tool().call(&ctx, json!({"pattern": "**"})).await;
        assert_eq!(result, Err(ToolError::Cancelled));
    }

    #[test]
    fn pattern_depth_bounds_the_walk() {
        assert_eq!(pattern_depth("*.rs"), Some(1));
        assert_eq!(pattern_depth("src/*.rs"), Some(2));
        assert_eq!(pattern_depth("{a,b/c}/*.rs"), Some(3));
        assert_eq!(pattern_depth("src/**/*.rs"), None);
    }

    #[test]
    #[should_panic(expected = "walk defaults and ceilings must be positive")]
    fn walk_limits_reject_a_zero_host_ceiling_before_registration() {
        #[expect(clippy::let_underscore_must_use, reason = "the call panics")]
        let _ = GlobTool::with_config(GlobConfig {
            max_limit: 0,
            ..GlobConfig::default()
        });
    }

    #[test]
    fn definition_is_read_only_and_schema_matches_config() {
        let definition = tool().definition();
        assert_eq!(definition.name.as_str(), "glob");
        assert_eq!(
            definition.meta,
            ToolMeta::read_only().with_files(FileAccess::Walk)
        );
        assert_eq!(
            definition.input_schema["properties"]["limit"]["maximum"],
            usize::MAX
        );
        assert!(definition.output_schema.is_some());
    }
}
