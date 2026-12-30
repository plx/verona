//! The read tool: text files as numbered lines the model can cite and edit
//! against.
//!
//! Owned by #80 (Read tool).
//!
//! [`ReadTool`] reads one file through the call's execution environment,
//! decodes it with [`crate::text::decode`], and returns its lines, each
//! prefixed with its line number and a tab. An optional `offset` and
//! `limit` select a range of lines. Output is capped three ways, by
//! [`ReadLimits`]: a number of lines per call, a number of bytes per call,
//! and a number of characters per line. Whenever anything is cut, a notice
//! at the end of the output says what and how to read the rest. The notice
//! about shortened lines and the structured `lines_cut` count cover only
//! lines shown on this page.
//!
//! Each successful read is recorded in a shared
//! [`FileStateTracker`], so that the tools
//! that change files can refuse to edit a file the model has not seen as it
//! is now.
//!
//! Raster images return a bounded native image preview (#201). PDFs can be
//! read by page and Jupyter notebooks by cell (#227).
//!
//! A path that the model may not see is refused as soon as it is resolved,
//! through [`PathVisibility::refuse`], so the refusal does not reveal whether
//! the file exists. The same check covers every hop of symbolic-link
//! resolution, so a link that leads to a hidden file, or through one, is
//! refused too. A missing file's suggestions leave out hidden files (#745) and
//! those that the call's [read filter](ToolContext::read_filter) refuses.
//!
//! The tool expects the call's environment to be an
//! `Arc<dyn verona_exec::env::Environment>`, wrapped in an
//! [`EnvironmentHandle`](verona_tools::context::EnvironmentHandle).

mod matches;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use verona_exec::env::{EnvError, Environment, FileKind, Metadata, ResolvedPath, Roots};
use verona_tools::context::ToolContext;
use verona_tools::meta::{FileAccess, ToolMeta};
use verona_tools::result::{ClientRendering, ToolError, ToolResult};
use verona_tools::tool::Tool;
use verona_types::links::Hop;
use verona_types::{BuiltinTool, ByteSize, LineNumber, ZeroLineNumber};

use crate::detect::{BinaryCategory, FileLimits};
use crate::state::{FileSnapshot, FileStateTracker, ReadRange};
use crate::text::{self, DecodeError, Decoded};
use crate::visibility::{AgentAccess, PathVisibility, link_hops};
use crate::{documents, image};

/// The default for [`ReadLimits::max_lines`]: 2000 lines per call.
pub const DEFAULT_MAX_LINES: usize = 2000;

/// The default for [`ReadLimits::max_bytes`]: 100 KiB of output per call,
/// roughly 25,000 tokens.
pub const DEFAULT_MAX_BYTES: ByteSize = ByteSize::from_kib(100);

/// The default for [`ReadLimits::max_line_chars`]: 2000 characters per line.
pub const DEFAULT_MAX_LINE_CHARS: usize = 2000;

/// Caps on what one call of the read tool returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ReadLimits {
    /// The most lines one call returns. A larger `limit` is lowered to this.
    pub max_lines: usize,
    /// The most output one call returns, counting line-number prefixes.
    /// Output stops before the line that would pass the cap, but always
    /// includes at least one line.
    pub max_bytes: ByteSize,
    /// The most characters shown of one line. Longer lines are cut and
    /// marked.
    pub max_line_chars: usize,
    /// The largest file the tool loads at all.
    pub file: FileLimits,
}

impl Default for ReadLimits {
    fn default() -> Self {
        Self {
            max_lines: DEFAULT_MAX_LINES,
            max_bytes: DEFAULT_MAX_BYTES,
            max_line_chars: DEFAULT_MAX_LINE_CHARS,
            file: FileLimits::default(),
        }
    }
}

/// The read tool.
///
/// It needs the file state tracker that the editing tools consult, so that
/// what it reads counts as seen. Share one tracker, behind an `Arc`, between
/// every file tool of a session.
///
/// ```
/// use std::sync::Arc;
///
/// use verona_tools::tool::Tool;
/// use verona_tools_fs::read::{ReadLimits, ReadTool};
/// use verona_tools_fs::state::FileStateTracker;
///
/// let tracker = Arc::new(FileStateTracker::new());
/// let tool = ReadTool::new(Arc::clone(&tracker)).with_limits(ReadLimits {
///     max_lines: 500,
///     ..ReadLimits::default()
/// });
/// assert_eq!(tool.name(), "read");
/// assert!(tool.meta().read_only);
/// assert!(tool.description().contains("500 lines"));
/// ```
#[derive(Debug)]
pub struct ReadTool {
    tracker: Arc<FileStateTracker>,
    limits: ReadLimits,
    visibility: PathVisibility,
    description: String,
}

impl ReadTool {
    /// A read tool with the default limits that records reads in `tracker`.
    #[must_use]
    pub fn new(tracker: Arc<FileStateTracker>) -> Self {
        let limits = ReadLimits::default();
        let visibility = PathVisibility::default();
        Self {
            tracker,
            limits,
            description: describe(&limits, &visibility),
            visibility,
        }
    }

    /// Uses these limits. Limits of zero are raised to one.
    #[must_use]
    pub fn with_limits(mut self, limits: ReadLimits) -> Self {
        self.limits = ReadLimits {
            max_lines: limits.max_lines.max(1),
            max_bytes: limits.max_bytes.max(ByteSize::new(1)),
            max_line_chars: limits.max_line_chars.max(1),
            file: limits.file,
        };
        self.description = describe(&self.limits, &self.visibility);
        self
    }

    /// Asks this filter which paths are off limits, the one that every tool
    /// of the session shares.
    #[must_use]
    pub fn with_visibility(mut self, visibility: PathVisibility) -> Self {
        self.description = describe(&self.limits, &visibility);
        self.visibility = visibility;
        self
    }

    /// The limits in use.
    #[must_use]
    pub const fn limits(&self) -> &ReadLimits {
        &self.limits
    }

    /// The tracker reads are recorded in.
    #[must_use]
    pub const fn tracker(&self) -> &Arc<FileStateTracker> {
        &self.tracker
    }
}

/// Writes the tool description for the model, with the limits filled in.
#[expect(
    clippy::let_underscore_must_use,
    reason = "fmt::Write for String cannot fail"
)]
fn describe(limits: &ReadLimits, visibility: &PathVisibility) -> String {
    let mut description = format!(
        "Reads a text file and returns its lines. Each line starts with its line number and a \
         tab. That prefix is not part of the file: leave it out when you quote the file, for \
         example in an edit.\n\
         \n\
         - `path` is relative to the workspace root, or an absolute path inside the workspace.\n\
         - By default the tool returns up to {max_lines} lines from the start of the file. For \
         a longer file, pass `offset` (the first line to return, counting from 1) and `limit` \
         (how many lines to return) to read the part you need.\n\
         - One call returns at most {max_lines} lines and {max_bytes} of output, and lines \
         longer than {max_line_chars} characters are cut. When anything is left out, a notice \
         at the end says what, and which `offset` to continue from.\n\
         - Read a file before you edit it, and read it again if it may have changed since.\n\
         - To find something in a large file, search for it first and then read the lines \
         around it, rather than reading the whole file.\n\
         - This tool reads files only. List a directory to see what it contains. Raster images return a native image block. \
         For PDFs, offset and limit select pages (up to 100 per call). For Jupyter notebooks, \
         they select cells in file order, including recorded outputs.\n\
         - You can read several files at once by making several calls in parallel.",
        max_lines = limits.max_lines,
        max_bytes = limits.max_bytes,
        max_line_chars = limits.max_line_chars,
    );
    if let Some(note) = visibility.note("read") {
        let _ = write!(description, "\n- {note}");
    }
    description
}

/// The arguments the model sends, as it sends them. [`Request::new`] checks
/// `offset` and `limit` once every argument has parsed, so a call that also
/// lacks `path` or has an unknown argument hears about that first.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    path: String,
    /// The first line, PDF page or notebook cell to return, counting from
    /// 1. Zero is refused.
    #[serde(default)]
    offset: Option<u64>,
    /// How many lines, pages or cells to return: a count, not a line
    /// number. Zero is refused.
    #[serde(default)]
    limit: Option<u64>,
}

