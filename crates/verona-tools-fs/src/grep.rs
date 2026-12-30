//! The grep tool searches across the workspace by regular expression or
//! an optional Rust or Python structural pattern (#183).
//!
//! Owned by #83: Grep tool.
//!
//! [`GrepTool`] searches file contents with ripgrep's own libraries
//! (`grep-regex`, `grep-searcher` and the `ignore` walker), so no `rg` binary
//! is needed. It supports:
//!
//! - Rust regular expressions, with case-insensitive, literal and multiline
//!   options.
//! - Three [`OutputMode`]s: matching lines with line numbers and optional
//!   context, the paths of files with matches, and per-file counts.
//! - File-type filters (ripgrep's type names, such as `rust` or `py`) and
//!   glob filters.
//! - The workspace's ignore rules, through [`IgnoreOptions`], so the walk
//!   skips what `.gitignore` and `.ignore` exclude, and [`PathVisibility`],
//!   which keeps out what the model may not see, whatever the glob filter
//!   names. A notice says how many entries that left out, without names.
//! - Binary detection: files that [`detect::classify`] calls binary are
//!   skipped, and so is the rest of a file once a zero byte turns up later in
//!   it. Text in UTF-16 or a legacy encoding is transcoded before searching,
//!   with the encoding [`text::decode`] would pick.
//! - Caps: a result limit with paging through `offset`, a cap on output
//!   bytes, and a cap on line length, each with a notice when it cuts
//!   something.
//!
//! Files are searched one at a time in path order (entries sorted by name
//! within each directory), so results are deterministic and paging is
//! stable. The search runs on a blocking thread and stops between files and
//! between matches when the call is cancelled.
//!
//! The tool walks host files directly. Pass an `Arc<dyn Environment>`
//! with [host files](Environment::has_host_files) in the tool context.
//! The search path is resolved and checked against the environment's roots first.

use std::fmt::{self, Write as _};
use std::fs::File;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::{
    BinaryDetection, Encoding as SearchEncoding, Searcher, SearcherBuilder, Sink, SinkContext,
    SinkMatch,
};
use ignore::overrides::{Override, OverrideBuilder};
use ignore::types::{Types, TypesBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use verona_exec::env::{EnvError, Environment, FileKind, Roots};
use verona_syntax::structural::Query;
use verona_tools::context::ToolContext;
use verona_tools::meta::{FileAccess, ToolMeta};
use verona_tools::result::{ToolError, ToolResult};
use verona_tools::tool::Tool;
use verona_types::{BuiltinTool, ByteSize, LineNumber};

use crate::detect::{self, DEFAULT_MAX_TEXT_BYTES};
use crate::glob::{missing, unless_cancelled, walk_error};
use crate::ignore::{FilteredWalk, IgnoreOptions};
use crate::read::cut_line;
use crate::structural::Dialect;
use crate::text::{self, DecodeError};
use crate::visibility::{AgentAccess, PathVisibility, VisibleWalk};

/// The default for [`GrepConfig::default_limit`]: how many lines (in
/// content mode) or files (in the other modes) one call returns.
pub const DEFAULT_LIMIT: usize = 200;

/// The default for [`GrepConfig::max_limit`].
pub const DEFAULT_MAX_LIMIT: usize = 2_000;

/// The default for [`GrepConfig::max_output_bytes`]: 32 KiB.
pub const DEFAULT_MAX_OUTPUT_BYTES: ByteSize = ByteSize::from_kib(32);

/// The default for [`GrepConfig::max_line_chars`].
pub const DEFAULT_MAX_LINE_CHARS: usize = 500;

/// The default for [`GrepConfig::max_context`].
pub const DEFAULT_MAX_CONTEXT: usize = 50;

/// How the grep tool reports what it found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputMode {
    /// The paths of files with at least one match, one per line.
    #[default]
    FilesWithMatches,
    /// Matching lines grouped under each file's path, each prefixed with its
    /// line number and a colon, plus any context lines, prefixed with their
    /// line number and a dash. `--` separates groups of lines that are not
    /// adjacent.
    Content,
    /// The number of matching lines in each file with matches, as
    /// `path:count`.
    Count,
}

impl OutputMode {
    /// The name the model uses for this mode.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FilesWithMatches => "files_with_matches",
            Self::Content => "content",
            Self::Count => "count",
        }
    }

    /// What one result is in this mode, in the plural.
    const fn unit(self) -> &'static str {
        match self {
            Self::Content => "lines",
            Self::FilesWithMatches | Self::Count => "files",
        }
    }
}

impl fmt::Display for OutputMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Settings for the grep tool that the harness chooses, not the model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrepConfig {
    /// Which ignore rules the search honors.
    pub ignore: IgnoreOptions,
    /// Which paths the model may see.
    pub visibility: PathVisibility,
    /// How many results a call returns when the model gives no `limit`.
    pub default_limit: usize,
    /// The largest `limit` the model may ask for. Larger values are lowered
    /// to this one.
    pub max_limit: usize,
    /// The most output one call returns. Results past the cap are left for
    /// the next page.
    pub max_output_bytes: ByteSize,
    /// Lines longer than this many characters are shortened, with a note of
    /// how much was cut.
    pub max_line_chars: usize,
    /// The most context lines the model may ask for on each side of a match.
    pub max_context: usize,
    /// Multiline search reads a whole file into memory, so it skips files
    /// larger than this.
    pub max_multiline_file_bytes: ByteSize,
}

impl Default for GrepConfig {
    fn default() -> Self {
        Self {
            ignore: IgnoreOptions::default(),
            visibility: PathVisibility::default(),
            default_limit: DEFAULT_LIMIT,
            max_limit: DEFAULT_MAX_LIMIT,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            max_line_chars: DEFAULT_MAX_LINE_CHARS,
            max_context: DEFAULT_MAX_CONTEXT,
            max_multiline_file_bytes: DEFAULT_MAX_TEXT_BYTES,
        }
    }
}

/// The grep tool. See the [module documentation](self).
#[derive(Clone, Debug)]
pub struct GrepTool {
    config: GrepConfig,
    description: String,
}

impl Default for GrepTool {
    fn default() -> Self {
        Self::new()
    }
}

impl GrepTool {
    /// A grep tool with the default [`GrepConfig`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_config(GrepConfig::default())
    }

    /// A grep tool with the given configuration.
    #[must_use]
    pub fn with_config(config: GrepConfig) -> Self {
        let description = describe(&config);
        Self {
            config,
            description,
        }
    }

    /// The tool's configuration.
    #[must_use]
    pub const fn config(&self) -> &GrepConfig {
        &self.config
    }
}

/// Writes the model-facing description for a configuration.
fn describe(config: &GrepConfig) -> String {
    format!(
        "Search file contents with a regular expression, using ripgrep's engine. \
Use this instead of running grep or rg in the shell.

Searches every file under `path` (default: the workspace root), skipping files excluded by \
.gitignore or .ignore, hidden files, and binary files. Files that you may not see are left out, \
and a notice says how many entries that was. Files are searched in path order.

Output modes (`output_mode`):
- files_with_matches (default): the paths of files that contain a match.
- content: matching lines grouped under each file's path. Each line starts with its line \
number and a colon (`12:`); context lines start with their number and a dash (`11-`), and \
`--` separates groups that are not adjacent.
- count: the number of matching lines in each file, as `path:count`.

Patterns use Rust regex syntax, the same as ripgrep. Escape metacharacters such as `(`, `[`, \
`{{`, `.` and `|` to match them literally, or set `literal` to search for the exact text. A \
match stays within one line unless `multiline` is set; then `.` also matches newlines, so \
`struct Foo \\{{.*?\\}}` can span several lines.

Set `structural` to rust or python to search code with an ast-grep pattern such as \
`old($A)`. Structural matches can span lines. Omit `literal` and `case_insensitive`.

Narrow a search with `glob` (such as `*.rs` or `src/**/*.{{ts,tsx}}`, relative to `path`; a \
leading `!` excludes instead) or `type` (a ripgrep file type such as rust, py, js, ts, go, \
java or md).

At most `limit` results are returned (default {default_limit} lines in content mode, or files \
in the other modes), and at most {max_output_bytes}. When more exist, the output says so and gives \
the `offset` that returns the next page. Prefer narrowing the search to paging through it. \
Lines longer than {max_line_chars} characters are shortened.",
        default_limit = config.default_limit,
        max_output_bytes = config.max_output_bytes,
        max_line_chars = config.max_line_chars,
    )
}