#[async_trait]
impl Tool for ReadTool {
    fn name(&self) -> &str {
        BuiltinTool::Read.name()
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "The file to read, relative to the workspace root or absolute.",
                },
                "offset": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "The first line, PDF page or notebook cell to return, counting from 1. Defaults to 1.",
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "description": format!(
                        "How many lines, pages or cells to return. The line and cell cap is {}. The PDF page cap is 100.",
                        self.limits.max_lines
                    ),
                },
            },
            "required": ["path"],
            "additionalProperties": false,
        })
    }

    fn output_schema(&self) -> Option<Value> {
        let text = json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "The resolved absolute path of the file.",
                },
                "total_lines": {
                    "type": "integer",
                    "description": "How many lines the file has.",
                },
                "first_line": {
                    "type": "integer",
                    "description": "The number of the first line returned, counting from 1.",
                },
                "lines_returned": {
                    "type": "integer",
                    "description": "How many lines were returned.",
                },
                "lines_cut": {
                    "type": "integer",
                    "description": "How many returned lines were cut for length.",
                },
                "complete": {
                    "type": "boolean",
                    "description": "Whether the whole file was returned uncut.",
                },
                "encoding": {
                    "type": "string",
                    "description": "The detected character encoding, such as UTF-8.",
                },
                "lossy": {
                    "type": "boolean",
                    "description": "Whether some bytes could not be decoded.",
                },
            },
            "required": [
                "path",
                "total_lines",
                "first_line",
                "lines_returned",
                "lines_cut",
                "complete",
                "encoding",
                "lossy",
            ],
            "additionalProperties": false,
        });
        Some(json!({"oneOf":[text,image::output_schema(),documents::schema()]}))
    }

    fn meta(&self) -> ToolMeta {
        ToolMeta::read_only().with_files(FileAccess::Read)
    }

    fn missing_path_text(&self, given: &str, _displayed: &str) -> Option<String> {
        Some(missing(given))
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        ctx.check_cancelled()?;
        let args: ReadArgs = serde_json::from_value(args)
            .map_err(|error| ToolError::invalid_arguments(error.to_string()))?;
        let request = Request::new(&args, &self.limits)?;
        let env = ctx.environment_as::<Arc<dyn Environment>>()?;
        self.read(ctx, env.as_ref(), &args.path, request).await
    }
}

/// The lines a call asks for, after defaults and caps.
#[derive(Clone, Copy, Debug)]
struct Request {
    /// The first line, PDF page or notebook cell. Pages and cells count
    /// from 1 as lines do.
    offset: LineNumber,
    /// How many lines, at most: a count of at least 1.
    limit: usize,
}

impl Request {
    fn new(args: &ReadArgs, limits: &ReadLimits) -> Result<Self, ToolError> {
        let offset = match args.offset {
            None => LineNumber::FIRST,
            Some(offset) => LineNumber::new(offset).map_err(|ZeroLineNumber| {
                ToolError::invalid_arguments(
                    "`offset` counts lines from 1, so it must be at least 1",
                )
            })?,
        };
        let limit = match args.limit {
            None => limits.max_lines,
            Some(0) => {
                return Err(ToolError::invalid_arguments("`limit` must be at least 1"));
            }
            Some(limit) => usize::try_from(limit)
                .unwrap_or(usize::MAX)
                .min(limits.max_lines),
        };
        Ok(Self { offset, limit })
    }

    /// The offset as a `usize`. A file in memory has fewer than `usize::MAX`
    /// lines, so an offset too large for `usize` becomes `usize::MAX`, which
    /// is past the end of any file just as the offset is.
    fn offset_usize(self) -> usize {
        usize::try_from(self.offset.get()).unwrap_or(usize::MAX)
    }
}

/// The common path policy for all read modes, before selecting any decoder.
enum Open {
    File(ResolvedPath, Metadata),
    Response(ToolResult),
}

/// A file loaded and decoded, ready to be paged.
struct Loaded {
    /// The resolved path, the tracker's key.
    path: ResolvedPath,
    /// The whole file's bytes.
    bytes: Vec<u8>,
    /// The modification time reported before the read.
    modified: Option<SystemTime>,
    /// The decoded text.
    decoded: Decoded,
}

/// What came of loading a file: the file, or a result to return instead.
enum Load {
    Document(documents::Input),
    Loaded(Box<Loaded>),
    Response(ToolResult),
}

impl ReadTool {
    #[expect(
        clippy::let_underscore_must_use,
        reason = "fmt::Write for String cannot fail"
    )]
    async fn read(
        &self,
        ctx: &ToolContext,
        env: &dyn Environment,
        shown: &str,
        request: Request,
    ) -> Result<ToolResult, ToolError> {
        let loaded = match self.load(ctx, env, shown, false).await? {
            Load::Document(document) => {
                return document
                    .render(
                        ctx,
                        request.offset_usize(),
                        request.limit,
                        self.limits.max_bytes,
                        &self.tracker,
                    )
                    .await;
            }
            Load::Loaded(loaded) => loaded,
            Load::Response(result) => return Ok(result),
        };
        let Loaded {
            path,
            bytes,
            modified,
            decoded,
        } = *loaded;

        let normalized = decoded.normalized();
        // Count every line but keep only the requested ones, so a file of
        // many short lines does not need an index of the whole file.
        let offset = request.offset_usize();
        let start = offset - 1;
        let mut total = 0;
        let mut selected = Vec::new();
        for line in normalized.split_terminator('\n') {
            if total >= start && selected.len() < request.limit {
                selected.push(line);
            }
            total += 1;
        }
        if total > 0 && offset > total {
            return Ok(ToolResult::error(format!(
                "{shown} has {total} {}, so offset {} is past the end. Use an offset from 1 to \
                 {total}.",
                plural(total, "line", "lines"),
                offset,
            )));
        }

        let mut page = Page::render(&selected, request.offset, &self.limits);
        let complete = page.is_complete(total);
        let range = if complete {
            ReadRange::Full
        } else {
            ReadRange::Lines {
                first: page.first,
                count: page.count,
            }
        };
        self.tracker
            .record_read(&path, FileSnapshot::new(&bytes, modified), range);

        let encoding = decoded.format.encoding;
        let mut notices = page.notices(shown, total, request, &self.limits);
        if !encoding.is_utf8() {
            notices.push(format!("The file is encoded as {encoding}."));
        }
        if decoded.lossy {
            notices.push(format!(
                "Some bytes are not valid {encoding} and are shown as \u{FFFD}. Changing this \
                 file would rewrite those bytes."
            ));
        }
        let mut output = std::mem::take(&mut page.text);
        for notice in &notices {
            if !output.is_empty() {
                output.push('\n');
            }
            let _ = write!(output, "[{notice}]");
        }

        Ok(ToolResult::text(output)
            .with_structured(json!({
                "path": path.display().to_string(),
                "total_lines": total,
                "first_line": page.first,
                "lines_returned": page.count,
                "lines_cut": page.lines_cut,
                "complete": complete,
                "encoding": encoding.name(),
                "lossy": decoded.lossy,
            }))
            .with_rendering(ClientRendering::Text {
                text: page.summary(shown, total),
            }))
    }

    pub(crate) async fn view_image(
        &self,
        ctx: &ToolContext,
        shown: &str,
    ) -> Result<ToolResult, ToolError> {
        ctx.check_cancelled()?;
        let env = ctx.environment_as::<Arc<dyn Environment>>()?;
        match self.load(ctx, env.as_ref(), shown, true).await? {
            Load::Response(result) => Ok(result),
            Load::Loaded(_) | Load::Document(_) => {
                Err(ToolError::failed("expected a raster image"))
            }
        }
    }

    async fn open(
        &self,
        ctx: &ToolContext,
        env: &dyn Environment,
        shown: &str,
    ) -> Result<Open, ToolError> {
        if shown.is_empty() {
            return Err(ToolError::invalid_arguments("`path` cannot be empty"));
        }
        let refuse = |result| Ok(Open::Response(result));
        let path = match env.resolve(Path::new(shown)) {
            Ok(path) => path,
            Err(error) => return refuse(env_error_result(env.roots(), shown, error)),
        };
        self.visibility
            .refuse(env, &path, false, shown, AgentAccess::Read)
            .await?;
        let metadata = match env.metadata(&path).await {
            Ok(metadata) => metadata,
            Err(EnvError::NotFound { .. }) => {
                return refuse(not_found(ctx, env, &self.visibility, shown, &path).await);
            }
            Err(error) => return refuse(env_error_result(env.roots(), shown, error)),
        };
        match metadata.kind {
            FileKind::File | FileKind::Symlink => {}
            FileKind::Dir => {
                // A rule that ends in `/` matches directories only.
                self.visibility
                    .refuse(env, &path, true, shown, AgentAccess::Read)
                    .await?;
                return refuse(is_a_directory(shown));
            }
            FileKind::Other => {
                return refuse(ToolResult::error(format!(
                    "{shown} is not a regular file (it may be a socket, pipe or device), so it \
                     cannot be read."
                )));
            }
        }
        Ok(Open::File(path, metadata))
    }

    /// Resolves, checks, reads and decodes the file, or explains why not.
    async fn load(
        &self,
        ctx: &ToolContext,
        env: &dyn Environment,
        shown: &str,
        image_only: bool,
    ) -> Result<Load, ToolError> {
        let refuse = |result| Ok(Load::Response(result));
        let (path, metadata) = match self.open(ctx, env, shown).await? {
            Open::File(path, metadata) => (path, metadata),
            Open::Response(result) => return refuse(result),
        };
        // For the client, which did not see how the model wrote the path.
        let display = env.roots().display(&path);
        let prefix = if !image_only
            && self.limits.file.check(ByteSize::new(metadata.len)).is_err()
            && metadata.len <= image::MAX_SOURCE_BYTES as u64
        {
            env.read_prefix(&path, 32).await.unwrap_or_default()
        } else {
            Vec::new()
        };
        if image_only || image::image_extension(&path) || image::recognized(&prefix) {
            let bytes = image::read_bytes(env, &path, metadata.len).await?;
            return Ok(Load::Response(
                image::render(ctx, path, &display, bytes, metadata.modified, &self.tracker).await?,
            ));
        }
        if let Some(kind) = documents::Kind::identify(&path, &prefix) {
            let bytes = documents::read_bytes(env, &path, metadata.len).await?;
            return Ok(Load::Document(documents::Input {
                kind,
                path,
                shown: display,
                bytes,
                modified: metadata.modified,
            }));
        }
        if let Err(too_large) = self.limits.file.check(ByteSize::new(metadata.len)) {
            return refuse(ToolResult::error(format!(
                "{shown} cannot be read: {too_large}. Search it for what you need instead, or \
                 use a shell command to look at part of it."
            )));
        }

        ctx.check_cancelled()?;
        let bytes = match env.read(&path).await {
            Ok(bytes) => bytes,
            Err(EnvError::NotFound { .. }) => {
                return refuse(not_found(ctx, env, &self.visibility, shown, &path).await);
            }
            Err(error) => return refuse(env_error_result(env.roots(), shown, error)),
        };
        ctx.check_cancelled()?;

        if let Some(kind) = documents::Kind::identify(&path, &bytes) {
            return Ok(Load::Document(documents::Input {
                kind,
                path,
                shown: display,
                bytes,
                modified: metadata.modified,
            }));
        }
        if image::recognized(&bytes) {
            return Ok(Load::Response(
                image::render(ctx, path, &display, bytes, metadata.modified, &self.tracker).await?,
            ));
        }
        Ok(decode_text(shown, path, bytes, metadata.modified))
    }
}

fn decode_text(
    shown: &str,
    path: ResolvedPath,
    bytes: Vec<u8>,
    modified: Option<SystemTime>,
) -> Load {
    let decoded = match text::decode(&bytes) {
        Ok(decoded) => decoded,
        Err(DecodeError::Binary(info)) => {
            return Load::Response(match info.category {
                BinaryCategory::Image => {
                    ToolResult::error(format!("{shown} uses an unsupported raster image format."))
                }
                BinaryCategory::Pdf => {
                    ToolResult::error(format!("{shown} has an invalid PDF header."))
                }
                _ => ToolResult::error(format!(
                    "{shown} is a binary file ({info}), not text, so it cannot be read. \
                         Use a shell command that understands this format if you need to \
                         inspect it."
                )),
            });
        }
        Err(error) => {
            return Load::Response(ToolResult::error(format!(
                "{shown} cannot be read: {error}."
            )));
        }
    };
    Load::Loaded(Box::new(Loaded {
        path,
        bytes,
        modified,
        decoded,
    }))
}

/// The formatted lines of one read.
#[derive(Debug)]
struct Page {
    /// The numbered lines, each ending in a newline except the last.
    text: String,
    /// The first line.
    first: LineNumber,
    /// How many lines were returned.
    count: usize,
    /// How many of them were cut for length.
    lines_cut: usize,
    /// Whether the byte cap ended the page early.
    stopped_at_bytes: bool,
}

impl Page {
    /// Formats `selected`, the requested lines starting at line `first`,
    /// within the caps.
    #[expect(
        clippy::let_underscore_must_use,
        reason = "fmt::Write for String cannot fail"
    )]
    fn render(selected: &[&str], first: LineNumber, limits: &ReadLimits) -> Self {
        let end = first.saturating_add(selected.len() as u64);
        let width = digits(end.get() - 1);

        let mut page = Self {
            text: String::new(),
            first,
            count: 0,
            lines_cut: 0,
            stopped_at_bytes: false,
        };
        let mut line_text = String::new();
        for (index, line) in selected.iter().enumerate() {
            line_text.clear();
            let number = first.saturating_add(index as u64);
            let _ = write!(line_text, "{number:>width$}\t");
            let cut = cut_line(line, limits.max_line_chars);
            if let Some(cut) = &cut {
                line_text.push_str(cut.kept);
                let _ = write!(
                    line_text,
                    "… [{} more {}]",
                    cut.dropped,
                    plural(cut.dropped, "character", "characters")
                );
            } else {
                line_text.push_str(line);
            }
            let separator = usize::from(page.count > 0);
            if page.count > 0
                && ByteSize::from_len(page.text.len() + separator + line_text.len())
                    > limits.max_bytes
            {
                page.stopped_at_bytes = true;
                break;
            }
            if page.count > 0 {
                page.text.push('\n');
            }
            page.text.push_str(&line_text);
            page.count += 1;
            page.lines_cut += usize::from(cut.is_some());
        }
        page
    }

    /// The notices about what this page leaves out.
    #[expect(
        clippy::let_underscore_must_use,
        reason = "fmt::Write for String cannot fail"
    )]
    fn notices(
        &self,
        shown: &str,
        total: usize,
        request: Request,
        limits: &ReadLimits,
    ) -> Vec<String> {
        let mut notices = Vec::new();
        if total == 0 {
            notices.push(format!("{shown} is empty."));
        }
        if self.count < total {
            let last = self.last();
            let more = last.get() < total as u64;
            let mut notice = format!("Showing lines {}-{last} of {total}", self.first);
            if self.stopped_at_bytes {
                let _ = write!(notice, "; output stopped at the {} limit", limits.max_bytes);
            } else if more && request.limit == limits.max_lines {
                // The line cap ended the page: either no `limit` was given,
                // or a larger one was lowered to the cap.
                let _ = write!(
                    notice,
                    "; one read returns at most {} lines",
                    limits.max_lines
                );
            }
            notice.push('.');
            if more {
                let _ = write!(
                    notice,
                    " Use offset={} to read more.",
                    last.saturating_add(1)
                );
            }
            notices.push(notice);
        }
        if self.lines_cut > 0 {
            notices.push(format!(
                "{} {} longer than {} characters and {} cut where marked. Search the file to \
                 see the rest of {}.",
                self.lines_cut,
                plural(self.lines_cut, "line was", "lines were"),
                limits.max_line_chars,
                plural(self.lines_cut, "was", "were"),
                plural(self.lines_cut, "it", "them"),
            ));
        }
        notices
    }

    /// A one-line summary for the client.
    fn summary(&self, shown: &str, total: usize) -> String {
        if self.count == 0 {
            format!("Read {shown} (empty)")
        } else if self.count == total {
            format!(
                "Read {total} {} from {shown}",
                plural(total, "line", "lines")
            )
        } else {
            format!(
                "Read lines {}-{} of {total} from {shown}",
                self.first,
                self.last()
            )
        }
    }

    /// The last line of a page that has one.
    const fn last(&self) -> LineNumber {
        self.first
            .saturating_add((self.count as u64).saturating_sub(1))
    }

    /// Whether the page is the whole file, with no line cut.
    fn is_complete(&self, total: usize) -> bool {
        self.first == LineNumber::FIRST && self.count == total && self.lines_cut == 0
    }
}

/// A line cut for length.
pub(crate) struct Cut<'a> {
    pub(crate) kept: &'a str,
    pub(crate) dropped: usize,
}

/// Cuts a decoded line to `max_chars` Unicode scalar values, or returns
/// `None` when it fits. Both read and grep pass lines without terminators.
pub(crate) fn cut_line(line: &str, max_chars: usize) -> Option<Cut<'_>> {
    // A line of at most `max_chars` bytes has at most that many characters.
    if line.len() <= max_chars {
        return None;
    }
    let (boundary, _) = line.char_indices().nth(max_chars)?;
    let kept = &line[..boundary];
    Some(Cut {
        kept,
        dropped: line[boundary..].chars().count(),
    })
}

/// The number of decimal digits in `n`, at least one.
fn digits(mut n: u64) -> usize {
    let mut digits = 1;
    while n >= 10 {
        n /= 10;
        digits += 1;
    }
    digits
}

const fn plural<'a>(n: usize, one: &'a str, many: &'a str) -> &'a str {
    if n == 1 { one } else { many }
}