/// The arguments the model sends.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GrepArgs {
    pattern: String,
    structural: Option<Dialect>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    glob: Option<String>,
    #[serde(default, rename = "type")]
    file_type: Option<String>,
    #[serde(default)]
    output_mode: OutputMode,
    #[serde(default)]
    case_insensitive: bool,
    #[serde(default)]
    literal: bool,
    #[serde(default)]
    multiline: bool,
    #[serde(default)]
    context: Option<usize>,
    #[serde(default)]
    context_before: Option<usize>,
    #[serde(default)]
    context_after: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
    /// How many results to skip before the first one shown; 0 skips none.
    /// It counts results and is not a line number, unlike read's `offset`.
    #[serde(default)]
    offset: usize,
}

#[async_trait]
impl Tool for GrepTool {
    fn name(&self) -> &str {
        BuiltinTool::Grep.name()
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "structural": Dialect::schema(),
                "pattern": {
                    "type": "string",
                    "description": "The regular expression to search for, in Rust regex syntax (as ripgrep uses). With `literal`, the exact text to search for. With `structural`, a code pattern.",
                },
                "path": {
                    "type": "string",
                    "description": "The file or directory to search, absolute or relative to the workspace root. Defaults to the workspace root.",
                },
                "glob": {
                    "type": "string",
                    "description": "Only search files whose path matches this glob, relative to `path`, such as `*.rs` or `src/**/*.{ts,tsx}`. A leading `!` excludes matching files instead.",
                },
                "type": {
                    "type": "string",
                    "description": "Only search files of this ripgrep file type, such as rust, py, js, ts, go, java, c, cpp, md, json or yaml.",
                },
                "output_mode": {
                    "type": "string",
                    "enum": ["files_with_matches", "content", "count"],
                    "description": "files_with_matches (default) lists matching files; content shows matching lines with line numbers; count gives the number of matching lines per file.",
                },
                "case_insensitive": {
                    "type": "boolean",
                    "description": "Match letters regardless of case. Default false.",
                },
                "literal": {
                    "type": "boolean",
                    "description": "Treat `pattern` as exact text, not a regular expression. Default false.",
                },
                "multiline": {
                    "type": "boolean",
                    "description": "Let matches span lines; `.` then also matches newlines. Default false.",
                },
                "context": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Lines of context to show before and after each match. Content mode only.",
                },
                "context_before": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Lines of context to show before each match, overriding `context`. Content mode only.",
                },
                "context_after": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Lines of context to show after each match, overriding `context`. Content mode only.",
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "description": format!(
                        "The most results to return: lines in content mode, files otherwise. Default {}.",
                        self.config.default_limit
                    ),
                },
                "offset": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Skip this many results first, to page through a long result. Default 0.",
                },
            },
            "required": ["pattern"],
            "additionalProperties": false,
        })
    }

    fn meta(&self) -> ToolMeta {
        ToolMeta::read_only().with_files(FileAccess::Walk)
    }

    fn missing_path_text(&self, _given: &str, displayed: &str) -> Option<String> {
        Some(missing(displayed))
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        ctx.check_cancelled()?;
        let args: GrepArgs = serde_json::from_value(args)
            .map_err(|error| ToolError::invalid_arguments(error.to_string()))?;
        let env = ctx.environment_as::<Arc<dyn Environment>>()?;
        if !env.has_host_files() {
            return Err(ToolError::failed(format!(
                "The grep tool searches the local file system, and this is a {} environment.",
                env.kind()
            )));
        }

        let requested = args.path.as_deref().unwrap_or(".");
        let fail = |error| env_error(env.roots(), error);
        let target = env.resolve(Path::new(requested)).map_err(fail)?;
        let target_kind = env.metadata(&target).await.map_err(fail)?;
        let is_dir = match target_kind.kind {
            FileKind::Dir => true,
            FileKind::File => false,
            FileKind::Symlink | FileKind::Other => {
                return Err(ToolError::failed(format!(
                    "`{requested}` is neither a file nor a directory."
                )));
            }
        };

        // A walk asks the filter about each entry below the path, and this
        // asks it about the path itself.
        let visibility = &self.config.visibility;
        let walk = if is_dir {
            let walk = visibility.walk(env.as_ref(), &target, requested);
            Some(unless_cancelled(ctx, walk).await?)
        } else {
            visibility
                .refuse(env.as_ref(), &target, false, requested, AgentAccess::Read)
                .await?;
            None
        };

        let roots = env.roots().clone();
        let mut search = Search::new(&self.config, &args, target.into_path_buf(), walk, roots)?;
        search.read_filter = ctx.read_filter();
        let cancel = ctx.cancellation().clone();
        let searched = async {
            tokio::task::spawn_blocking(move || search.run(&cancel))
                .await
                .map_err(|error| ToolError::failed(format!("The search failed: {error}")))?
        };
        unless_cancelled(ctx, searched).await
    }
}

/// Lowers an environment error to a tool error, with its paths as `roots`
/// display them.
fn env_error(roots: &Roots, error: EnvError) -> ToolError {
    match error {
        EnvError::OutsideRoots { .. } | EnvError::EscapesRoots { .. } => {
            ToolError::permission_denied(error.describe(roots))
        }
        EnvError::NotFound { path } => ToolError::failed(missing(&roots.display(&path))),
        other @ (EnvError::InvalidPath { .. }
        | EnvError::IsADirectory { .. }
        | EnvError::NotADirectory { .. }
        | EnvError::PermissionDenied { .. }
        | EnvError::Unsupported { .. }
        | EnvError::Io { .. }
        | EnvError::Backend(_)
        | EnvError::Process(_)) => ToolError::failed(capitalize(&other.describe(roots))),
    }
}

/// Upper-cases the first letter of a message.
fn capitalize(message: &str) -> String {
    let mut chars = message.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect::<String>() + "."
    })
}

#[derive(Debug)]
enum Matcher {
    Regex(RegexMatcher),
    Structural(Dialect, Query),
}

/// A validated search, ready to run on a blocking thread.
#[derive(Debug)]
struct Search {
    read_filter: Option<Arc<dyn verona_tools::context::ReadPathFilter>>,
    mode: OutputMode,
    matcher: Matcher,
    multiline: bool,
    before: usize,
    after: usize,
    limit: usize,
    /// How many results to skip: a count, not a line number.
    offset: usize,
    max_output_bytes: ByteSize,
    max_line_chars: usize,
    max_multiline_file_bytes: ByteSize,
    ignore: IgnoreOptions,
    types: Types,
    overrides: Override,
    target: PathBuf,
    /// The filter for the entries of the directory `target`, or `None` when
    /// it is a file.
    walk: Option<VisibleWalk>,
    /// The environment's roots.
    roots: Roots,
}

impl Search {
    /// Checks the arguments and compiles the pattern and filters.
    fn new(
        config: &GrepConfig,
        args: &GrepArgs,
        target: PathBuf,
        walk: Option<VisibleWalk>,
        roots: Roots,
    ) -> Result<Self, ToolError> {
        let matcher = if let Some(language) = args.structural {
            if args.case_insensitive || args.literal {
                return Err(ToolError::invalid_arguments(
                    "structural patterns cannot use literal or case_insensitive",
                ));
            }
            Matcher::Structural(
                language,
                language.query(&text::normalize_line_endings(&args.pattern))?,
            )
        } else {
            Matcher::Regex(build_matcher(args)?)
        };
        let types = build_types(args.file_type.as_deref())?;
        let overrides = build_overrides(&target, args.glob.as_deref())?;
        let (before, after) = if args.output_mode == OutputMode::Content {
            let around = args.context.unwrap_or(0);
            (
                args.context_before
                    .unwrap_or(around)
                    .min(config.max_context),
                args.context_after.unwrap_or(around).min(config.max_context),
            )
        } else {
            (0, 0)
        };
        let limit = args
            .limit
            .unwrap_or(config.default_limit)
            .clamp(1, config.max_limit.max(1));
        Ok(Self {
            read_filter: None,
            mode: args.output_mode,
            matcher,
            multiline: args.multiline || args.structural.is_some(),
            before,
            after,
            limit,
            offset: args.offset,
            max_output_bytes: config.max_output_bytes,
            max_line_chars: config.max_line_chars,
            max_multiline_file_bytes: config.max_multiline_file_bytes,
            ignore: config.ignore.clone(),
            types,
            overrides,
            target,
            walk,
            roots,
        })
    }