/// The result for a directory.
fn is_a_directory(shown: &str) -> ToolResult {
    ToolResult::error(format!(
        "{shown} is a directory, not a file. List the directory to see what it contains, then \
         read one of its files."
    ))
}

/// What `read` and `view_image` say about a path with nothing there.
pub(crate) fn missing(shown: &str) -> String {
    format!("{shown} does not exist.")
}

/// The result for a missing file, with a suggestion when a sibling has a
/// similar name. Siblings the model may not see are not suggested.
#[expect(
    clippy::let_underscore_must_use,
    reason = "fmt::Write for String cannot fail"
)]
async fn not_found(
    ctx: &ToolContext,
    env: &dyn Environment,
    visibility: &PathVisibility,
    shown: &str,
    path: &Path,
) -> ToolResult {
    let mut message = missing(shown);
    let mut suggestions = Vec::new();
    for sibling in similar_siblings(env, path).await {
        if suggestions.len() == MAX_SUGGESTIONS {
            break;
        }
        if visibility.exclusion(env, &sibling, false).await.is_none()
            && read_rules_allow(ctx, env, &sibling).await
        {
            suggestions.push(sibling);
        }
    }
    if !suggestions.is_empty() {
        let names: Vec<String> = suggestions
            .iter()
            .map(|path| env.roots().display(path))
            .collect();
        let _ = write!(message, " Did you mean {}?", names.join(" or "));
    }
    ToolResult::error(message)
}

/// Whether the session's read rules allow every name that `path` has on the
/// way, as they must for an entry of a walk.
async fn read_rules_allow(ctx: &ToolContext, env: &dyn Environment, path: &Path) -> bool {
    let Some(filter) = ctx.read_filter() else {
        return true;
    };
    let (hops, followed) = link_hops(env, path).await;
    if followed.is_err() {
        return false;
    }
    let allowed = move || hops.iter().flat_map(Hop::names).all(|n| filter.allows(&n));
    // The check itself failed, which only a panic does: suggest nothing.
    tokio::task::spawn_blocking(allowed).await.unwrap_or(false)
}

/// The most suggestions offered for a missing file.
const MAX_SUGGESTIONS: usize = 3;

/// Files next to `path` whose names differ from its name only in case or
/// extension.
async fn similar_siblings(env: &dyn Environment, path: &Path) -> Vec<PathBuf> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Vec::new();
    };
    let Ok(entries) = env.read_dir(parent).await else {
        return Vec::new();
    };
    let name = name.to_string_lossy().to_lowercase();
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_lowercase());
    entries
        .into_iter()
        .filter(|entry| entry.kind != FileKind::Dir)
        .filter(|entry| {
            let candidate = entry.name.to_string_lossy().to_lowercase();
            let candidate_stem = Path::new(&entry.name)
                .file_stem()
                .map(|stem| stem.to_string_lossy().to_lowercase());
            candidate == name || (stem.is_some() && candidate_stem == stem)
        })
        .map(|entry| entry.path)
        .collect()
}

/// The result for an environment error, written for the model. `shown` is the
/// path as the model wrote it. A path in `error` is shown as `roots` display it.
fn env_error_result(roots: &Roots, shown: &str, error: EnvError) -> ToolResult {
    match error {
        EnvError::OutsideRoots { .. } | EnvError::EscapesRoots { .. } => {
            let within: Vec<String> = roots
                .iter()
                .map(|root| root.display().to_string())
                .collect();
            ToolResult::error(format!(
                "{shown} cannot be read: {}. Only files under {} can be read.",
                error.describe(roots),
                within.join(", ")
            ))
        }
        EnvError::IsADirectory { .. } => is_a_directory(shown),
        EnvError::PermissionDenied { .. } => {
            ToolResult::error(format!("{shown} cannot be read: permission denied."))
        }
        EnvError::InvalidPath { .. }
        | EnvError::NotFound { .. }
        | EnvError::NotADirectory { .. }
        | EnvError::Unsupported { .. }
        | EnvError::Io { .. }
        | EnvError::Backend(_)
        | EnvError::Process(_) => ToolResult::error(format!(
            "{shown} cannot be read: {}.",
            error.describe(roots)
        )),
    }
}

#[cfg(test)]
mod tests {
    mod matches;

    use verona_exec::local::LocalEnvironment;
    use verona_tools::context::{EnvironmentHandle, ReadPathFilter, test_operation_id};

    use super::*;
    use crate::state::RecordOrigin;

    /// A temporary workspace, a tool, and a context wired together. The
    /// workspace is removed on drop.
    struct Fixture {
        dir: tempfile::TempDir,
        env: Arc<dyn Environment>,
        tool: ReadTool,
        ctx: ToolContext,
    }

    impl Fixture {
        fn new() -> Self {
            Self::with_limits(ReadLimits::default())
        }

        fn with_limits(limits: ReadLimits) -> Self {
            let dir = tempfile::tempdir().expect("creates the temp dir");
            let env: Arc<dyn Environment> =
                Arc::new(LocalEnvironment::new(dir.path()).expect("creates the environment"));
            let ctx = ToolContext::new(test_operation_id(1))
                .with_environment(EnvironmentHandle::new(Arc::clone(&env)));
            let tool = ReadTool::new(Arc::new(FileStateTracker::new())).with_limits(limits);
            Self {
                dir,
                env,
                tool,
                ctx,
            }
        }

        async fn read(&self, args: Value) -> ToolResult {
            match self.tool.call(&self.ctx, args).await {
                Ok(result) => result,
                Err(error) => error.into_result(),
            }
        }

        fn write(&self, name: &str, contents: impl AsRef<[u8]>) {
            let path = self.dir.path().join(name);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("creates parents");
            }
            std::fs::write(path, contents).expect("writes the file");
        }

        fn resolved(&self, name: &str) -> ResolvedPath {
            self.env.resolve(Path::new(name)).expect("resolves")
        }