    /// Runs the search and formats the result.
    fn run(self, cancel: &CancellationToken) -> Result<ToolResult, ToolError> {
        let mut run = Run {
            search: &self,
            collector: Collector::new(&self),
            stats: Stats::default(),
            searcher: self.searcher(None),
            cancel,
        };
        if let Some(visible) = &self.walk {
            for entry in self.start_walk(visible)? {
                if run.cancel.is_cancelled() {
                    return Err(ToolError::Cancelled);
                }
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error) => {
                        if error.io_error().is_some() {
                            run.stats.record_error(&walk_error(&self.roots, &error));
                        }
                        continue;
                    }
                };
                if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                    run.stats.excluded += visible.hidden_in(&entry, None);
                    continue;
                }
                if matches!(&self.matcher, Matcher::Structural(language, _) if !language.accepts(entry.path()))
                {
                    continue;
                }
                let len = entry.metadata().map_or(0, |metadata| metadata.len());
                if !run.search_file(entry.path(), len)? {
                    break;
                }
            }
        } else {
            let len = std::fs::metadata(&self.target).map_or(0, |metadata| metadata.len());
            run.search_file(&self.target, len)?;
        }
        Ok(run.finish())
    }

    /// The walk for a directory search.
    fn start_walk(&self, visible: &VisibleWalk) -> Result<FilteredWalk, ToolError> {
        self.ignore
            .filtered_walk(visible, self.read_filter.clone(), |builder| {
                builder
                    .types(self.types.clone())
                    .overrides(self.overrides.clone())
                    .follow_links(false)
                    .sort_by_file_name(Ord::cmp);
            })
    }

    /// A searcher for this search, transcoding from `encoding` when given.
    fn searcher(&self, encoding: Option<SearchEncoding>) -> Searcher {
        let mut builder = SearcherBuilder::new();
        builder
            .multi_line(self.multiline)
            .line_number(self.mode == OutputMode::Content)
            .before_context(self.before)
            .after_context(self.after)
            .binary_detection(BinaryDetection::quit(0))
            .bom_sniffing(true)
            .encoding(encoding);
        builder.build()
    }
}

/// Compiles the pattern.
fn build_matcher(args: &GrepArgs) -> Result<RegexMatcher, ToolError> {
    let mut builder = RegexMatcherBuilder::new();
    builder
        .case_insensitive(args.case_insensitive)
        .fixed_strings(args.literal)
        .crlf(true)
        .ban_byte(Some(0));
    if args.multiline {
        builder
            .multi_line(true)
            .dot_matches_new_line(true)
            .line_terminator(None);
    } else {
        builder.line_terminator(Some(b'\n'));
    }
    builder.build(&args.pattern).map_err(|error| {
        let mut message = format!("`pattern` is not a valid regular expression: {error}");
        if !args.multiline && error.to_string().contains("not allowed") {
            message.push_str(". Set `multiline` to match across lines.");
        } else if !args.literal {
            message.push_str(
                ". Escape metacharacters with a backslash, or set `literal` to search for the exact text.",
            );
        }
        ToolError::invalid_arguments(message)
    })
}

/// Selects a file type from ripgrep's built-in definitions.
#[expect(
    clippy::let_underscore_must_use,
    reason = "fmt::Write for String cannot fail"
)]
fn build_types(name: Option<&str>) -> Result<Types, ToolError> {
    let mut builder = TypesBuilder::new();
    builder.add_defaults();
    let Some(name) = name else {
        return builder
            .build()
            .map_err(|error| ToolError::failed(error.to_string()));
    };
    let known: Vec<String> = builder
        .definitions()
        .into_iter()
        .map(|definition| definition.name().to_owned())
        .collect();
    if !known.iter().any(|known| known == name) {
        let lower = name.to_lowercase();
        let extension = format!("*.{lower}");
        let definitions = builder.definitions();
        let by_extension = definitions.iter().filter(|definition| {
            definition
                .globs()
                .iter()
                .any(|glob| glob.eq_ignore_ascii_case(&extension))
        });
        let by_name = definitions.iter().filter(|definition| {
            let known = definition.name();
            known.contains(&lower) || lower.contains(known)
        });
        let mut similar: Vec<&str> = Vec::new();
        for definition in by_extension.chain(by_name) {
            if !similar.contains(&definition.name()) && similar.len() < 8 {
                similar.push(definition.name());
            }
        }
        let mut message = format!("`type` `{name}` is not a known file type.");
        if similar.is_empty() {
            message.push_str(" Known types include rust, py, js, ts, go, java, c, cpp, md, json and yaml; or use `glob` instead.");
        } else {
            let _ = write!(message, " Did you mean: {}?", similar.join(", "));
        }
        return Err(ToolError::invalid_arguments(message));
    }
    builder.select(name);
    builder
        .build()
        .map_err(|error| ToolError::invalid_arguments(format!("`type`: {error}")))
}

/// Compiles the glob filter, relative to the search path.
fn build_overrides(target: &Path, glob: Option<&str>) -> Result<Override, ToolError> {
    let Some(glob) = glob.filter(|glob| !glob.trim().is_empty()) else {
        return Ok(Override::empty());
    };
    let invalid = |error: ignore::Error| {
        ToolError::invalid_arguments(format!("`glob` is not valid: {error}"))
    };
    let mut builder = OverrideBuilder::new(target);
    builder.add(glob.trim()).map_err(invalid)?;
    builder.build().map_err(invalid)
}

/// Why results stopped before the search ran out of matches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Truncation {
    /// The result limit was reached.
    Limit,
    /// The output byte cap was reached.
    Bytes,
}

/// Whether the next result is kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Admit {
    /// It falls before the offset, so it is counted but not shown.
    Skip,
    /// It is shown, if it fits the byte cap.
    Keep,
    /// The results are full; the search should stop.
    Full,
}

/// Gathers results, applying the offset, the limit and the byte cap.
#[derive(Debug)]
struct Collector {
    mode: OutputMode,
    /// How many results to skip before keeping one: a count, not a line
    /// number.
    offset: usize,
    limit: usize,
    max_bytes: ByteSize,
    max_line_chars: usize,
    out: String,
    skipped: usize,
    emitted: usize,
    truncation: Option<Truncation>,
    /// Whether the current file's heading has been written (content mode).
    file_started: bool,
    /// Whether a gap separates the next line from the previous one.
    pending_break: bool,
}

impl Collector {
    fn new(search: &Search) -> Self {
        Self {
            mode: search.mode,
            offset: search.offset,
            limit: search.limit,
            max_bytes: search.max_output_bytes,
            max_line_chars: search.max_line_chars,
            out: String::new(),
            skipped: 0,
            emitted: 0,
            truncation: None,
            file_started: false,
            pending_break: false,
        }
    }

    fn begin_file(&mut self) {
        self.file_started = false;
        self.pending_break = false;
    }

    fn admit(&mut self) -> Admit {
        if self.truncation.is_some() {
            Admit::Full
        } else if self.skipped < self.offset {
            self.skipped += 1;
            Admit::Skip
        } else if self.emitted >= self.limit {
            self.truncation = Some(Truncation::Limit);
            Admit::Full
        } else {
            Admit::Keep
        }
    }

    /// Adds an admitted result, unless it would pass the byte cap. Returns
    /// whether the search should go on.
    fn commit(&mut self, entry: &str) -> bool {
        if self.emitted > 0 && ByteSize::from_len(self.out.len() + entry.len()) > self.max_bytes {
            self.truncation = Some(Truncation::Bytes);
            return false;
        }
        self.out.push_str(entry);
        self.emitted += 1;
        self.file_started = true;
        self.pending_break = false;
        true
    }

    /// Adds a file-level result: a path, or a path and a count.
    fn push_file(&mut self, path: &str, count: Option<usize>) -> bool {
        match self.admit() {
            Admit::Full => false,
            Admit::Skip => true,
            Admit::Keep => {
                let entry = match count {
                    Some(count) => format!("{path}:{count}\n"),
                    None => format!("{path}\n"),
                };
                self.commit(&entry)
            }
        }
    }

    /// Adds one line in content mode, marked `:` for a match or `-` for
    /// context.
    #[expect(
        clippy::let_underscore_must_use,
        reason = "fmt::Write for String cannot fail"
    )]
    fn push_line(&mut self, path: &str, number: LineNumber, marker: char, bytes: &[u8]) -> bool {
        match self.admit() {
            Admit::Full => return false,
            Admit::Skip => {
                self.pending_break = false;
                return true;
            }
            Admit::Keep => {}
        }
        let mut entry = String::new();
        if !self.file_started {
            if !self.out.is_empty() {
                entry.push('\n');
            }
            entry.push_str(path);
            entry.push('\n');
        } else if self.pending_break {
            entry.push_str("--\n");
        }
        let _ = write!(entry, "{number}{marker}");
        push_shortened(&mut entry, bytes, self.max_line_chars);
        entry.push('\n');
        self.commit(&entry)
    }
}

/// Appends a line without its terminator, shortened to `max_chars`
/// characters with a note of what was cut.
#[expect(
    clippy::let_underscore_must_use,
    reason = "fmt::Write for String cannot fail"
)]
fn push_shortened(out: &mut String, bytes: &[u8], max_chars: usize) {
    let text = String::from_utf8_lossy(bytes);
    let text = text.trim_end_matches(['\n', '\r']);
    match cut_line(text, max_chars) {
        Some(cut) => {
            out.push_str(cut.kept);
            // Formatting into a String cannot fail.
            let _ = write!(out, "… [{} more characters]", cut.dropped);
        }
        None => out.push_str(text),
    }
}

/// Counts kept for notices and the structured result.
#[derive(Debug, Default)]
struct Stats {
    files_searched: usize,
    files_matched: usize,
    matching_lines: usize,
    binary_skipped: usize,
    binary_partial: usize,
    too_large: usize,
    /// Entries left out because the model may not see them, whether or not
    /// the search would have looked at them.
    excluded: usize,
    errors: usize,
    first_error: Option<String>,
}

impl Stats {
    fn record_error(&mut self, message: &str) {
        self.errors += 1;
        if self.first_error.is_none() {
            self.first_error = Some(message.to_owned());
        }
    }
}

/// The state of one search in progress.
struct Run<'a> {
    search: &'a Search,
    collector: Collector,
    stats: Stats,
    /// The searcher for UTF-8 files and files with a byte order mark.
    searcher: Searcher,
    cancel: &'a CancellationToken,
}

impl Run<'_> {
    /// Searches one file of `len` bytes. Returns whether the search should go
    /// on to the next file.
    fn search_file(&mut self, path: &Path, len: u64) -> Result<bool, ToolError> {
        if self.search.multiline && ByteSize::new(len) > self.search.max_multiline_file_bytes {
            self.stats.too_large += 1;
            return Ok(true);
        }
        let encoding = match sniff(path) {
            Ok(Sniffed::Binary) => {
                self.stats.binary_skipped += 1;
                return Ok(true);
            }
            Ok(Sniffed::Text(encoding)) => encoding,
            Err(error) => {
                self.stats
                    .record_error(&format!("{}: {error}", self.search.roots.display(path)));
                return Ok(true);
            }
        };
        self.stats.files_searched += 1;
        let shown = self.search.roots.display(path);
        self.collector.begin_file();
        let mut sink = FileSink {
            collector: &mut self.collector,
            path: &shown,
            cancel: self.cancel,
            matching_lines: 0,
            binary: false,
            stopped: false,
        };
        let result = match &self.search.matcher {
            Matcher::Regex(matcher) => match encoding {
                None => self.searcher.search_path(matcher, path, &mut sink),
                Some(encoding) => self
                    .search
                    .searcher(Some(encoding))
                    .search_path(matcher, path, &mut sink),
            },
            Matcher::Structural(_, query) => sink.structural(path, query, self.search),
        };
        let FileSink {
            matching_lines,
            binary,
            stopped,
            ..
        } = sink;
        if self.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        if let Err(error) = result {
            self.stats.record_error(&format!("{shown}: {error}"));
            return Ok(true);
        }
        if binary && matching_lines == 0 {
            self.stats.binary_skipped += 1;
            self.stats.files_searched -= 1;
            return Ok(true);
        }
        if matching_lines == 0 {
            return Ok(true);
        }
        if binary {
            self.stats.binary_partial += 1;
        }
        self.stats.files_matched += 1;
        self.stats.matching_lines += matching_lines;
        let go_on = match self.search.mode {
            OutputMode::Content => !stopped,
            OutputMode::FilesWithMatches => self.collector.push_file(&shown, None),
            OutputMode::Count => self.collector.push_file(&shown, Some(matching_lines)),
        };
        Ok(go_on)
    }

    /// Formats the result.
    #[expect(
        clippy::let_underscore_must_use,
        reason = "fmt::Write for String cannot fail"
    )]
    fn finish(self) -> ToolResult {
        let Self {
            search,
            collector,
            stats,
            ..
        } = self;
        let mut text = collector.out;
        let mut notices = Vec::new();
        let first = collector.offset + 1;
        let last = collector.offset + collector.emitted;
        let unit = collector.mode.unit();
        if let Some(truncation) = collector.truncation {
            let reason = match truncation {
                Truncation::Limit => format!("Showing {unit} {first}–{last}, and more exist."),
                Truncation::Bytes => format!(
                    "Showing {unit} {first}–{last}, cut at the {} output cap; more exist.",
                    search.max_output_bytes
                ),
            };
            notices.push(format!(
                "{reason} Pass `offset: {last}` for the next page, or narrow the search with `path`, `glob` or `type`."
            ));
        }
        if collector.emitted == 0 {
            text = if collector.skipped > 0 {
                format!(
                    "No results after offset {}: the search found {} {unit} in all.\n",
                    collector.offset, collector.skipped
                )
            } else {
                "No matches found.\n".to_owned()
            };
        } else if collector.mode == OutputMode::Count
            && collector.truncation.is_none()
            && collector.offset == 0
        {
            let _ = writeln!(
                text,
                "\n{} matching {} in {} {}.",
                stats.matching_lines,
                plural(stats.matching_lines, "line", "lines"),
                stats.files_matched,
                plural(stats.files_matched, "file", "files"),
            );
        }
        if stats.binary_skipped > 0 {
            notices.push(format!(
                "Skipped {} binary {}.",
                stats.binary_skipped,
                plural(stats.binary_skipped, "file", "files")
            ));
        }
        if stats.binary_partial > 0 {
            notices.push(format!(
                "Stopped partway through {} {} at binary data; later matches in {} were not searched.",
                stats.binary_partial,
                plural(stats.binary_partial, "file", "files"),
                plural(stats.binary_partial, "it", "them"),
            ));
        }
        if stats.too_large > 0 {
            notices.push(format!(
                "Skipped {} {} over {}, too large for a multiline search.",
                stats.too_large,
                plural(stats.too_large, "file", "files"),
                search.max_multiline_file_bytes
            ));
        }
        if let Some(walk) = &search.walk {
            notices.extend(walk.notice(stats.excluded));
            notices.extend(walk.unread_rules_notice());
            notices.extend(walk.unreadable_notice());
        }
        if let Some(error) = &stats.first_error {
            notices.push(format!(
                "Could not search {} {}. First error: {error}",
                stats.errors,
                plural(stats.errors, "file", "files")
            ));
        }
        for notice in &notices {
            let _ = writeln!(text, "[{notice}]");
        }
        let text = text.trim_end().to_owned();
        let structured = json!({
            "mode": collector.mode,
            "offset": collector.offset,
            "returned": collector.emitted,
            "truncated": collector.truncation.is_some(),
            "next_offset": collector.truncation.map(|_| last),
            "files_searched": stats.files_searched,
            "binary_files_skipped": stats.binary_skipped,
            "excluded": stats.excluded,
            "errors": stats.errors,
        });
        ToolResult::text(text).with_structured(structured)
    }
}