        fn record(&self, name: &str) -> Option<crate::state::ReadRecord> {
            self.tool.tracker().get(&self.resolved(name))
        }
    }

    #[expect(
        clippy::let_underscore_must_use,
        reason = "fmt::Write for String cannot fail"
    )]
    fn numbered(range: std::ops::RangeInclusive<usize>) -> String {
        range.fold(String::new(), |mut out, n| {
            let _ = writeln!(out, "line {n}");
            out
        })
    }

    #[tokio::test]
    async fn small_file_is_numbered_and_recorded_whole() {
        let fx = Fixture::new();
        fx.write("src/lib.rs", "fn main() {\n    println!(\"hi\");\n}\n");
        let result = fx.read(json!({"path": "src/lib.rs"})).await;
        assert!(!result.is_error, "{}", result.joined_text());
        assert_eq!(
            result.joined_text(),
            "1\tfn main() {\n2\t    println!(\"hi\");\n3\t}"
        );
        let structured = result.structured.as_ref().expect("structured");
        assert_eq!(structured["total_lines"], 3);
        assert_eq!(structured["lines_returned"], 3);
        assert_eq!(structured["lines_cut"], 0);
        assert_eq!(structured["complete"], true);
        assert_eq!(structured["encoding"], "UTF-8");
        assert_eq!(
            result.rendering,
            Some(ClientRendering::Text {
                text: "Read 3 lines from src/lib.rs".to_owned()
            })
        );

        let record = fx.record("src/lib.rs").expect("the read is recorded");
        assert_eq!(record.range, ReadRange::Full);
        assert_eq!(record.origin, RecordOrigin::Read);
        let bytes = std::fs::read(fx.resolved("src/lib.rs")).expect("reads");
        assert!(
            record
                .snapshot
                .same_contents(&FileSnapshot::new(&bytes, None))
        );
    }

    #[tokio::test]
    async fn large_file_is_capped_with_a_notice() {
        let fx = Fixture::new();
        fx.write("big.txt", numbered(1..=5000));
        let result = fx.read(json!({"path": "big.txt"})).await;
        assert!(!result.is_error);
        let text = result.joined_text();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "   1\tline 1");
        assert_eq!(lines[1999], "2000\tline 2000");
        assert_eq!(
            lines[2000],
            "[Showing lines 1-2000 of 5000; one read returns at most 2000 lines. Use \
             offset=2001 to read more.]"
        );
        assert_eq!(lines.len(), 2001);
        assert_eq!(
            fx.record("big.txt").map(|record| record.range),
            Some(ReadRange::Lines {
                first: LineNumber::FIRST,
                count: 2000
            })
        );
    }

    #[tokio::test]
    async fn byte_cap_stops_output_early() {
        let fx = Fixture::with_limits(ReadLimits {
            max_bytes: ByteSize::new(100),
            ..ReadLimits::default()
        });
        fx.write("wide.txt", format!("{}\n", "x".repeat(30)).repeat(12));
        let result = fx.read(json!({"path": "wide.txt"})).await;
        let text = result.joined_text();
        assert!(
            text.ends_with(
                "[Showing lines 1-2 of 12; output stopped at the 100 bytes limit. Use offset=3 \
                 to read more.]"
            ),
            "{text}"
        );
        let structured = result.structured.expect("structured");
        assert_eq!(structured["lines_returned"], 2);
        assert_eq!(structured["complete"], false);
    }

    #[tokio::test]
    async fn byte_cap_counts_a_cut_only_on_the_page_that_shows_it() {
        let fx = Fixture::with_limits(ReadLimits {
            max_bytes: ByteSize::new(10),
            max_line_chars: 3,
            ..ReadLimits::default()
        });
        fx.write("f.txt", "a\nabcdef\n");
        for (args, first, cut, expected) in [
            (
                json!({"path": "f.txt"}),
                LineNumber::FIRST,
                0,
                "1\ta\n[Showing lines 1-1 of 2; output stopped at the 10 bytes limit. Use \
                 offset=2 to read more.]",
            ),
            // The next page makes progress even though its first line exceeds the byte cap.
            (
                json!({"path": "f.txt", "offset": 2}),
                LineNumber::FIRST.saturating_add(1),
                1,
                "2\tabc… [3 more characters]\n[Showing lines 2-2 of 2.]\n\
                 [1 line was longer than 3 characters and was cut where marked. Search the file \
                 to see the rest of it.]",
            ),
        ] {
            let result = fx.read(args).await;
            assert_eq!(result.joined_text(), expected);
            let structured = result.structured.expect("structured");
            assert_eq!(structured["first_line"], first.get());
            assert_eq!(structured["lines_returned"], 1);
            assert_eq!(structured["lines_cut"], cut);
            assert_eq!(structured["complete"], false);
            assert_eq!(
                fx.record("f.txt").expect("read recorded").range,
                ReadRange::Lines { first, count: 1 }
            );
        }
    }

    #[test]
    fn byte_cap_counts_only_clipped_lines_that_fit() {
        let lines = ["é🙂a", "b界é🙂"];
        let first = "1\té🙂… [1 more character]";
        let both = format!("{first}\n2\tb界… [2 more characters]");
        let mut limits = ReadLimits {
            max_bytes: ByteSize::from_len(both.len()),
            max_line_chars: 2,
            ..ReadLimits::default()
        };
        let exact = Page::render(&lines, LineNumber::FIRST, &limits);
        assert_eq!(exact.text, both);
        assert_eq!((exact.count, exact.lines_cut), (2, 2));
        assert!(!exact.stopped_at_bytes);
        assert!(!exact.is_complete(lines.len()));

        limits.max_bytes = ByteSize::from_len(both.len() - 1);
        let over = Page::render(&lines, LineNumber::FIRST, &limits);
        assert_eq!(over.text, first);
        assert!(over.stopped_at_bytes);
        assert!(!over.is_complete(lines.len()));
        assert_eq!((over.count, over.lines_cut), (1, 1));
    }

    #[tokio::test]
    async fn offset_and_limit_select_lines() {
        let fx = Fixture::new();
        fx.write("f.txt", numbered(1..=120));
        let result = fx
            .read(json!({"path": "f.txt", "offset": 98, "limit": 5}))
            .await;
        assert!(!result.is_error);
        assert_eq!(
            result.joined_text(),
            " 98\tline 98\n 99\tline 99\n100\tline 100\n101\tline 101\n102\tline 102\n\
             [Showing lines 98-102 of 120. Use offset=103 to read more.]"
        );
        assert_eq!(
            fx.record("f.txt").map(|record| record.range),
            Some(ReadRange::Lines {
                first: LineNumber::FIRST.saturating_add(97),
                count: 5
            })
        );

        // Reading to the end says so without suggesting more.
        let result = fx.read(json!({"path": "f.txt", "offset": 119})).await;
        assert_eq!(
            result.joined_text(),
            "119\tline 119\n120\tline 120\n[Showing lines 119-120 of 120.]"
        );

        // A limit above the cap is lowered to it.
        let fx = Fixture::with_limits(ReadLimits {
            max_lines: 3,
            ..ReadLimits::default()
        });
        fx.write("f.txt", numbered(1..=10));
        let result = fx.read(json!({"path": "f.txt", "limit": 50})).await;
        assert!(result.joined_text().ends_with(
            "[Showing lines 1-3 of 10; one read returns at most 3 lines. Use offset=4 to read \
             more.]"
        ));
    }

    #[tokio::test]
    async fn offset_past_the_end_is_an_error() {
        let fx = Fixture::new();
        fx.write("f.txt", numbered(1..=3));
        let result = fx.read(json!({"path": "f.txt", "offset": 10})).await;
        assert!(result.is_error);
        assert_eq!(
            result.joined_text(),
            "f.txt has 3 lines, so offset 10 is past the end. Use an offset from 1 to 3."
        );
        assert!(fx.record("f.txt").is_none());
    }

    #[tokio::test]
    async fn zero_offset_or_limit_is_invalid() {
        let fx = Fixture::new();
        fx.write("f.txt", "a\n");
        for args in [
            json!({"path": "f.txt", "offset": 0}),
            json!({"path": "f.txt", "limit": 0}),
            json!({"path": "f.txt", "lines": 3}),
            json!({"path": ""}),
            json!({}),
        ] {
            let result = fx.read(args.clone()).await;
            assert!(result.is_error, "{args}");
            assert!(
                result.joined_text().starts_with("Invalid arguments: "),
                "{args}: {}",
                result.joined_text()
            );
        }
    }

    #[tokio::test]
    async fn zero_offset_is_refused_with_a_message_that_names_the_field() {
        let fx = Fixture::new();
        fx.write("f.txt", "a\n");
        for (args, expected) in [
            (
                json!({"path": "f.txt", "offset": 0}),
                "Invalid arguments: `offset` counts lines from 1, so it must be at least 1",
            ),
            (
                json!({"path": "f.txt", "offset": 0, "limit": 0}),
                "Invalid arguments: `offset` counts lines from 1, so it must be at least 1",
            ),
            (
                json!({"path": "f.txt", "limit": 0}),
                "Invalid arguments: `limit` must be at least 1",
            ),
            // Every other argument is checked first.
            (
                json!({"offset": 0}),
                "Invalid arguments: missing field `path`",
            ),
        ] {
            let result = fx.read(args.clone()).await;
            assert!(result.is_error, "{args}");
            assert_eq!(result.joined_text(), expected, "{args}");
        }
        let result = fx
            .read(json!({"path": "f.txt", "offset": 0, "lines": 3}))
            .await;
        assert!(
            result
                .joined_text()
                .starts_with("Invalid arguments: unknown field `lines`"),
            "{}",
            result.joined_text()
        );
    }

    #[tokio::test]
    async fn missing_file_is_reported_with_suggestions() {
        let fx = Fixture::new();
        fx.write("src/Main.rs", "fn main() {}\n");
        fx.write("src/config.toml", "a = 1\n");
        let result = fx.read(json!({"path": "src/main.rs"})).await;
        if fx.resolved("src/main.rs").exists() {
            // A case-insensitive file system, as macOS and Windows use by
            // default, finds the file under the other spelling.
            assert!(!result.is_error, "{}", result.joined_text());
        } else {
            assert!(result.is_error);
            assert_eq!(
                result.joined_text(),
                "src/main.rs does not exist. Did you mean src/Main.rs?"
            );
        }

        let result = fx.read(json!({"path": "src/config.yaml"})).await;
        assert_eq!(
            result.joined_text(),
            "src/config.yaml does not exist. Did you mean src/config.toml?"
        );

        let result = fx.read(json!({"path": "nowhere/x.rs"})).await;
        assert_eq!(result.joined_text(), "nowhere/x.rs does not exist.");
        assert!(fx.record("src/config.yaml").is_none());
        assert!(fx.record("nowhere/x.rs").is_none());
    }

    /// The read rules of a session that keep some names from the model. They
    /// can wait for the disk, so they must not run on the runtime's thread.
    #[derive(Debug)]
    struct Without {
        names: &'static [&'static str],
        runtime: std::thread::ThreadId,
    }

    impl ReadPathFilter for Without {
        fn allows(&self, path: &Path) -> bool {
            assert_ne!(std::thread::current().id(), self.runtime);
            !self.names.iter().any(|name| path.ends_with(name))
        }
    }

    #[tokio::test]
    async fn suggestions_leave_out_what_the_read_filter_refuses() {
        let mut fx = Fixture::new();
        for name in ["app.a", "app.b", "app.c", "app.d", "app.e"] {
            fx.write(name, "x\n");
        }
        let names = &["app.a", "app.b", "app.c", "app.d"];
        let runtime = std::thread::current().id();
        fx.ctx = fx
            .ctx
            .with_read_filter(Arc::new(Without { names, runtime }));
        // The four refused names come first and take none of the three places.
        let expected = "app.txt does not exist. Did you mean app.e?";
        let result = fx.read(json!({"path": "app.txt"})).await;
        assert_eq!(result.joined_text(), expected);
        let view = image::ViewImageTool::new(Arc::clone(fx.tool.tracker()));
        let result = view.call(&fx.ctx, json!({"path": "app.txt"})).await;
        assert_eq!(result.expect("a result").joined_text(), expected);
    }

    /// The filter here looks only at the name that it is asked about.
    #[cfg(unix)]
    #[tokio::test]
    async fn suggestions_ask_the_read_filter_about_every_name_on_the_way() {
        use std::os::unix::fs::symlink;

        let mut fx = Fixture::new();
        fx.write("notes.txt", "x\n");
        fx.write("vault/key", "x\n");
        let link =
            |target: &str, name: &str| symlink(target, fx.dir.path().join(name)).expect("links");
        link("../notes.txt", "vault/out");
        link("vault/key", "end.md");
        link("vault/out", "middle.md");
        link("notes.txt", "plain.md");
        link("loop.md", "loop.md");
        let names = &["vault/key", "vault/out"];
        let runtime = std::thread::current().id();
        fx.ctx = fx
            .ctx
            .with_read_filter(Arc::new(Without { names, runtime }));
        // Without ignore files, only the read filter speaks.
        fx.tool = fx.tool.with_visibility(PathVisibility::everything());
        for (path, suggestion) in [
            ("end.txt", ""),
            ("middle.txt", ""),
            ("loop.txt", ""),
            ("plain.txt", " Did you mean plain.md?"),
        ] {
            let result = fx.read(json!({"path": path})).await;
            assert_eq!(
                result.joined_text(),
                format!("{path} does not exist.{suggestion}")
            );
        }
    }

    #[tokio::test]
    async fn directory_is_refused() {
        let fx = Fixture::new();
        fx.write("src/lib.rs", "");
        for path in ["src", "."] {
            let result = fx.read(json!({"path": path})).await;
            assert!(result.is_error);
            assert!(
                result
                    .joined_text()
                    .starts_with(&format!("{path} is a directory, not a file.")),
                "{}",
                result.joined_text()
            );
        }
        assert!(fx.tool.tracker().is_empty());
    }

    #[tokio::test]
    async fn path_outside_the_workspace_is_refused() {
        let fx = Fixture::new();
        let result = fx.read(json!({"path": "../outside.txt"})).await;
        assert!(result.is_error);
        assert!(
            result.joined_text().contains("Only files under"),
            "{}",
            result.joined_text()
        );
    }

    #[tokio::test]
    async fn empty_file_says_so() {
        let fx = Fixture::new();
        fx.write("empty.txt", "");
        let result = fx.read(json!({"path": "empty.txt"})).await;
        assert!(!result.is_error);
        assert_eq!(result.joined_text(), "[empty.txt is empty.]");
        assert_eq!(
            fx.record("empty.txt").map(|record| record.range),
            Some(ReadRange::Full)
        );
    }

    #[tokio::test]
    async fn long_lines_are_cut_and_marked() {
        let fx = Fixture::with_limits(ReadLimits {
            max_line_chars: 10,
            ..ReadLimits::default()
        });
        fx.write("long.txt", "short\nééééééééééééé\n");
        let result = fx.read(json!({"path": "long.txt"})).await;
        assert_eq!(
            result.joined_text(),
            "1\tshort\n2\téééééééééé… [3 more characters]\n\
             [1 line was longer than 10 characters and was cut where marked. Search the file \
             to see the rest of it.]"
        );
        // Every line was returned, but not whole, so the read is partial.
        let structured = result.structured.expect("structured");
        assert_eq!(structured["lines_returned"], 2);
        assert_eq!(structured["lines_cut"], 1);
        assert_eq!(structured["complete"], false);
        assert_eq!(
            fx.record("long.txt").map(|record| record.range),
            Some(ReadRange::Lines {
                first: LineNumber::FIRST,
                count: 2
            })
        );
    }

    #[tokio::test]
    async fn crlf_and_legacy_encodings_are_shown_as_text() {
        let fx = Fixture::new();
        fx.write("dos.txt", "one\r\ntwo\r\n");
        let result = fx.read(json!({"path": "dos.txt"})).await;
        assert_eq!(result.joined_text(), "1\tone\n2\ttwo");

        let mut utf16 = b"\xFF\xFE".to_vec();
        utf16.extend("hé\n".encode_utf16().flat_map(u16::to_le_bytes));
        fx.write("wide.txt", utf16);
        let result = fx.read(json!({"path": "wide.txt"})).await;
        assert_eq!(
            result.joined_text(),
            "1\thé\n[The file is encoded as UTF-16LE.]"
        );
    }

    #[tokio::test]
    async fn binary_files_are_refused() {
        let fx = Fixture::new();
        fx.write("blob.bin", b"\x00\x01\x02\x03binary\x00");
        let result = fx.read(json!({"path": "blob.bin"})).await;
        assert!(result.is_error);
        assert!(
            result
                .joined_text()
                .starts_with("blob.bin is a binary file (unrecognized binary data), not text"),
            "{}",
            result.joined_text()
        );

        fx.write("archive", b"\x1f\x8b\x08\x00\x00\x00\x00\x00\x00\x03");
        let result = fx.read(json!({"path": "archive"})).await;
        assert!(result.joined_text().contains("(application/gzip)"));
        assert!(fx.tool.tracker().is_empty());
    }

    #[tokio::test]
    async fn extensionless_image_over_the_text_limit_tracks_the_original_bytes() {
        let fx = Fixture::with_limits(ReadLimits {
            file: FileLimits {
                max_text_bytes: ByteSize::new(8),
            },
            ..ReadLimits::default()
        });
        let mut source = std::io::Cursor::new(Vec::new());
        ::image::DynamicImage::new_rgb8(7, 4)
            .write_to(&mut source, ::image::ImageFormat::Bmp)
            .expect("encode fixture");
        let source = source.into_inner();
        fx.write("capture", &source);
        let result = fx.read(json!({"path":"capture"})).await;
        assert!(!result.is_error, "{result:?}");
        let meta = result.structured.expect("native preview metadata");
        assert_eq!(meta["source_width"], 7);
        assert_eq!(meta["source_height"], 4);
        assert_eq!(meta["media_type"], "image/png");
        let record = fx.record("capture").expect("recorded read");
        assert_eq!(record.range, ReadRange::Full);
        assert!(
            record
                .snapshot
                .same_contents(&FileSnapshot::new(&source, None))
        );
    }

    #[tokio::test]
    async fn pdf_ranges_are_physical_pages_and_track_the_original_file() {
        use base64::prelude::{BASE64_STANDARD, Engine as _};
        use verona_tools::result::ToolContent;
        let fx = Fixture::new();
        let original = include_bytes!("../tests/fixtures/three-pages.pdf");
        fx.write("manual", original);
        let out = fx.read(json!({"path":"manual","offset":2,"limit":1})).await;
        assert!(!out.is_error, "{out:?}");
        let [
            _,
            ToolContent::Document {
                media_type, data, ..
            },
        ] = &out.content[..]
        else {
            panic!("expected a native PDF: {out:?}")
        };
        assert_eq!(*media_type, verona_types::MediaType::APPLICATION_PDF);
        let bytes = BASE64_STANDARD.decode(data).unwrap();
        let pdf = lopdf::Document::load_mem(&bytes).unwrap();
        assert_eq!(pdf.get_pages().len(), 1);
        assert_eq!(pdf.extract_text(&[1]).unwrap().trim(), "second page text");
        let page = *pdf.get_pages().get(&1).unwrap();
        let (resources, _) = pdf.get_page_resources(page).unwrap();
        let drawings = resources
            .unwrap()
            .get_deref(b"XObject", &pdf)
            .unwrap()
            .as_dict()
            .unwrap();
        assert_eq!(drawings.len(), 1);
        let form = drawings
            .get_deref(b"SelectedForm", &pdf)
            .unwrap()
            .as_stream()
            .unwrap();
        let nested = form
            .dict
            .get_deref(b"Resources", &pdf)
            .unwrap()
            .as_dict()
            .unwrap()
            .get_deref(b"XObject", &pdf)
            .unwrap()
            .as_dict()
            .unwrap();
        assert_eq!(nested.len(), 1);
        let image = nested
            .get_deref(b"Visible", &pdf)
            .unwrap()
            .as_stream()
            .unwrap();
        assert_eq!(image.content, b"ABCDEF>\n");
        let colors = image
            .dict
            .get_deref(b"ColorSpace", &pdf)
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(colors[0].as_name().unwrap(), b"CalRGB");
        assert!(!String::from_utf8_lossy(&bytes).contains("OmittedColors"));
        assert!(!String::from_utf8_lossy(&bytes).contains("private omitted form contents"));
        assert!(!String::from_utf8_lossy(&bytes).contains("DECADE>"));
        assert!(!String::from_utf8_lossy(&bytes).contains("third page text"));
        assert!(!String::from_utf8_lossy(&bytes).contains("first page text"));
        assert_eq!(
            documents::extract_pdf_text(data).unwrap().trim(),
            "second page text"
        );
        let tracked = fx.record("manual").unwrap();
        assert!(
            tracked
                .snapshot
                .same_contents(&FileSnapshot::new(original, None))
        );
        assert_eq!(tracked.range, ReadRange::DocumentView);
        let whole = fx.read(json!({"path":"manual"})).await;
        let ToolContent::Document { data, .. } = &whole.content[1] else {
            panic!("expected a document")
        };
        assert_eq!(BASE64_STANDARD.decode(data).unwrap(), original.as_slice());
        assert!(fx.read(json!({"path":"manual","offset":4})).await.is_error);
    }

    #[tokio::test]
    async fn notebooks_preserve_order_outputs_and_page_by_cell() {
        let fx = Fixture::new();
        let book = json!({"nbformat":4,"nbformat_minor":5,"cells":[
            {"cell_type":"markdown","source":["# Notes","\n"]},
            {"cell_type":"code","source":"compute()","outputs":[
                {"output_type":"stream","name":"stdout","text":["line"," two"]},
                {"output_type":"execute_result","data":{"text/plain":["42"]}},
                {"output_type":"error","ename":"ValueError","evalue":"fixture","traceback":["frame"]}
            ]},
            {"cell_type":"raw","source":"last"}
        ]});
        fx.write("book.ipynb", book.to_string());
        let actual = fx
            .read(json!({"path":"book.ipynb","offset":2,"limit":1}))
            .await;
        assert!(!actual.is_error, "{actual:?}");
        assert_eq!(actual.structured.unwrap()["first"], 2);
        let text = actual.content[0].as_text().unwrap();
        assert_eq!(
            text,
            "Cell 2 of 3 (code)\ncompute()\n[stdout] line two\n[execute_result] 42\n[error] ValueError: fixture\nframe"
        );
        let full = fx.read(json!({"path":"book.ipynb"})).await.joined_text();
        assert!(full.find("# Notes").unwrap() < full.find("compute()").unwrap());
        assert!(full.find("compute()").unwrap() < full.find("last").unwrap());
        assert!(!fx.record("book.ipynb").unwrap().range.is_full());
    }

    #[tokio::test]
    async fn malformed_images_pdfs_and_notebooks_explain_the_failure() {
        let fx = Fixture::new();
        fx.write("logo.PNG", b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR");
        fx.write("paper.pdf", b"%PDF-1.4\n");
        fx.write("analysis.ipynb", "{\"cells\": []}\n");
        // An image without an image extension is recognized by its contents.
        fx.write("picture", b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR");
        for path in ["logo.PNG", "picture"] {
            let result = fx.read(json!({"path":path})).await;
            assert!(
                result.is_error && result.joined_text().contains("image"),
                "{result:?}"
            );
        }
        for (path, expected) in [("paper.pdf", "PDF"), ("analysis.ipynb", "notebook")] {
            let result = fx.read(json!({"path": path})).await;
            assert!(
                result.is_error && result.joined_text().contains(expected),
                "{result:?}"
            );
        }
        // SVG is text.
        fx.write("icon.svg", "<svg/>\n");
        assert!(!fx.read(json!({"path": "icon.svg"})).await.is_error);
    }

    #[tokio::test]
    async fn oversized_file_is_refused() {
        let fx = Fixture::with_limits(ReadLimits {
            file: FileLimits {
                max_text_bytes: ByteSize::new(1024),
            },
            ..ReadLimits::default()
        });
        fx.write("huge.log", "x".repeat(2048));
        let result = fx.read(json!({"path": "huge.log"})).await;
        assert!(result.is_error);
        assert!(
            result.joined_text().starts_with(
                "huge.log cannot be read: the file is 2.0 KiB, over the 1.0 KiB limit"
            ),
            "{}",
            result.joined_text()
        );
    }

    /// A fixture whose workspace has agent-ignored, gitignored and plain
    /// files.
    fn with_ignore_files() -> Fixture {
        let fx = Fixture::new();
        std::fs::create_dir_all(fx.dir.path().join(".git")).expect("creates .git");
        fx.write(".gitignore", "*.log\n");
        fx.write(".veronaignore", "secrets/\n*.pem\n");
        fx.write("secrets/key.txt", "hunter2\n");
        fx.write("server.pem", "-----BEGIN-----\n");
        fx.write("debug.log", "started\n");
        fx.write("src/lib.rs", "fn main() {}\n");
        fx
    }

    #[tokio::test]
    async fn agent_ignored_files_are_refused() {
        let fx = with_ignore_files();
        let result = fx.read(json!({"path": "secrets/key.txt"})).await;
        assert!(result.is_error);
        assert_eq!(
            result.joined_text(),
            "Permission denied: `secrets/key.txt` is excluded by a .veronaignore file, so the \
             agent may not read it. That file asks to keep the agent away from the path, and no \
             permission rule or approval overrides it. Ask the user to change .veronaignore if \
             you need this path."
        );
        // Other spellings of an excluded path, and a missing one, get the same
        // answer.
        for path in [
            "src/../secrets/key.txt",
            "server.pem",
            "secrets/missing.txt",
        ] {
            let result = fx.read(json!({"path": path})).await;
            assert!(
                result.joined_text().starts_with(&format!(
                    "Permission denied: `{path}` is excluded by a .veronaignore file"
                )),
                "{path}: {}",
                result.joined_text()
            );
        }
        // An excluded directory is refused before it is called a directory.
        let result = fx.read(json!({"path": "secrets"})).await;
        assert!(
            result.joined_text().contains("may not look inside it"),
            "{}",
            result.joined_text()
        );
        assert!(fx.tool.tracker().is_empty());

        // A missing file's suggestions leave excluded files out.
        let result = fx.read(json!({"path": "server.txt"})).await;
        assert_eq!(result.joined_text(), "server.txt does not exist.");

        // View image takes the same path.
        fx.write("secrets/shot.png", b"\x89PNG\r\n\x1a\n");
        let view = image::ViewImageTool::new(Arc::clone(fx.tool.tracker()));
        let error = view
            .call(&fx.ctx, json!({"path": "secrets/shot.png"}))
            .await
            .expect_err("refused");
        assert!(
            matches!(error, ToolError::PermissionDenied { .. }),
            "{error}"
        );
    }

    #[tokio::test]
    async fn gitignored_files_can_still_be_read() {
        let fx = with_ignore_files();
        let result = fx.read(json!({"path": "debug.log"})).await;
        assert!(!result.is_error, "{}", result.joined_text());
        assert_eq!(result.joined_text(), "1\tstarted");
        assert!(fx.record("debug.log").is_some());
    }

    #[tokio::test]
    async fn agent_ignore_file_can_be_configured_or_turned_off() {
        let fx = with_ignore_files();
        fx.write(".agentignore", "src/\n");
        let tool = ReadTool::new(Arc::new(FileStateTracker::new())).with_visibility(
            PathVisibility::from_ignore_files(vec![".agentignore".parse().expect("file name")]),
        );
        assert!(tool.description().contains("a .agentignore file excludes"));
        let src = tool.call(&fx.ctx, json!({"path": "src/lib.rs"})).await;
        assert!(
            matches!(src, Err(ToolError::PermissionDenied { .. })),
            "{src:?}"
        );
        let key = tool.call(&fx.ctx, json!({"path": "secrets/key.txt"})).await;
        assert!(key.is_ok_and(|result| !result.is_error));

        let tool = ReadTool::new(Arc::new(FileStateTracker::new()))
            .with_visibility(PathVisibility::everything());
        assert!(!tool.description().contains("ignore"));
        let key = tool.call(&fx.ctx, json!({"path": "secrets/key.txt"})).await;
        assert!(key.is_ok_and(|result| !result.is_error));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn links_into_agent_ignored_paths_are_refused() {
        use std::os::unix::fs::symlink;

        let fx = with_ignore_files();
        symlink("secrets/key.txt", fx.dir.path().join("alias")).expect("links");
        symlink("secrets", fx.dir.path().join("door")).expect("links");
        symlink("debug.log", fx.dir.path().join("log-link")).expect("links");
        for path in ["alias", "door/key.txt"] {
            let result = fx.read(json!({"path": path})).await;
            assert!(
                result.joined_text().starts_with(&format!(
                    "Permission denied: `{path}` leads, through a symbolic link, to a path a \
                     .veronaignore file excludes"
                )),
                "{path}: {}",
                result.joined_text()
            );
        }
        assert!(fx.tool.tracker().is_empty());
        let result = fx.read(json!({"path": "log-link"})).await;
        assert_eq!(result.joined_text(), "1\tstarted");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn link_chains_are_checked_at_every_hop() {
        use std::os::unix::fs::symlink;

        let fx = with_ignore_files();
        let link =
            |target: &str, name: &str| symlink(target, fx.dir.path().join(name)).expect("links");
        // An allowed link to a link inside an excluded directory, which leads
        // back out to an allowed file.
        link("../debug.log", "secrets/out");
        link("secrets/out", "chain");
        // A relative target is read from the link's own directory.
        link("../secrets/key.txt", "src/key");
        link("loop-b", "loop-a");
        link("loop-a", "loop-b");
        // Links through allowed paths only.
        link("debug.log", "log-link");
        link("log-link", "log-chain");
        link("../log-chain", "src/log");

        let result = fx.read(json!({"path": "chain"})).await;
        assert_eq!(
            result.joined_text(),
            "Permission denied: `chain` follows symbolic links through a path a .veronaignore \
             file excludes, so the agent may not read it. That file asks to keep the agent away \
             from the path, and no permission rule or approval overrides it. Ask the user to \
             change .veronaignore if you need this path."
        );
        let result = fx.read(json!({"path": "src/key"})).await;
        assert!(
            result.joined_text().starts_with(
                "Permission denied: `src/key` leads, through a symbolic link, to a path a \
                 .veronaignore file excludes"
            ),
            "{}",
            result.joined_text()
        );
        let result = fx.read(json!({"path": "loop-a"})).await;
        assert!(
            result.joined_text().starts_with(
                "Permission denied: `loop-a` goes through more than 40 symbolic links"
            ),
            "{}",
            result.joined_text()
        );
        assert!(fx.tool.tracker().is_empty());

        for path in ["log-chain", "src/log"] {
            let result = fx.read(json!({"path": path})).await;
            assert_eq!(result.joined_text(), "1\tstarted", "{path}");
        }
    }

    #[tokio::test]
    async fn oversized_images_and_documents_name_their_limits() {
        let fx = Fixture::new();
        for (name, len, expected) in [
            (
                "big.png",
                image::MAX_SOURCE_BYTES + 1,
                "big.png exceeds the 64 MiB image input limit",
            ),
            (
                "big.pdf",
                32 * 1024 * 1024 + 1,
                "document exceeds the 32 MiB input limit",
            ),
        ] {
            // A sparse file has the length without the bytes.
            std::fs::File::create(fx.dir.path().join(name))
                .and_then(|file| file.set_len(len as u64))
                .expect("creates the file");
            let result = fx.read(json!({"path": name})).await;
            assert!(result.is_error, "{name}");
            assert_eq!(result.joined_text(), expected);
        }
        let view = image::ViewImageTool::new(Arc::clone(fx.tool.tracker()));
        let error = view
            .call(&fx.ctx, json!({"path": "./big.png"}))
            .await
            .expect_err("too large");
        assert_eq!(
            error.to_string(),
            "big.png exceeds the 64 MiB image input limit"
        );
    }

    /// An image or a document can go away between the look at it and the read.
    #[tokio::test]
    async fn a_failed_read_of_an_image_or_document_names_its_display_path() {
        let fx = Fixture::new();
        for name in ["src/gone.png", "src/gone.pdf"] {
            let path = fx.resolved(name);
            let env = fx.env.as_ref();
            let read = if name.ends_with("png") {
                image::read_bytes(env, &path, 1).await
            } else {
                documents::read_bytes(env, &path, 1).await
            };
            assert_eq!(
                read.expect_err("nothing there").to_string(),
                format!("`{name}` does not exist")
            );
        }
    }

    #[tokio::test]
    async fn an_environment_error_names_the_file_by_its_display_path() {
        let fx = Fixture::new();
        fx.write("a.txt", "a\n");
        let result = fx.read(json!({"path": "./a.txt/b.txt"})).await;
        assert_eq!(
            result.joined_text(),
            "./a.txt/b.txt cannot be read: `a.txt/b.txt` is not a directory."
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_link_out_of_the_workspace_is_refused_by_its_display_path() {
        let fx = Fixture::new();
        let outside = tempfile::tempdir().expect("directory");
        let target = outside.path().canonicalize().expect("canonical");
        std::os::unix::fs::symlink(&target, fx.dir.path().join("out")).expect("links");
        let result = fx.read(json!({"path": "./out"})).await;
        assert_eq!(
            result.joined_text(),
            format!(
                "./out cannot be read: `out` leads to `{}`, outside the environment's roots. \
                 Only files under {} can be read.",
                target.display(),
                fx.env.roots().primary().display()
            )
        );
    }

    /// The structured result keeps the absolute path.
    #[tokio::test]
    async fn the_client_text_of_images_and_documents_has_the_display_path() {
        let fx = Fixture::new();
        let mut png = std::io::Cursor::new(Vec::new());
        ::image::DynamicImage::new_rgb8(2, 1)
            .write_to(&mut png, ::image::ImageFormat::Png)
            .expect("encodes the image");
        fx.write("docs/dot.png", png.into_inner());
        fx.write(
            "docs/three.pdf",
            include_bytes!("../tests/fixtures/three-pages.pdf"),
        );
        let notebook = json!({"cells": [], "metadata": {}, "nbformat": 4, "nbformat_minor": 5});
        fx.write("docs/empty.ipynb", notebook.to_string());
        for (name, text) in [
            ("docs/dot.png", "docs/dot.png (2×1, shown at 2×1)"),
            (
                "docs/three.pdf",
                "docs/three.pdf (3 pages of 3, starting at 1)",
            ),
            (
                "docs/empty.ipynb",
                "docs/empty.ipynb (0 cells of 0, starting at 1)",
            ),
        ] {
            let result = fx.read(json!({"path": format!("./{name}")})).await;
            let expected = ClientRendering::Text {
                text: text.to_owned(),
            };
            assert_eq!(result.rendering, Some(expected), "{}", result.joined_text());
            assert_eq!(
                result.structured.expect("structured")["path"],
                json!(fx.resolved(name).as_path())
            );
        }
    }

    #[tokio::test]
    async fn missing_environment_is_a_wiring_error() {
        let tool = ReadTool::new(Arc::new(FileStateTracker::new()));
        let result = tool
            .call(
                &ToolContext::new(test_operation_id(1)),
                json!({"path": "a.txt"}),
            )
            .await;
        assert!(matches!(result, Err(ToolError::Failed { .. })));
    }

    #[tokio::test]
    async fn cancelled_call_does_nothing() {
        let fx = Fixture::new();
        fx.write("a.txt", "a\n");
        let token = tokio_util::sync::CancellationToken::new();
        token.cancel();
        let ctx = fx.ctx.clone().with_cancellation(token);
        let result = fx.tool.call(&ctx, json!({"path": "a.txt"})).await;
        assert_eq!(result, Err(ToolError::Cancelled));
        assert!(fx.tool.tracker().is_empty());
    }

    #[test]
    fn definition_is_read_only_and_described() {
        let tool = ReadTool::new(Arc::new(FileStateTracker::new()));
        let definition = tool.definition();
        assert_eq!(definition.name.as_str(), "read");
        assert_eq!(
            definition.meta,
            ToolMeta::read_only().with_files(FileAccess::Read)
        );
        assert!(definition.description.contains("2000 lines"));
        assert!(definition.description.contains("100 KiB"));
        assert!(definition.description.ends_with(
            "- Paths that a .veronaignore file excludes cannot be read, whatever the permission \
             rules or approvals say. Do not reach them another way, such as with a shell \
             command; ask the user to change .veronaignore if you need one."
        ));
        assert_eq!(definition.input_schema["required"], json!(["path"]));
        assert!(definition.output_schema.is_some());
    }

    #[test]
    fn helpers() {
        assert_eq!(digits(0), 1);
        assert_eq!(digits(9), 1);
        assert_eq!(digits(10), 2);
        assert_eq!(digits(2000), 4);
        assert!(cut_line("abc", 3).is_none());
        let cut = cut_line("abcdef", 4).expect("cut");
        assert_eq!((cut.kept, cut.dropped), ("abcd", 2));
    }
}