/// Picks the singular or plural form of a word.
const fn plural(count: usize, one: &'static str, many: &'static str) -> &'static str {
    if count == 1 { one } else { many }
}

/// Feeds one file's matches to the collector.
struct FileSink<'a> {
    collector: &'a mut Collector,
    path: &'a str,
    cancel: &'a CancellationToken,
    matching_lines: usize,
    /// Whether binary data turned up partway through the file.
    binary: bool,
    /// Whether the collector filled up during this file.
    stopped: bool,
}

impl FileSink<'_> {
    /// Parse the whole bounded file once. A multiline node can intersect
    /// several lines and several nodes can intersect the same line.
    fn structural(&mut self, path: &Path, query: &Query, search: &Search) -> io::Result<()> {
        let mut bytes = Vec::new();
        let cap = search.max_multiline_file_bytes.get();
        let size = File::open(path)?
            .take(cap.saturating_add(1))
            .read_to_end(&mut bytes)?;
        if size as u64 > cap {
            return Err(io::Error::other("file grew beyond structural search limit"));
        }
        let decoded = match text::decode(&bytes) {
            Ok(value) if !value.lossy => value,
            Ok(_) | Err(DecodeError::Binary(_)) => {
                self.binary = true;
                return Ok(());
            }
            Err(error) => return Err(io::Error::other(error)),
        };
        let source = decoded.normalized();
        let ranges = query.ranges(&source).map_err(io::Error::other)?;
        if self.collector.mode == OutputMode::FilesWithMatches {
            self.matching_lines = usize::from(!ranges.is_empty());
            return Ok(());
        }
        // Convert disjoint byte ranges to inclusive line intervals. Looking
        // one interval ahead suffices to include leading context.
        let (mut at, mut line) = (0, 0);
        let mut intervals = ranges
            .iter()
            .map(|range| {
                let first = line + source[at..range.start].matches('\n').count();
                let matched = &source[range.clone()];
                line = first + matched.matches('\n').count();
                at = range.end;
                (first, line - usize::from(matched.ends_with('\n')))
            })
            .peekable();
        let mut after_until = 0;
        for (i, text) in source.split_inclusive('\n').enumerate() {
            if self.cancel.is_cancelled() {
                break;
            }
            while intervals.peek().is_some_and(|&(_, end)| end < i) {
                intervals.next();
            }
            let marker = match intervals.peek() {
                Some(&(start, _)) if start <= i => {
                    self.matching_lines += 1;
                    after_until = i.saturating_add(search.after);
                    ':'
                }
                next if (i > 0 && i <= after_until)
                    || next.is_some_and(|&(start, _)| start <= i.saturating_add(search.before)) =>
                {
                    '-'
                }
                None => break,
                _ => {
                    self.collector.pending_break = search.before != 0 || search.after != 0;
                    continue;
                }
            };
            if self.collector.mode == OutputMode::Content
                && !self.collector.push_line(
                    self.path,
                    LineNumber::FIRST.saturating_add(i as u64),
                    marker,
                    text.as_bytes(),
                )
            {
                self.stopped = true;
                break;
            }
        }
        Ok(())
    }
}

/// The line number that the searcher gave a result. Only content mode shows
/// lines, and [`Search::searcher`] turns the numbers on for it. A number that
/// is missing or 0 is a bug, so the search of the file fails.
fn searched_line(number: Option<u64>) -> io::Result<LineNumber> {
    number
        .and_then(|number| LineNumber::new(number).ok())
        .ok_or_else(|| io::Error::other("the searcher gave a line no number"))
}

impl Sink for FileSink<'_> {
    type Error = io::Error;

    fn matched(&mut self, _searcher: &Searcher, found: &SinkMatch<'_>) -> Result<bool, io::Error> {
        if self.cancel.is_cancelled() {
            return Ok(false);
        }
        match self.collector.mode {
            OutputMode::FilesWithMatches => {
                self.matching_lines += 1;
                Ok(false)
            }
            OutputMode::Count => {
                self.matching_lines += found.lines().count();
                Ok(true)
            }
            OutputMode::Content => {
                let first = searched_line(found.line_number())?;
                for (index, line) in (0..).zip(found.lines()) {
                    let number = first.saturating_add(index);
                    self.matching_lines += 1;
                    if !self.collector.push_line(self.path, number, ':', line) {
                        self.stopped = true;
                        return Ok(false);
                    }
                }
                Ok(true)
            }
        }
    }

    fn context(
        &mut self,
        _searcher: &Searcher,
        context: &SinkContext<'_>,
    ) -> Result<bool, io::Error> {
        if self.cancel.is_cancelled() {
            return Ok(false);
        }
        let number = searched_line(context.line_number())?;
        if !self
            .collector
            .push_line(self.path, number, '-', context.bytes())
        {
            self.stopped = true;
            return Ok(false);
        }
        Ok(true)
    }

    fn context_break(&mut self, _searcher: &Searcher) -> Result<bool, io::Error> {
        self.collector.pending_break = true;
        Ok(!self.cancel.is_cancelled())
    }

    fn binary_data(&mut self, _searcher: &Searcher, _offset: u64) -> Result<bool, io::Error> {
        self.binary = true;
        Ok(false)
    }
}

/// What the start of a file says about how to search it.
#[derive(Debug)]
enum Sniffed {
    /// The file looks binary; skip it.
    Binary,
    /// The file is text. Transcode from this encoding, or search the bytes
    /// as they are (UTF-8, or a byte order mark the searcher handles) when
    /// `None`.
    Text(Option<SearchEncoding>),
}

/// Reads the start of a file and decides whether and how to search it.
fn sniff(path: &Path) -> io::Result<Sniffed> {
    let mut sample = Vec::with_capacity(detect::SNIFF_LEN);
    File::open(path)?
        .take(detect::SNIFF_LEN as u64)
        .read_to_end(&mut sample)?;
    if sample.is_empty() {
        return Ok(Sniffed::Text(None));
    }
    // A sample cut short of the file's end can split a UTF-8 character,
    // which would make valid UTF-8 look malformed.
    let sample = if sample.len() == detect::SNIFF_LEN {
        trim_partial_utf8(&sample)
    } else {
        &sample[..]
    };
    match text::decode(sample) {
        Ok(decoded) => {
            let encoding = decoded.format.encoding;
            if decoded.format.bom || encoding.is_utf8() {
                Ok(Sniffed::Text(None))
            } else {
                Ok(Sniffed::Text(SearchEncoding::new(encoding.name()).ok()))
            }
        }
        Err(DecodeError::Binary(_) | DecodeError::UnsupportedEncoding(_)) => Ok(Sniffed::Binary),
    }
}

/// Drops an incomplete UTF-8 sequence from the end of `bytes`, when the
/// bytes before it are valid UTF-8.
fn trim_partial_utf8(bytes: &[u8]) -> &[u8] {
    match std::str::from_utf8(bytes) {
        Err(error) if error.error_len().is_none() => &bytes[..error.valid_up_to()],
        _ => bytes,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use verona_exec::local::LocalEnvironment;
    use verona_tools::context::{EnvironmentHandle, test_operation_id};

    use super::*;
    use crate::glob::tests::ONE_LEFT_OUT;
    #[cfg(unix)]
    use crate::{glob::tests::one_unread, visibility::tests::SPOILED};

    /// A temporary workspace, removed on drop.
    struct Workspace(tempfile::TempDir);

    impl Workspace {
        fn new() -> Self {
            Self(tempfile::tempdir().expect("create temp dir"))
        }

        fn path(&self) -> &Path {
            self.0.path()
        }

        fn write(&self, relative: &str, contents: impl AsRef<[u8]>) {
            let path = self.path().join(relative);
            fs::create_dir_all(path.parent().expect("has parent")).expect("create parent");
            fs::write(path, contents).expect("write file");
        }

        fn context(&self) -> ToolContext {
            let env: Arc<dyn Environment> =
                Arc::new(LocalEnvironment::new(self.path()).expect("local environment"));
            ToolContext::new(test_operation_id(1)).with_environment(EnvironmentHandle::new(env))
        }
    }

    /// A tool that does not depend on the machine's Git configuration.
    fn tool() -> GrepTool {
        GrepTool::with_config(hermetic_config())
    }

    fn hermetic_config() -> GrepConfig {
        GrepConfig {
            ignore: IgnoreOptions {
                git_global: false,
                ..IgnoreOptions::default()
            },
            ..GrepConfig::default()
        }
    }

    /// A small repository with ignore rules.
    fn sample_repo() -> Workspace {
        let dir = Workspace::new();
        fs::create_dir_all(dir.path().join(".git")).expect("create .git");
        dir.write(".gitignore", "target/\n*.log\n");
        dir.write(".veronaignore", "secrets/\n");
        dir.write(
            "src/main.rs",
            "fn main() {\n    let total = add(1, 2);\n    println!(\"{total}\");\n}\n",
        );
        dir.write(
            "src/lib.rs",
            "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n\npub fn sub(a: i32, b: i32) -> i32 {\n    a - b\n}\n",
        );
        dir.write("README.md", "# Demo\n\nCall add to add numbers.\n");
        dir.write("target/debug/out.rs", "fn add() {}\n");
        dir.write("build.log", "add failed\n");
        dir.write("secrets/key.txt", "add secret\n");
        dir.write(".hidden/notes.txt", "add hidden\n");
        dir
    }

    async fn run(tool: &GrepTool, dir: &Workspace, args: Value) -> ToolResult {
        match tool.call(&dir.context(), args).await {
            Ok(result) => result,
            Err(error) => error.into_result(),
        }
    }

    async fn text(tool: &GrepTool, dir: &Workspace, args: Value) -> String {
        let result = run(tool, dir, args).await;
        assert!(!result.is_error, "{}", result.joined_text());
        result.joined_text()
    }

    /// `text`, then the notice of a search whose walk met one hidden entry.
    fn with_one_left_out(text: &str) -> String {
        format!("{text}\n{ONE_LEFT_OUT}")
    }

    #[tokio::test]
    async fn structural_matches_count_lines_once_and_respect_filters_context_and_pages() {
        let repo = sample_repo();
        repo.write("secrets/blocked.py", "old(0)");
        repo.write("target/generated.py", "old(0)");
        repo.write("other.txt", "old(1)");
        repo.write(
            "a.pyi",
            "# first\nold(\n    value\n)\n# after\n\n# again\nold(a); old(b)\n",
        );
        let mut args = json!({"pattern":"old($A)", "structural":"python", "output_mode":"content", "context":1});
        assert_eq!(
            text(&tool(), &repo, args.clone()).await,
            with_one_left_out(
                "a.pyi\n1-# first\n2:old(\n3:    value\n4:)\n5-# after\n--\n7-# again\n8:old(a); old(b)"
            )
        );
        args["offset"] = json!(5);
        assert_eq!(
            text(&tool(), &repo, args.clone()).await,
            with_one_left_out("a.pyi\n7-# again\n8:old(a); old(b)")
        );
        args["offset"] = json!(0);
        args["output_mode"] = json!("count");
        assert!(
            text(&tool(), &repo, args.clone())
                .await
                .starts_with("a.pyi:4\n")
        );
        args["glob"] = json!("**/*.pyi");
        args["literal"] = json!(true);
        assert!(run(&tool(), &repo, args).await.is_error);
    }

    #[tokio::test]
    async fn files_with_matches_is_the_default_and_honors_ignore_rules() {
        let repo = sample_repo();
        let out = text(&tool(), &repo, json!({"pattern": "add"})).await;
        assert_eq!(out, with_one_left_out("README.md\nsrc/lib.rs\nsrc/main.rs"));
    }

    #[test]
    fn a_searched_line_without_a_number_is_an_error() {
        assert_eq!(searched_line(Some(1)).unwrap(), LineNumber::FIRST);
        for number in [None, Some(0)] {
            let error = searched_line(number).unwrap_err();
            assert_eq!(error.to_string(), "the searcher gave a line no number");
        }
    }

    #[tokio::test]
    async fn content_mode_shows_line_numbers_under_each_file() {
        let repo = sample_repo();
        let out = text(
            &tool(),
            &repo,
            json!({"pattern": r"fn \w+\(a", "output_mode": "content"}),
        )
        .await;
        assert_eq!(
            out,
            with_one_left_out(
                "src/lib.rs\n1:pub fn add(a: i32, b: i32) -> i32 {\n5:pub fn sub(a: i32, b: i32) -> i32 {"
            )
        );

        let out = text(
            &tool(),
            &repo,
            json!({"pattern": "add", "output_mode": "content", "path": "src"}),
        )
        .await;
        assert_eq!(
            out,
            "src/lib.rs\n1:pub fn add(a: i32, b: i32) -> i32 {\n\nsrc/main.rs\n2:    let total = add(1, 2);"
        );
    }

    #[tokio::test]
    async fn count_mode_counts_matching_lines() {
        let repo = sample_repo();
        let out = text(
            &tool(),
            &repo,
            json!({"pattern": "a", "output_mode": "count", "path": "src"}),
        )
        .await;
        assert_eq!(
            out,
            "src/lib.rs:4\nsrc/main.rs:3\n\n7 matching lines in 2 files."
        );
    }

    #[tokio::test]
    #[expect(
        clippy::let_underscore_must_use,
        reason = "fmt::Write for String cannot fail"
    )]
    async fn context_lines_and_group_breaks() {
        let dir = Workspace::new();
        let body = (1..=20).fold(String::new(), |mut body, n| {
            let _ = writeln!(body, "line {n}");
            body
        });
        dir.write("f.txt", body);
        let out = text(
            &tool(),
            &dir,
            json!({"pattern": "^line (3|4|15)$", "output_mode": "content", "context": 1}),
        )
        .await;
        assert_eq!(
            out,
            "f.txt\n2-line 2\n3:line 3\n4:line 4\n5-line 5\n--\n14-line 14\n15:line 15\n16-line 16"
        );

        let out = text(
            &tool(),
            &dir,
            json!({
                "pattern": "line 10$",
                "output_mode": "content",
                "context": 5,
                "context_before": 2,
                "context_after": 0,
            }),
        )
        .await;
        assert_eq!(out, "f.txt\n8-line 8\n9-line 9\n10:line 10");

        // Context only applies to content mode.
        let out = text(
            &tool(),
            &dir,
            json!({"pattern": "line 10$", "output_mode": "count", "context": 3}),
        )
        .await;
        assert_eq!(out, "f.txt:1\n\n1 matching line in 1 file.");
    }

    #[tokio::test]
    async fn multiline_matches_span_lines() {
        let dir = Workspace::new();
        dir.write("a.rs", "struct Foo {\n    a: u8,\n}\n\nstruct Bar;\n");
        let args = json!({"pattern": r"struct Foo \{.*?\}", "output_mode": "content"});
        let result = run(&tool(), &dir, args).await;
        assert_eq!(result.joined_text(), "No matches found.");

        let out = text(
            &tool(),
            &dir,
            json!({"pattern": r"struct Foo \{.*?\}", "output_mode": "content", "multiline": true}),
        )
        .await;
        assert_eq!(out, "a.rs\n1:struct Foo {\n2:    a: u8,\n3:}");

        // A literal newline needs multiline mode, and the error says so.
        let result = run(&tool(), &dir, json!({"pattern": "Foo \\{\\n"})).await;
        assert!(result.is_error);
        assert!(
            result.joined_text().contains("multiline"),
            "{}",
            result.joined_text()
        );
        let out = text(
            &tool(),
            &dir,
            json!({"pattern": "\\{\\n    a", "multiline": true}),
        )
        .await;
        assert_eq!(out, "a.rs");
    }

    #[tokio::test]
    async fn case_and_literal_options() {
        let dir = Workspace::new();
        dir.write("a.txt", "Hello (world)\nhello there\n");
        let out = text(
            &tool(),
            &dir,
            json!({"pattern": "hello", "output_mode": "count"}),
        )
        .await;
        assert!(out.starts_with("a.txt:1\n"), "{out}");
        let out = text(
            &tool(),
            &dir,
            json!({"pattern": "hello", "output_mode": "count", "case_insensitive": true}),
        )
        .await;
        assert!(out.starts_with("a.txt:2\n"), "{out}");

        let result = run(&tool(), &dir, json!({"pattern": "(world"})).await;
        assert!(result.is_error);
        let message = result.joined_text();
        assert!(
            message.starts_with("Invalid arguments: `pattern`"),
            "{message}"
        );
        assert!(message.contains("`literal`"), "{message}");
        let out = text(
            &tool(),
            &dir,
            json!({"pattern": "(world)", "literal": true, "output_mode": "content"}),
        )
        .await;
        assert_eq!(out, "a.txt\n1:Hello (world)");
    }

    #[tokio::test]
    async fn type_and_glob_filters() {
        let repo = sample_repo();
        let out = text(&tool(), &repo, json!({"pattern": "add", "type": "rust"})).await;
        assert_eq!(out, with_one_left_out("src/lib.rs\nsrc/main.rs"));
        let out = text(
            &tool(),
            &repo,
            json!({"pattern": "add", "type": "markdown"}),
        )
        .await;
        assert_eq!(out, with_one_left_out("README.md"));
        let out = text(&tool(), &repo, json!({"pattern": "add", "glob": "*.md"})).await;
        assert_eq!(out, with_one_left_out("README.md"));
        let out = text(&tool(), &repo, json!({"pattern": "add", "glob": "!*.md"})).await;
        assert_eq!(out, with_one_left_out("src/lib.rs\nsrc/main.rs"));
        let out = text(
            &tool(),
            &repo,
            json!({"pattern": "add", "glob": "src/**/m*.rs"}),
        )
        .await;
        assert_eq!(out, with_one_left_out("src/main.rs"));
        // Globs are relative to the search path.
        let out = text(
            &tool(),
            &repo,
            json!({"pattern": "add", "path": "src", "glob": "lib.*"}),
        )
        .await;
        assert_eq!(out, "src/lib.rs");

        let result = run(&tool(), &repo, json!({"pattern": "add", "type": "rs"})).await;
        assert!(result.is_error);
        assert!(
            result.joined_text().contains("Did you mean: rust"),
            "{}",
            result.joined_text()
        );
        let result = run(&tool(), &repo, json!({"pattern": "add", "glob": "{a,b"})).await;
        assert!(result.is_error);
        assert!(
            result.joined_text().contains("`glob`"),
            "{}",
            result.joined_text()
        );
    }

    #[tokio::test]
    async fn limit_offset_and_truncation_notice() {
        let dir = Workspace::new();
        for n in 0..5 {
            dir.write(&format!("f{n}.txt"), "needle\n");
        }
        let result = run(&tool(), &dir, json!({"pattern": "needle", "limit": 2})).await;
        assert_eq!(
            result.joined_text(),
            "f0.txt\nf1.txt\n[Showing files 1–2, and more exist. Pass `offset: 2` for the next page, or narrow the search with `path`, `glob` or `type`.]"
        );
        let structured = result.structured.expect("structured");
        assert_eq!(structured["truncated"], json!(true));
        assert_eq!(structured["next_offset"], json!(2));

        let out = text(
            &tool(),
            &dir,
            json!({"pattern": "needle", "limit": 2, "offset": 2}),
        )
        .await;
        assert!(
            out.starts_with("f2.txt\nf3.txt\n[Showing files 3–4"),
            "{out}"
        );

        // The last page has no notice.
        let result = run(
            &tool(),
            &dir,
            json!({"pattern": "needle", "limit": 2, "offset": 4}),
        )
        .await;
        assert_eq!(result.joined_text(), "f4.txt");
        assert_eq!(
            result.structured.expect("structured")["truncated"],
            json!(false)
        );

        // An offset past the end says how many results there were.
        let out = text(&tool(), &dir, json!({"pattern": "needle", "offset": 9})).await;
        assert_eq!(
            out,
            "No results after offset 9: the search found 5 files in all."
        );

        // In content mode the limit counts lines.
        let out = text(
            &tool(),
            &dir,
            json!({"pattern": "needle", "output_mode": "content", "limit": 3}),
        )
        .await;
        assert_eq!(
            out,
            "f0.txt\n1:needle\n\nf1.txt\n1:needle\n\nf2.txt\n1:needle\n[Showing lines 1–3, and more exist. Pass `offset: 3` for the next page, or narrow the search with `path`, `glob` or `type`.]"
        );
    }

    #[tokio::test]
    #[expect(
        clippy::let_underscore_must_use,
        reason = "fmt::Write for String cannot fail"
    )]
    async fn byte_cap_and_long_lines() {
        let dir = Workspace::new();
        let body = (0..100).fold(String::new(), |mut body, n| {
            let _ = writeln!(body, "match {n:03} {}", "x".repeat(80));
            body
        });
        dir.write("big.txt", body);
        dir.write("wide.txt", format!("match {}\n", "y".repeat(1_000)));
        let config = GrepConfig {
            max_output_bytes: ByteSize::new(1024),
            max_line_chars: 100,
            ..hermetic_config()
        };
        let tool = GrepTool::with_config(config);
        let result = run(
            &tool,
            &dir,
            json!({"pattern": "match", "output_mode": "content", "limit": 1000}),
        )
        .await;
        let out = result.joined_text();
        let (body, notice) = out.rsplit_once('\n').expect("a notice line");
        assert!(body.len() <= 1024, "{} bytes", body.len());
        assert!(
            notice.starts_with(
                "[Showing lines 1–10, cut at the 1 KiB output cap; more exist. Pass `offset: 10`"
            ),
            "{notice}"
        );

        let out = text(
            &tool,
            &dir,
            json!({"pattern": "match", "output_mode": "content", "path": "wide.txt"}),
        )
        .await;
        let expected = format!(
            "wide.txt\n1:match {}… [906 more characters]",
            "y".repeat(94)
        );
        assert_eq!(out, expected);
    }

    #[tokio::test]
    async fn content_cuts_at_scalar_boundaries_after_removing_crlf() {
        let dir = Workspace::new();
        dir.write("f.txt", "é🙂\r\né🙂a\r\nb界é🙂\r\n");
        let tool = GrepTool::with_config(GrepConfig {
            max_line_chars: 2,
            ..hermetic_config()
        });
        let out = text(
            &tool,
            &dir,
            json!({"pattern": ".", "output_mode": "content"}),
        )
        .await;
        assert_eq!(
            out,
            "f.txt\n1:é🙂\n2:é🙂… [1 more characters]\n3:b界… [2 more characters]"
        );
    }

    #[tokio::test]
    #[expect(
        clippy::let_underscore_must_use,
        reason = "fmt::Write for String cannot fail"
    )]
    async fn byte_caps_that_are_not_whole_kib_are_stated_exactly() {
        let dir = Workspace::new();
        let body = (0..100).fold(String::new(), |mut body, n| {
            let _ = writeln!(body, "match {n:03} {}", "x".repeat(80));
            body
        });
        dir.write("big.txt", body);
        let tool = GrepTool::with_config(GrepConfig {
            max_output_bytes: ByteSize::new(1000),
            max_multiline_file_bytes: ByteSize::new(1500),
            ..hermetic_config()
        });
        assert!(
            tool.description()
                .contains("and at most 1000 bytes. When more exist"),
            "{}",
            tool.description()
        );

        let out = run(
            &tool,
            &dir,
            json!({"pattern": "match", "output_mode": "content", "limit": 1000}),
        )
        .await
        .joined_text();
        let (body, notice) = out.rsplit_once('\n').expect("a notice line");
        assert!(body.len() <= 1000, "{} bytes", body.len());
        assert!(
            notice.starts_with(
                "[Showing lines 1–10, cut at the 1000 bytes output cap; more exist. Pass \
                 `offset: 10`"
            ),
            "{notice}"
        );

        let out = run(&tool, &dir, json!({"pattern": "match", "multiline": true}))
            .await
            .joined_text();
        assert!(
            out.ends_with("[Skipped 1 file over 1500 bytes, too large for a multiline search.]"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn binary_files_are_skipped_and_other_encodings_are_searched() {
        let dir = Workspace::new();
        dir.write("blob.bin", b"needle\x00\x01\x02\x03needle");
        let utf16: Vec<u8> = "first line\nneedle here\n"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        dir.write("wide.txt", &utf16);
        let mut bom = vec![0xFF, 0xFE];
        bom.extend_from_slice(&utf16);
        dir.write("wide-bom.txt", &bom);
        let (latin1, _, _) = encoding_rs::WINDOWS_1252.encode("café needle\n");
        dir.write("latin1.txt", latin1);

        let out = text(
            &tool(),
            &dir,
            json!({"pattern": "needle", "output_mode": "content"}),
        )
        .await;
        assert_eq!(
            out,
            "latin1.txt\n1:café needle\n\nwide-bom.txt\n2:needle here\n\nwide.txt\n2:needle here\n[Skipped 1 binary file.]"
        );

        // Binary data past the first buffer stops the search in that file,
        // keeping the matches found before it.
        let mut late = "needle\n".repeat(20_000).into_bytes();
        late.extend_from_slice(b"\x00\x00\x00needle\n");
        dir.write("late.dat", &late);
        let out = text(
            &tool(),
            &dir,
            json!({"pattern": "needle", "output_mode": "count", "path": "late.dat"}),
        )
        .await;
        assert!(out.starts_with("late.dat:"), "{out}");
        assert!(
            out.contains("[Stopped partway through 1 file at binary data"),
            "{out}"
        );
        // A file whose binary data shows up before any match is skipped.
        let mut early = "x\n".repeat(10).into_bytes();
        early.extend_from_slice(b"\x00needle\n");
        early.extend_from_slice(&"y\n".repeat(10_000).into_bytes());
        dir.write("early.dat", &early);
        let out = text(
            &tool(),
            &dir,
            json!({"pattern": "needle", "path": "early.dat"}),
        )
        .await;
        assert_eq!(out, "No matches found.\n[Skipped 1 binary file.]");
    }

    #[tokio::test]
    async fn single_files_and_explicit_ignored_paths() {
        let repo = sample_repo();
        // A path given by name is searched even when `.gitignore` excludes it.
        let out = text(
            &tool(),
            &repo,
            json!({"pattern": "add", "path": "build.log"}),
        )
        .await;
        assert_eq!(out, "build.log");
        let out = text(&tool(), &repo, json!({"pattern": "add", "path": "target"})).await;
        assert_eq!(out, "target/debug/out.rs");
        // Filters do not apply to a file given by name.
        let out = text(
            &tool(),
            &repo,
            json!({"pattern": "add", "path": "src/lib.rs", "type": "py"}),
        )
        .await;
        assert_eq!(out, "src/lib.rs");

        // What the model may not see is a hard boundary, which a glob that
        // names the excluded files does not cross. The notice is the same
        // whatever the glob names.
        for glob in ["*.txt", "secrets/**", "**/key.txt", "nothing"] {
            let args = json!({"pattern": "secret", "glob": glob});
            let out = text(&tool(), &repo, args).await;
            assert_eq!(out, with_one_left_out("No matches found."), "{glob}");
        }
        repo.write(".veronaignore", "secrets/\n*.md\n");
        let out = text(&tool(), &repo, json!({"pattern": "add", "glob": "*.md"})).await;
        assert_eq!(
            out,
            "No matches found.\n[Left out 2 entries that a .veronaignore file excludes.]"
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("secrets", repo.path().join("door")).expect("link");
            std::os::unix::fs::symlink("secrets/key.txt", repo.path().join("alias")).expect("link");
        }
        let mut refused = vec!["secrets", "secrets/key.txt", "src/../secrets/key.txt"];
        if cfg!(unix) {
            refused.extend(["door", "door/key.txt", "alias"]);
        }
        for path in refused {
            let result = run(&tool(), &repo, json!({"pattern": "add", "path": path})).await;
            assert!(result.is_error, "{path}");
            assert!(
                result.joined_text().starts_with("Permission denied:"),
                "{}",
                result.joined_text()
            );
        }
    }

    /// A search goes on past an unreadable ignore file below its start, and
    /// shows no match in that directory.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unreadable_ignore_file_leaves_out_its_directory() {
        for (problem, spoil) in SPOILED {
            let repo = sample_repo();
            repo.write("docs/deep/key.txt", "add\n");
            spoil(&repo.path().join("docs/.veronaignore"));
            let result = run(&tool(), &repo, json!({"pattern": "add"})).await;
            assert_eq!(
                result.joined_text(),
                format!(
                    "README.md\nsrc/lib.rs\nsrc/main.rs\n{ONE_LEFT_OUT}\n{}",
                    one_unread("docs/.veronaignore", problem)
                )
            );
            let structured = result.structured.expect("structured");
            assert_eq!(structured["errors"], 0);
            for path in ["docs", "docs/deep", "docs/deep/key.txt"] {
                let result = run(&tool(), &repo, json!({"pattern": "add", "path": path})).await;
                let text = result.joined_text();
                assert!(result.is_error, "{text}");
                assert!(
                    text.starts_with(&format!("Permission denied: `{path}` cannot be checked")),
                    "{text}"
                );
            }
        }
    }

    /// A link out of the workspace is named as the model sees it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_link_out_of_the_workspace_is_refused_by_its_display_path() {
        let repo = sample_repo();
        let outside = tempfile::tempdir().expect("directory");
        let target = outside.path().canonicalize().expect("canonical");
        std::os::unix::fs::symlink(&target, repo.path().join("src/out")).expect("link");
        let result = run(&tool(), &repo, json!({"pattern": "x", "path": "src/out"})).await;
        assert_eq!(
            result.joined_text(),
            format!(
                "Permission denied: `src/out` leads to `{}`, outside the environment's roots",
                target.display()
            )
        );
    }

    #[tokio::test]
    async fn bad_paths_and_arguments() {
        let repo = sample_repo();
        let result = run(
            &tool(),
            &repo,
            json!({"pattern": "add", "path": "src/missing"}),
        )
        .await;
        assert!(result.is_error);
        assert_eq!(result.joined_text(), "`src/missing` does not exist.");

        let result = run(&tool(), &repo, json!({"pattern": "add", "path": "../.."})).await;
        assert!(result.is_error);
        assert!(result.joined_text().starts_with("Permission denied:"));

        let result = run(
            &tool(),
            &repo,
            json!({"pattern": "add", "bogus_field": true}),
        )
        .await;
        assert!(result.is_error);
        assert!(result.joined_text().starts_with("Invalid arguments:"));

        let result = run(&tool(), &repo, json!({"path": "src"})).await;
        assert!(result.is_error);

        let result = tool()
            .call(
                &ToolContext::new(test_operation_id(1)),
                json!({"pattern": "add"}),
            )
            .await
            .expect_err("needs an environment");
        assert!(matches!(result, ToolError::Failed { .. }));
    }

    #[tokio::test]
    async fn cancellation_stops_the_search() {
        let repo = sample_repo();
        let ctx = repo.context();
        ctx.cancellation().cancel();
        let error = tool()
            .call(&ctx, json!({"pattern": "add"}))
            .await
            .expect_err("cancelled");
        assert_eq!(error, ToolError::Cancelled);
    }

    #[test]
    fn definition_describes_a_read_only_tool() {
        let tool = GrepTool::new();
        let definition = tool.definition();
        assert_eq!(definition.name.as_str(), "grep");
        assert_eq!(
            definition.meta,
            ToolMeta::read_only().with_files(FileAccess::Walk)
        );
        assert_eq!(definition.input_schema["required"], json!(["pattern"]));
        assert!(definition.description.contains("default 200"));
        // Tool descriptions are frozen into session preambles, so the
        // default cap reads as it always has.
        assert!(
            definition
                .description
                .contains("and at most 32 KiB. When more exist")
        );
        let modes = definition.input_schema["properties"]["output_mode"]["enum"].clone();
        let modes: Vec<OutputMode> = serde_json::from_value(modes).expect("modes parse");
        assert_eq!(
            modes,
            [
                OutputMode::FilesWithMatches,
                OutputMode::Content,
                OutputMode::Count
            ]
        );
        assert_eq!(OutputMode::Count.to_string(), "count");
    }

    #[test]
    fn partial_utf8_is_trimmed() {
        let bytes = "aé".as_bytes();
        assert_eq!(trim_partial_utf8(&bytes[..2]), b"a");
        assert_eq!(trim_partial_utf8(bytes), bytes);
        assert_eq!(trim_partial_utf8(b"a\xff"), b"a\xff");
    }
}
