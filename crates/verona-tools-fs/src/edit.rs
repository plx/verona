//! The edit and multi-edit tools. Exact text matching is the default.
//! Single edits can opt into a structural pattern and template (#183).
//!
//! Owned by #81: Edit, multi-edit, and write tools.
//!
//! [`EditTool`] replaces one string in a file. [`MultiEditTool`] makes
//! several replacements in one file, all or nothing. Both follow the rules in
//! [`crate::write`]: the file must have been read and must be unchanged since,
//! it keeps its encoding and line endings, the write is atomic, and the
//! client sees a unified diff. [`apply_edits`] is their core, and does no
//! I/O.
//!
//! # Matching
//!
//! Matching ignores the line-ending style. The file's text and both strings
//! of an edit are compared with every line ending as `\n`, so a model that
//! writes `\n` can edit a CRLF file. Only the matched text is replaced:
//! everything else, including the line endings of a file that mixes styles,
//! is kept byte for byte. Line breaks in the new text take the file's
//! dominant style.
//!
//! `old_string` must match exactly one place, counting overlapping matches,
//! unless `replace_all` is set. Then every match is replaced, scanning from
//! the start of the file without overlaps. When `old_string` matches
//! nowhere, the error says whether it would match without the line-number
//! prefixes that the read tool adds, or with different indentation, since
//! those are the usual mistakes.
//!
//! Edits in a sequence apply in order, each to the text the ones before it
//! left. If any fails, [`apply_edits`] returns the failure and the tools
//! write nothing.
//!
//! Like the write tool, both refuse a path that the model may not see at any
//! hop of its symbolic-link resolution (#745).

use std::borrow::Cow;
use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use verona_tools::context::ToolContext;
use verona_tools::meta::{FileAccess, ToolMeta};
use verona_tools::result::{ClientRendering, FileDiff, ToolError, ToolResult};
use verona_tools::tool::Tool;
use verona_types::{BuiltinTool, ByteSize, LineNumber};

use crate::detect::FileLimits;
use crate::state::{FileStateTracker, StaleFile, WriteCheck};
use crate::structural::Dialect;
use crate::text::{self, LineEnding, convert_line_endings, normalize_line_endings};
use crate::visibility::PathVisibility;
use crate::write::{self, Target, plural};

/// One exact replacement in a file.
///
/// It deserializes from the JSON the edit tools take:
/// `{"old_string": ..., "new_string": ..., "replace_all": false}`, where
/// `replace_all` is optional.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Deserialize)]
pub struct Edit {
    /// The text to replace, as it is in the file apart from line endings.
    pub old_string: String,
    /// The text to put in its place.
    pub new_string: String,
    /// Whether to replace every match. When false, `old_string` must match
    /// exactly one place.
    #[serde(default)]
    pub replace_all: bool,
}

impl Edit {
    /// An edit that replaces the one match of `old_string` with
    /// `new_string`.
    #[must_use]
    pub fn new(old_string: impl Into<String>, new_string: impl Into<String>) -> Self {
        Self {
            old_string: old_string.into(),
            new_string: new_string.into(),
            replace_all: false,
        }
    }

    /// Sets whether every match is replaced.
    #[must_use]
    pub fn with_replace_all(mut self, replace_all: bool) -> Self {
        self.replace_all = replace_all;
        self
    }

    /// Checks the edit before it meets a file.
    ///
    /// # Errors
    ///
    /// [`EditError::EmptyOldString`] when `old_string` is empty, and
    /// [`EditError::NoChange`] when the two strings are the same apart from
    /// line endings.
    pub fn validate(&self) -> Result<(), EditError> {
        if self.old_string.is_empty() {
            Err(EditError::EmptyOldString)
        } else if normalize_line_endings(&self.old_string)
            == normalize_line_endings(&self.new_string)
        {
            Err(EditError::NoChange)
        } else {
            Ok(())
        }
    }
}

/// A near miss that explains why `old_string` matched nowhere.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NearMatch {
    /// `old_string` matches once the line-number prefixes that the read tool
    /// puts before each line (spaces, digits and a tab) are removed.
    LineNumberPrefixes,
    /// The lines of `old_string` match lines of the file apart from
    /// indentation and trailing whitespace.
    Whitespace {
        /// The line where the match starts.
        line: LineNumber,
    },
}

/// Why an edit could not be applied. The messages are written for the
/// model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditError {
    /// `old_string` is empty.
    EmptyOldString,
    /// `old_string` and `new_string` are the same apart from line endings.
    NoChange,
    /// `old_string` matches nowhere.
    NotFound {
        /// A near miss that explains why, when one was found.
        near: Option<NearMatch>,
    },
    /// `old_string` matches more than one place and `replace_all` is not
    /// set.
    Ambiguous {
        /// How many places it matches, counting overlapping matches.
        count: usize,
        /// The line where each match starts, counted from 1.
        lines: Vec<usize>,
    },
}

impl fmt::Display for EditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyOldString => f.write_str(
                "old_string is empty. To create a file or replace all of its contents, use write.",
            ),
            Self::NoChange => f.write_str(
                "old_string and new_string are the same, so the edit would change nothing.",
            ),
            Self::NotFound { near: None } => f.write_str(
                "old_string was not found in the file. Copy it from the file exactly, including whitespace and indentation.",
            ),
            Self::NotFound {
                near: Some(NearMatch::LineNumberPrefixes),
            } => f.write_str(
                "old_string was not found in the file. It seems to include the line numbers that read puts before each line; leave them out, since they are not part of the file.",
            ),
            Self::NotFound {
                near: Some(NearMatch::Whitespace { line }),
            } => write!(
                f,
                "old_string was not found in the file. Text that matches apart from indentation or trailing whitespace starts at line {line}; copy its whitespace exactly."
            ),
            Self::Ambiguous { count, lines } => write!(
                f,
                "old_string matches {count} places in the file, at {}. Include more of the surrounding text so that it matches only one, or set replace_all to change every match.",
                list_lines(lines)
            ),
        }
    }
}

impl std::error::Error for EditError {}

/// An edit in a sequence that could not be applied, from [`apply_edits`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditFailure {
    /// The failed edit's position in the sequence, counted from 0.
    pub index: usize,
    /// Why it failed.
    pub error: EditError,
}

impl fmt::Display for EditFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "edit {} failed: {}", self.index + 1, self.error)
    }
}

impl std::error::Error for EditFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

/// The result of [`apply_edits`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Applied {
    /// The edited text. Outside the replaced text, it is the original byte
    /// for byte.
    pub text: String,
    /// For each edit, in order, the line where each of its replacements
    /// starts, counted from 1 in the text as it stood right after that edit.
    pub replacements: Vec<Vec<usize>>,
}

impl Applied {
    /// How many replacements the edits made in all.
    #[must_use]
    pub fn replacement_count(&self) -> usize {
        self.replacements.iter().map(Vec::len).sum()
    }
}

/// Applies `edits` to `text` in order, each to the text the ones before it
/// left. Line breaks in new text are written as `line_ending`, normally the
/// file's [`TextFormat::line_ending`](crate::text::TextFormat::line_ending).
/// See the [module documentation](self) for how matching works.
///
/// ```
/// use verona_tools_fs::edit::{Edit, apply_edits};
/// use verona_tools_fs::text::LineEnding;
///
/// let applied = apply_edits(
///     "fn one() {}\r\nfn two() {}\r\n",
///     LineEnding::CrLf,
///     &[Edit::new("fn two() {}\n", "fn two() {}\nfn three() {}\n")],
/// )
/// .expect("applies");
/// assert_eq!(applied.text, "fn one() {}\r\nfn two() {}\r\nfn three() {}\r\n");
/// assert_eq!(applied.replacements, [vec![2]]);
/// ```
///
/// # Errors
///
/// Fails with the first edit that is invalid on its own (see
/// [`Edit::validate`]), and otherwise with the first edit that does not
/// apply. Nothing is returned for a failed sequence, so a caller that writes
/// only on success applies all of the edits or none.
pub fn apply_edits(
    text: &str,
    line_ending: LineEnding,
    edits: &[Edit],
) -> Result<Applied, EditFailure> {
    for (index, edit) in edits.iter().enumerate() {
        edit.validate()
            .map_err(|error| EditFailure { index, error })?;
    }
    let mut current = Cow::Borrowed(text);
    let mut replacements = Vec::with_capacity(edits.len());
    for (index, edit) in edits.iter().enumerate() {
        let (next, lines) =
            apply_one(&current, line_ending, edit).map_err(|error| EditFailure { index, error })?;
        current = Cow::Owned(next);
        replacements.push(lines);
    }
    Ok(Applied {
        text: current.into_owned(),
        replacements,
    })
}

/// Applies one valid edit, returning the new text and the line where each
/// replacement starts in it.
fn apply_one(
    text: &str,
    line_ending: LineEnding,
    edit: &Edit,
) -> Result<(String, Vec<usize>), EditError> {
    let view = Normalized::new(text);
    let old = normalize_line_endings(&edit.old_string);
    let new = normalize_line_endings(&edit.new_string);
    let starts = if edit.replace_all {
        view.text
            .match_indices(old.as_ref())
            .map(|(at, _)| at)
            .collect()
    } else {
        find_overlapping(&view.text, &old)
    };
    if starts.is_empty() {
        return Err(EditError::NotFound {
            near: near_match(&view.text, &old),
        });
    }
    if starts.len() > 1 && !edit.replace_all {
        return Err(EditError::Ambiguous {
            count: starts.len(),
            lines: line_numbers(&view.text, &starts),
        });
    }

    let changes = starts
        .into_iter()
        .map(|at| (at..at + old.len(), new.as_ref()));
    Ok(splice(text, &view, line_ending, changes))
}

/// Apply ordered, disjoint replacements to the original file. Offsets in
/// each plan refer to the normalized view of that same original.
fn splice<'a>(
    text: &str,
    view: &Normalized<'_>,
    ending: LineEnding,
    changes: impl Iterator<Item = (std::ops::Range<usize>, &'a str)>,
) -> (String, Vec<usize>) {
    let mut out = String::with_capacity(text.len());
    let mut lines = Vec::new();
    let (mut copied, mut scanned) = (0, 0);
    let mut line = 1;
    for (range, replacement) in changes {
        line += view.text[scanned..range.start].matches('\n').count();
        lines.push(line);
        line += replacement.matches('\n').count();
        scanned = range.end;
        out.push_str(&text[copied..view.original(range.start)]);
        out.push_str(&convert_line_endings(replacement, ending));
        copied = view.original(scanned);
    }
    out.push_str(&text[copied..]);
    (out, lines)
}

fn apply_structural(
    decoded: &text::Decoded,
    dialect: Dialect,
    edit: &Edit,
    limits: FileLimits,
) -> Result<Applied, ToolError> {
    let view = Normalized::new(&decoded.text);
    let query = dialect.query(&normalize_line_endings(&edit.old_string))?;
    let edits = query
        .plan(
            &view.text,
            &normalize_line_endings(&edit.new_string),
            edit.replace_all,
            // A cap larger than memory can hold caps nothing.
            limits.max_text_bytes.to_usize().unwrap_or(usize::MAX),
        )
        .map_err(|error| ToolError::failed(error.to_string()))?;
    let (text, lines) = splice(
        &decoded.text,
        &view,
        decoded.format.line_ending,
        edits
            .iter()
            .map(|change| (change.range.clone(), change.text.as_str())),
    );
    Ok(Applied {
        text,
        replacements: vec![lines],
    })
}

/// A text with every line ending as `\n`, and the way back to offsets in the
/// original.
///
/// A lone `\r` becomes a `\n` of the same length, so only `\r\n` shifts
/// offsets, by one byte each.
struct Normalized<'a> {
    text: Cow<'a, str>,
    /// The offsets in `text` of the `\n`s that stand for a `\r\n`, in order.
    crlf: Vec<usize>,
}

impl<'a> Normalized<'a> {
    fn new(original: &'a str) -> Self {
        if !original.contains('\r') {
            return Self {
                text: Cow::Borrowed(original),
                crlf: Vec::new(),
            };
        }
        let mut text = String::with_capacity(original.len());
        let mut crlf = Vec::new();
        let mut rest = 0;
        for (at, _) in original.match_indices('\r') {
            text.push_str(&original[rest..at]);
            if original[at + 1..].starts_with('\n') {
                crlf.push(text.len());
                rest = at + 2;
            } else {
                rest = at + 1;
            }
            text.push('\n');
        }
        text.push_str(&original[rest..]);
        Self {
            text: Cow::Owned(text),
            crlf,
        }
    }

    /// The offset in the original of `offset` in the normalized text. An
    /// offset at a `\n` that stands for a `\r\n` maps to the `\r`, and the
    /// offset after it to after the `\n`.
    fn original(&self, offset: usize) -> usize {
        offset + self.crlf.partition_point(|&at| at < offset)
    }
}

/// The start of every match of a non-empty `needle`, including matches that
/// overlap.
fn find_overlapping(haystack: &str, needle: &str) -> Vec<usize> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(at) = haystack[from..].find(needle).map(|at| from + at) {
        found.push(at);
        from = at + haystack[at..].chars().next().map_or(1, char::len_utf8);
    }
    found
}

/// The line, counted from 1, of each offset in `starts`, which are in
/// increasing order.
fn line_numbers(text: &str, starts: &[usize]) -> Vec<usize> {
    let (mut line, mut scanned) = (1, 0);
    starts
        .iter()
        .map(|&start| {
            line += text[scanned..start].matches('\n').count();
            scanned = start;
            line
        })
        .collect()
}

/// Looks for the usual reasons a copied `old_string` matches nowhere in
/// `text`. Both use `\n` line endings.
fn near_match(text: &str, old: &str) -> Option<NearMatch> {
    if let Some(stripped) = strip_line_numbers(old)
        && text.contains(stripped.as_str())
    {
        return Some(NearMatch::LineNumberPrefixes);
    }
    whitespace_match(text, old).map(|line| NearMatch::Whitespace { line })
}

/// `old` without the line-number prefix the read tool puts before each line
/// (spaces, digits, then a tab), or `None` when some line has no such
/// prefix.
fn strip_line_numbers(old: &str) -> Option<String> {
    let mut stripped = String::with_capacity(old.len());
    for line in old.split_inclusive('\n') {
        let unpadded = line.trim_start_matches(' ');
        let body = unpadded.trim_start_matches(|c: char| c.is_ascii_digit());
        if body.len() == unpadded.len() {
            return None;
        }
        stripped.push_str(body.strip_prefix('\t')?);
    }
    (!stripped.is_empty()).then_some(stripped)
}

/// The line where the lines of `old`, ignoring blank lines at either end,
/// match lines of `text` apart from leading and trailing whitespace.
fn whitespace_match(text: &str, old: &str) -> Option<LineNumber> {
    let wanted: Vec<&str> = old.lines().map(str::trim).collect();
    let first = wanted.iter().position(|line| !line.is_empty())?;
    let last = wanted.iter().rposition(|line| !line.is_empty())?;
    let wanted = &wanted[first..=last];
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    lines
        .windows(wanted.len())
        .position(|window| window == wanted)
        .map(|index| LineNumber::FIRST.saturating_add(index as u64))
}

/// `line 4`, `lines 4 and 9`, `lines 4, 9 and 30`, listing at most ten
/// distinct lines.
fn list_lines(lines: &[usize]) -> String {
    const SHOWN: usize = 10;
    let mut distinct = lines.to_vec();
    distinct.dedup();
    let shown: Vec<String> = distinct
        .iter()
        .take(SHOWN)
        .map(ToString::to_string)
        .collect();
    let more = distinct.len().saturating_sub(SHOWN);
    match shown.split_last() {
        None => "no line".to_owned(),
        Some((only, [])) => format!("line {only}"),
        Some((last, init)) if more == 0 => format!("lines {} and {last}", init.join(", ")),
        Some(_) => format!(
            "lines {} and {}",
            shown.join(", "),
            plural(more, "other line")
        ),
    }
}

const EDIT_DESCRIPTION: &str = "\
Replaces text in an existing file.

- Read the file first. The edit is refused if the file has not been read, or \
has changed since it was last read.
- In exact mode (default), old_string must match the file's text exactly, including indentation and \
other whitespace. Copy it from what read showed, without the line number and \
tab that read puts before each line.
- Set structural to rust or python to match old_string as a code pattern and \
use its captures in new_string, e.g. old($A) to new($A). Only complete syntax \
is editable. Nested matches use the outermost node.
- old_string must match exactly one place in the file. Include a few lines \
around the change to make it unique, or set replace_all to change every \
match, for example to rename something throughout the file.
- To make several changes to one file, use multi_edit. To create a file, use \
write.
- The file keeps its encoding and line endings. Use \\n for line breaks in \
new_string.";

const MULTI_EDIT_DESCRIPTION: &str = "\
Makes several exact-text replacements in one file, all or nothing.

- Read the file first. The call is refused if the file has not been read, or \
has changed since it was last read.
- The edits apply in order, each to the text the edits before it left. A \
later edit can match text an earlier one inserted, and cannot match text an \
earlier one replaced.
- Each edit follows the rules of edit: old_string must match the file's text \
exactly, and exactly one place unless replace_all is set, and new_string must \
differ from it.
- If any edit fails, none are applied and the file is left as it was.
- The file keeps its encoding and line endings. Use \\n for line breaks in \
new_string.";

/// The JSON Schema properties of one edit.
fn edit_properties() -> Value {
    json!({
        "old_string": {
            "type": "string",
            "description": "The exact text to replace."
        },
        "new_string": {
            "type": "string",
            "description": "The text to replace it with. It must differ from old_string."
        },
        "replace_all": {
            "type": "boolean",
            "default": false,
            "description": "Replace every match of old_string, instead of requiring exactly one."
        }
    })
}

/// The JSON Schema for the `path` argument.
fn path_property() -> Value {
    json!({
        "type": "string",
        "description": "The file to edit: a path relative to the workspace root, or an absolute path inside the workspace."
    })
}

/// Replaces exact text in an existing file.
///
/// The tool is named `edit`. It takes a `path`, relative to the
/// environment's primary root or absolute within its roots, and the fields
/// of one [`Edit`]. The file must have been read, in whole or in part, and
/// be unchanged since. See the [module documentation](self) for how
/// matching works and [`crate::write`] for the rules all the file-changing
/// tools follow.
///
/// The tool needs an `Arc<dyn Environment>` in its [`ToolContext`].
#[derive(Debug)]
pub struct EditTool {
    files: Arc<FileStateTracker>,
    limits: FileLimits,
    visibility: PathVisibility,
    description: String,
}

impl EditTool {
    /// An edit tool that checks and records writes in `files`, the tracker
    /// the read tool records into.
    #[must_use]
    pub fn new(files: Arc<FileStateTracker>) -> Self {
        Self {
            files,
            limits: FileLimits::default(),
            visibility: PathVisibility::default(),
            description: String::new(),
        }
        .with_visibility(PathVisibility::default())
    }

    /// Asks this filter which paths are off limits, the one that every tool
    /// of the session shares.
    #[must_use]
    pub fn with_visibility(mut self, visibility: PathVisibility) -> Self {
        self.description = write::describe(EDIT_DESCRIPTION, &visibility, "edited");
        self.visibility = visibility;
        self
    }

    /// Uses these size limits. A file over [`FileLimits::max_text_bytes`]
    /// cannot be edited.
    #[must_use]
    pub const fn with_limits(mut self, limits: FileLimits) -> Self {
        self.limits = limits;
        self
    }
}

/// The edit tool's arguments.
#[derive(Debug, Deserialize)]
struct EditArgs {
    path: String,
    structural: Option<Dialect>,
    #[serde(flatten)]
    edit: Edit,
}

#[async_trait]
impl Tool for EditTool {
    fn name(&self) -> &'static str {
        BuiltinTool::Edit.name()
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn input_schema(&self) -> Value {
        let mut properties = edit_properties();
        properties["structural"] = Dialect::schema();
        properties["old_string"]["description"] =
            json!("Exact text or, with structural, a code pattern.");
        properties["new_string"]["description"] =
            json!("Replacement text or, with structural, a template using the pattern's captures.");
        properties["path"] = path_property();
        json!({
            "type": "object",
            "properties": properties,
            "required": ["path", "old_string", "new_string"],
            "additionalProperties": false
        })
    }

    fn output_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "The file, relative to the workspace root when it is inside it."},
                "replacements": {"type": "integer", "description": "How many matches were replaced."},
                "lines": {
                    "type": "array",
                    "items": {"type": "integer"},
                    "description": "The line where each replacement starts in the edited file, counted from 1."
                }
            },
            "required": ["path", "replacements", "lines"]
        }))
    }

    fn meta(&self) -> ToolMeta {
        ToolMeta::conservative()
            .with_files(FileAccess::Edit)
            .with_open_world(false)
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        let EditArgs {
            path,
            structural,
            edit,
        } = write::parse_args(args)?;
        edit.validate()
            .map_err(|error| ToolError::invalid_arguments(error.to_string()))?;
        let changes = match structural {
            Some(dialect) => Changes::Structural(dialect, edit),
            None => Changes::Exact(std::slice::from_ref(&edit)),
        };
        let edited = edit_file(ctx, self.settings(), &path, changes).await?;
        let lines = edited.applied.replacements.concat();
        let summary = format!(
            "Edited {}: replaced {} at {}.",
            edited.target.display,
            plural(lines.len(), "occurrence"),
            list_lines(&lines)
        );
        Ok(ToolResult::text(summary)
            .with_structured(json!({
                "path": edited.target.display,
                "replacements": lines.len(),
                "lines": lines,
            }))
            .with_rendering(edited.rendering()))
    }
}

/// Makes several exact-text replacements in one file, all or nothing.
///
/// The tool is named `multi_edit`. It takes a `path`, relative to the
/// environment's primary root or absolute within its roots, and a non-empty
/// list of `edits`, each with the fields of one [`Edit`]. The edits apply in
/// order with [`apply_edits`], and the file is written only if every one
/// applies. See [`EditTool`] for the other rules.
///
/// The tool needs an `Arc<dyn Environment>` in its [`ToolContext`].
#[derive(Debug)]
pub struct MultiEditTool {
    files: Arc<FileStateTracker>,
    limits: FileLimits,
    visibility: PathVisibility,
    description: String,
}

impl MultiEditTool {
    /// A multi-edit tool that checks and records writes in `files`, the
    /// tracker the read tool records into.
    #[must_use]
    pub fn new(files: Arc<FileStateTracker>) -> Self {
        Self {
            files,
            limits: FileLimits::default(),
            visibility: PathVisibility::default(),
            description: String::new(),
        }
        .with_visibility(PathVisibility::default())
    }

    /// Asks this filter which paths are off limits, the one that every tool
    /// of the session shares.
    #[must_use]
    pub fn with_visibility(mut self, visibility: PathVisibility) -> Self {
        self.description = write::describe(MULTI_EDIT_DESCRIPTION, &visibility, "edited");
        self.visibility = visibility;
        self
    }

    /// Uses these size limits. A file over [`FileLimits::max_text_bytes`]
    /// cannot be edited.
    #[must_use]
    pub const fn with_limits(mut self, limits: FileLimits) -> Self {
        self.limits = limits;
        self
    }
}

/// The multi-edit tool's arguments.
#[derive(Debug, Deserialize)]
struct MultiEditArgs {
    path: String,
    edits: Vec<Edit>,
}

#[async_trait]
impl Tool for MultiEditTool {
    fn name(&self) -> &'static str {
        BuiltinTool::MultiEdit.name()
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": path_property(),
                "edits": {
                    "type": "array",
                    "minItems": 1,
                    "description": "The edits to make, in order.",
                    "items": {
                        "type": "object",
                        "properties": edit_properties(),
                        "required": ["old_string", "new_string"],
                        "additionalProperties": false
                    }
                }
            },
            "required": ["path", "edits"],
            "additionalProperties": false
        })
    }

    fn output_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "The file, relative to the workspace root when it is inside it."},
                "edits": {"type": "integer", "description": "How many edits were applied."},
                "replacements": {"type": "integer", "description": "How many matches the edits replaced in all."}
            },
            "required": ["path", "edits", "replacements"]
        }))
    }

    fn meta(&self) -> ToolMeta {
        ToolMeta::conservative()
            .with_files(FileAccess::Edit)
            .with_open_world(false)
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        let MultiEditArgs { path, edits } = write::parse_args(args)?;
        if edits.is_empty() {
            return Err(ToolError::invalid_arguments(
                "edits is empty. Give at least one edit.",
            ));
        }
        for (index, edit) in edits.iter().enumerate() {
            edit.validate().map_err(|error| {
                ToolError::invalid_arguments(format!(
                    "edit {} of {}: {error}",
                    index + 1,
                    edits.len()
                ))
            })?;
        }
        let edited = edit_file(ctx, self.settings(), &path, Changes::Exact(&edits)).await?;
        let count = edited.applied.replacement_count();
        let summary = format!(
            "Edited {}: applied {}, replacing {}.",
            edited.target.display,
            plural(edits.len(), "edit"),
            plural(count, "occurrence")
        );
        Ok(ToolResult::text(summary)
            .with_structured(json!({
                "path": edited.target.display,
                "edits": edits.len(),
                "replacements": count,
            }))
            .with_rendering(edited.rendering()))
    }
}

/// A file the edit tools changed.
struct Edited {
    target: Target,
    applied: Applied,
    /// The change as a unified diff.
    diff: String,
}

impl Edited {
    fn rendering(&self) -> ClientRendering {
        ClientRendering::Diff {
            files: vec![FileDiff::new(&self.target.display, &self.diff)],
        }
    }
}

/// Reads the file at `path`, checks that the agent's view of it is current,
/// applies `edits`, and writes the result. Nothing is written unless every
/// edit applies.
enum Changes<'a> {
    Exact(&'a [Edit]),
    Structural(Dialect, Edit),
}

/// What the edit tools share: the tracker, the size limits and the ignore
/// rules.
#[derive(Clone, Copy)]
struct Settings<'a> {
    files: &'a FileStateTracker,
    limits: FileLimits,
    visibility: &'a PathVisibility,
}

impl EditTool {
    fn settings(&self) -> Settings<'_> {
        Settings {
            files: &self.files,
            limits: self.limits,
            visibility: &self.visibility,
        }
    }
}

impl MultiEditTool {
    fn settings(&self) -> Settings<'_> {
        Settings {
            files: &self.files,
            limits: self.limits,
            visibility: &self.visibility,
        }
    }
}

async fn edit_file(
    ctx: &ToolContext,
    settings: Settings<'_>,
    path: &str,
    changes: Changes<'_>,
) -> Result<Edited, ToolError> {
    let Settings {
        files,
        limits,
        visibility,
    } = settings;
    let env = write::environment(ctx)?.as_ref();
    let target = Target::resolve(env, path, visibility).await?;
    let Some(existing) = write::load(env, &target, limits).await? else {
        let missing = files.check_write(&target.path, &target.display, None);
        return Err(ToolError::failed(match missing {
            Err(deleted) => deleted.to_string(),
            Ok(_) => format!(
                "{} does not exist. Check the path, or use write to create a new file.",
                target.display
            ),
        }));
    };
    let seen = match files.check_write(&target.path, &target.display, Some(&existing.snapshot)) {
        Ok(WriteCheck::Unchanged(record)) => record.range,
        // Only a missing file counts as new, and this one exists.
        Ok(WriteCheck::NewFile) => {
            let shown = target.display;
            return Err(ToolError::failed(StaleFile::NotRead { shown }.to_string()));
        }
        Err(error) => return Err(ToolError::failed(error.to_string())),
    };

    let decoded = text::decode_for_edit(&target.display, &existing.bytes)
        .map_err(|error| ToolError::failed(error.to_string()))?;

    let structural = matches!(changes, Changes::Structural(..));
    let (decoded, applied) = match changes {
        Changes::Exact(edits) => {
            let applied = apply_edits(&decoded.text, decoded.format.line_ending, edits)
                .map_err(|failure| ToolError::failed(failure_message(&failure, edits.len())))?;
            (decoded, applied)
        }
        Changes::Structural(dialect, edit) => {
            ctx.check_cancelled()?;
            tokio::task::spawn_blocking(move || {
                let applied = apply_structural(&decoded, dialect, &edit, limits)?;
                Ok::<_, ToolError>((decoded, applied))
            })
            .await
            .map_err(|error| ToolError::failed(error.to_string()))??
        }
    };
    let bytes = decoded
        .format
        .encode_verbatim(&applied.text)
        .map_err(|error| write::encode_error(&target, &error))?;
    if structural {
        limits
            .check(ByteSize::from_len(bytes.len()))
            .map_err(|error| ToolError::failed(error.to_string()))?;
        // Parsing the original and the result can outlast a concurrent
        // change. Compare the file with the actual input to this plan.
        ctx.check_cancelled()?;
        let current = write::load(env, &target, limits).await?;
        if current.is_none_or(|file| !existing.snapshot.same_contents(&file.snapshot)) {
            return Err(ToolError::failed(format!(
                "{} changed while planning the edit. Read it again before changing it.",
                target.display,
            )));
        }
    }
    if bytes == existing.bytes {
        return Err(ToolError::failed(format!(
            "The edits cancel out and leave {} as it was, so nothing was written.",
            target.display
        )));
    }

    ctx.check_cancelled()?;
    write::commit(env, files, &target, &bytes, seen).await?;
    let diff = write::diff_of_write(
        &target,
        Some(decoded.normalized().into_owned()),
        normalize_line_endings(&applied.text).into_owned(),
    )
    .await?;
    Ok(Edited {
        target,
        applied,
        diff,
    })
}

/// The model-facing message for a failed edit. A lone edit's error stands
/// alone; an edit in a longer sequence is named, and the message says
/// nothing was applied.
fn failure_message(failure: &EditFailure, total: usize) -> String {
    if total == 1 {
        return failure.error.to_string();
    }
    let order = if failure.index > 0 && matches!(failure.error, EditError::NotFound { .. }) {
        " The edits apply in order, so an earlier edit may have changed the text this one looks for."
    } else {
        ""
    };
    format!(
        "Edit {} of {total} failed: {}{order} No edits were applied, and the file is unchanged.",
        failure.index + 1,
        failure.error
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tokio_util::sync::CancellationToken;
    use verona_tools::meta::ConcurrencyClass;

    use super::*;
    use crate::read::ReadTool;
    use crate::state::ReadRange;
    use crate::write::WriteTool;
    use crate::write::testing::{Workspace, with_one_blocking_thread};

    fn apply(text: &str, ending: LineEnding, edits: &[Edit]) -> Result<Applied, EditFailure> {
        apply_edits(text, ending, edits)
    }

    fn apply_one_lf(text: &str, edit: Edit) -> Result<String, EditError> {
        apply(text, LineEnding::Lf, &[edit])
            .map(|applied| applied.text)
            .map_err(|failure| failure.error)
    }

    // The pure core.

    #[test]
    fn a_unique_match_is_replaced() {
        let applied = apply(
            "one\ntwo\nthree\n",
            LineEnding::Lf,
            &[Edit::new("two", "2\n2.5")],
        )
        .unwrap();
        assert_eq!(applied.text, "one\n2\n2.5\nthree\n");
        assert_eq!(applied.replacements, [vec![2]]);
        assert_eq!(applied.replacement_count(), 1);
    }

    #[test]
    fn a_non_unique_match_is_refused() {
        let text = "let a = 1;\nlet b = 1;\nfoo();\nlet c = 1;\n";
        let error = apply_one_lf(text, Edit::new(" = 1;", " = 2;")).unwrap_err();
        assert_eq!(
            error,
            EditError::Ambiguous {
                count: 3,
                lines: vec![1, 2, 4],
            }
        );
        assert_eq!(
            error.to_string(),
            "old_string matches 3 places in the file, at lines 1, 2 and 4. Include more of the surrounding text so that it matches only one, or set replace_all to change every match."
        );
        // More context makes it unique.
        assert_eq!(
            apply_one_lf(text, Edit::new("let b = 1;", "let b = 2;")).unwrap(),
            "let a = 1;\nlet b = 2;\nfoo();\nlet c = 1;\n"
        );
    }

    #[test]
    fn overlapping_matches_count_as_ambiguous() {
        assert_eq!(
            apply_one_lf("aaa", Edit::new("aa", "b")),
            Err(EditError::Ambiguous {
                count: 2,
                lines: vec![1, 1],
            })
        );
        assert!(
            EditError::Ambiguous {
                count: 2,
                lines: vec![1, 1]
            }
            .to_string()
            .contains("matches 2 places in the file, at line 1.")
        );
        // Stepping over a multi-byte character must land on a boundary.
        assert_eq!(
            apply_one_lf("ééé", Edit::new("éé", "e")),
            Err(EditError::Ambiguous {
                count: 2,
                lines: vec![1, 1],
            })
        );
    }

    #[test]
    fn replace_all_replaces_every_match() {
        let applied = apply(
            "use old;\nold();\nx\nold();\n",
            LineEnding::Lf,
            &[Edit::new("old", "new_name").with_replace_all(true)],
        )
        .unwrap();
        assert_eq!(applied.text, "use new_name;\nnew_name();\nx\nnew_name();\n");
        assert_eq!(applied.replacements, [vec![1, 2, 4]]);

        // Without overlaps, from the start.
        assert_eq!(
            apply_one_lf("xxx", Edit::new("xx", "y").with_replace_all(true)).unwrap(),
            "yx"
        );
    }

    #[test]
    fn replacement_lines_account_for_earlier_replacements() {
        let applied = apply(
            "x\nx\nx\n",
            LineEnding::Lf,
            &[Edit::new("x\n", "y\nz\n").with_replace_all(true)],
        )
        .unwrap();
        assert_eq!(applied.text, "y\nz\ny\nz\ny\nz\n");
        assert_eq!(applied.replacements, [vec![1, 3, 5]]);

        let applied = apply(
            "a\nx\nb\nx\n",
            LineEnding::Lf,
            &[Edit::new("a\nx\n", "x\n")],
        )
        .unwrap();
        assert_eq!(applied.text, "x\nb\nx\n");
        assert_eq!(applied.replacements, [vec![1]]);
    }

    #[test]
    fn crlf_is_preserved() {
        let text = "fn main() {\r\n    one();\r\n    two();\r\n}\r\n";
        let applied = apply(
            text,
            LineEnding::CrLf,
            &[Edit::new(
                "    one();\n    two();\n",
                "    one();\n    three();\n    two();\n",
            )],
        )
        .unwrap();
        assert_eq!(
            applied.text,
            "fn main() {\r\n    one();\r\n    three();\r\n    two();\r\n}\r\n"
        );
        assert_eq!(applied.replacements, [vec![2]]);

        // A model that sends CRLF itself matches too.
        let applied = apply(
            text,
            LineEnding::CrLf,
            &[Edit::new("one();\r\n", "uno();\r\n")],
        )
        .unwrap();
        assert_eq!(
            applied.text,
            "fn main() {\r\n    uno();\r\n    two();\r\n}\r\n"
        );
    }

    #[test]
    fn mixed_line_endings_are_kept_outside_the_edit() {
        let text = "a\r\nb\nc\r\nd\r";
        let applied = apply(text, LineEnding::CrLf, &[Edit::new("b", "x\ny")]).unwrap();
        // The new line break takes the dominant style; the others stay.
        assert_eq!(applied.text, "a\r\nx\r\ny\nc\r\nd\r");

        // A match that spans line endings of different styles.
        let applied = apply(text, LineEnding::CrLf, &[Edit::new("b\nc\nd", "z")]).unwrap();
        assert_eq!(applied.text, "a\r\nz\r");
    }

    #[test]
    fn lone_cr_files_are_edited_in_place() {
        let applied = apply(
            "one\rtwo\rthree\r",
            LineEnding::Cr,
            &[Edit::new("two\n", "2\n2b\n")],
        )
        .unwrap();
        assert_eq!(applied.text, "one\r2\r2b\rthree\r");
        assert_eq!(applied.replacements, [vec![2]]);
    }

    #[test]
    fn edits_apply_in_order() {
        let applied = apply(
            "cat cat\ndog\n",
            LineEnding::Lf,
            &[
                Edit::new("dog", "dog\nbird"),
                // Matches text the first edit inserted.
                Edit::new("dog\nbird", "cat"),
                Edit::new("cat", "cow").with_replace_all(true),
            ],
        )
        .unwrap();
        assert_eq!(applied.text, "cow cow\ncow\n");
        assert_eq!(applied.replacements, [vec![2], vec![2], vec![1, 1, 2]]);
        assert_eq!(applied.replacement_count(), 5);
    }

    #[test]
    fn a_failed_sequence_names_the_edit_that_failed() {
        let failure = apply(
            "one\ntwo\n",
            LineEnding::Lf,
            &[Edit::new("one", "1"), Edit::new("three", "3")],
        )
        .unwrap_err();
        assert_eq!(failure.index, 1);
        assert_eq!(failure.error, EditError::NotFound { near: None });
        assert_eq!(
            failure.to_string(),
            "edit 2 failed: old_string was not found in the file. Copy it from the file exactly, including whitespace and indentation."
        );
    }

    #[test]
    fn invalid_edits_are_refused_before_any_applies() {
        let failure = apply(
            "x",
            LineEnding::Lf,
            &[Edit::new("missing", "y"), Edit::new("", "y")],
        )
        .unwrap_err();
        assert_eq!(failure.index, 1);
        assert_eq!(failure.error, EditError::EmptyOldString);

        assert_eq!(
            Edit::new("a\r\nb", "a\nb").validate(),
            Err(EditError::NoChange)
        );
        assert_eq!(Edit::new("a", "b").validate(), Ok(()));
    }

    #[test]
    fn line_number_prefixes_are_diagnosed() {
        let text = "fn main() {\n    run();\n}\n";
        let error = apply_one_lf(text, Edit::new("  2\t    run();\n  3\t}", "")).unwrap_err();
        assert_eq!(
            error,
            EditError::NotFound {
                near: Some(NearMatch::LineNumberPrefixes)
            }
        );
        assert!(error.to_string().contains("leave them out"), "{error}");
    }

    #[test]
    fn whitespace_differences_are_diagnosed() {
        let text = "fn main() {\n    if x {\n        run();\n    }\n}\n";
        let error =
            apply_one_lf(text, Edit::new("\nif x {\n    run();\n}\n", "if y {}\n")).unwrap_err();
        assert_eq!(
            error,
            EditError::NotFound {
                near: Some(NearMatch::Whitespace {
                    line: LineNumber::FIRST.saturating_add(1)
                })
            }
        );
        assert!(error.to_string().contains("starts at line 2"), "{error}");

        let error = apply_one_lf(text, Edit::new("nothing like it", "x")).unwrap_err();
        assert_eq!(error, EditError::NotFound { near: None });
    }

    #[test]
    fn lines_are_listed_briefly() {
        assert_eq!(list_lines(&[7]), "line 7");
        assert_eq!(list_lines(&[3, 3, 9]), "lines 3 and 9");
        assert_eq!(
            list_lines(&(1..=13).collect::<Vec<_>>()),
            "lines 1, 2, 3, 4, 5, 6, 7, 8, 9, 10 and 3 other lines"
        );
        assert_eq!(
            list_lines(&(1..=11).collect::<Vec<_>>()),
            "lines 1, 2, 3, 4, 5, 6, 7, 8, 9, 10 and 1 other line"
        );
    }

    #[test]
    fn normalized_offsets_map_back() {
        let view = Normalized::new("a\r\nb\rc\r\n");
        assert_eq!(view.text, "a\nb\nc\n");
        assert_eq!(view.crlf, [1, 5]);
        let mapped: Vec<usize> = (0..=6).map(|offset| view.original(offset)).collect();
        assert_eq!(mapped, [0, 1, 3, 4, 5, 6, 8]);
    }

    // The tools.

    fn edit_tool(ws: &Workspace) -> EditTool {
        EditTool::new(Arc::clone(&ws.files))
    }

    fn multi_tool(ws: &Workspace) -> MultiEditTool {
        MultiEditTool::new(Arc::clone(&ws.files))
    }

    async fn edit(ws: &Workspace, args: Value) -> Result<ToolResult, ToolError> {
        edit_tool(ws).call(&ws.ctx, args).await
    }

    async fn multi(ws: &Workspace, args: Value) -> Result<ToolResult, ToolError> {
        multi_tool(ws).call(&ws.ctx, args).await
    }

    fn diff_of(result: &ToolResult) -> &str {
        match &result.rendering {
            Some(ClientRendering::Diff { files }) => {
                assert_eq!(files.len(), 1);
                &files[0].unified
            }
            other => panic!("expected a diff rendering, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn structural_search_then_read_and_rewrite_two_files_through_the_tools() {
        let ws = Workspace::new();
        ws.put("a.py", "# old(0)\r\nx = old(1)\r\n");
        ws.put("lib/b.py", "s = 'old(value)'\ny = old(α)\nz = old(2)\n");
        ws.put("extra.py", "s = 'old(value)'\n");
        ws.put("other.rs", "fn main() { old(1); }\n");
        let paths = crate::grep::GrepTool::new()
            .call(&ws.ctx, json!({"pattern":"old($A)","structural":"python"}))
            .await
            .unwrap()
            .joined_text();
        assert_eq!(paths, "a.py\nlib/b.py");
        let mut diffs = String::new();
        let read = ReadTool::new(Arc::clone(&ws.files));
        for path in paths.lines() {
            let args = json!({"path":path,"old_string":"old($A)","new_string":"new($A)",
                "replace_all":true,"structural":"python"});
            let denied = edit(&ws, args.clone()).await.unwrap_err();
            assert!(denied.to_string().contains("not been read"));
            read.call(&ws.ctx, json!({"path":path})).await.unwrap();
            let result = edit(&ws, args).await.unwrap();
            diffs.push_str(diff_of(&result));
        }
        assert_eq!(
            diffs,
            concat!(
                "--- a.py\n+++ a.py\n@@ -1,2 +1,2 @@\n # old(0)\n-x = old(1)\n+x = new(1)\n",
                "--- lib/b.py\n+++ lib/b.py\n@@ -1,3 +1,3 @@\n s = 'old(value)'\n",
                "-y = old(α)\n-z = old(2)\n+y = new(α)\n+z = new(2)\n",
            )
        );
        assert_eq!(ws.get("a.py"), b"# old(0)\r\nx = new(1)\r\n");
        assert_eq!(
            ws.get("lib/b.py"),
            "s = 'old(value)'\ny = new(α)\nz = new(2)\n".as_bytes()
        );
    }

    #[tokio::test]
    async fn structural_edits_refuse_stale_ambiguous_or_invalid_changes() {
        let ws = Workspace::new();
        let original = "fn f() {\r\n    old(1);\r\n    old(2);\n}\r\n";
        ws.put("f.rs", original);
        ws.read("f.rs").await;
        let mut args = json!({"path":"f.rs","structural":"rust","old_string":"old($A)","new_string":"new($A)"});
        assert!(
            edit(&ws, args.clone())
                .await
                .unwrap_err()
                .to_string()
                .contains("more than one")
        );
        args["replace_all"] = json!(true);
        for replacement in ["new(", "new($UNCAPTURED)"] {
            args["new_string"] = json!(replacement);
            assert!(edit(&ws, args.clone()).await.is_err());
            assert_eq!(ws.get("f.rs"), original.as_bytes());
        }
        args["new_string"] = json!("new($A)");
        ws.put("f.rs", "fn f() { old(3); }\n");
        assert!(
            edit(&ws, args.clone())
                .await
                .unwrap_err()
                .to_string()
                .contains("changed since")
        );
        assert_eq!(ws.get("f.rs"), b"fn f() { old(3); }\n");
        ws.put("f.rs", original);
        ws.read("f.rs").await;
        let result = edit(&ws, args).await.unwrap();
        assert_eq!(result.structured.unwrap()["lines"], json!([2, 3]));
        assert_eq!(
            ws.get("f.rs"),
            b"fn f() {\r\n    new(1);\r\n    new(2);\n}\r\n"
        );
    }

    #[tokio::test]
    async fn edit_replaces_text_and_renders_a_diff() {
        let ws = Workspace::new();
        ws.put("src/lib.rs", "fn one() {}\nfn two() {}\nfn three() {}\n");
        ws.read("src/lib.rs").await;
        let result = edit(
            &ws,
            json!({"path": "src/lib.rs", "old_string": "fn two() {}", "new_string": "fn two() -> u8 { 2 }"}),
        )
        .await
        .unwrap();
        assert!(!result.is_error);
        assert_eq!(
            result.joined_text(),
            "Edited src/lib.rs: replaced 1 occurrence at line 2."
        );
        assert_eq!(
            result.structured,
            Some(json!({"path": "src/lib.rs", "replacements": 1, "lines": [2]}))
        );
        assert_eq!(
            ws.get("src/lib.rs"),
            b"fn one() {}\nfn two() -> u8 { 2 }\nfn three() {}\n"
        );
        assert_eq!(
            diff_of(&result),
            "--- src/lib.rs\n+++ src/lib.rs\n@@ -1,3 +1,3 @@\n fn one() {}\n-fn two() {}\n+fn two() -> u8 { 2 }\n fn three() {}\n"
        );
    }

    #[tokio::test]
    async fn an_unread_file_is_not_edited() {
        let ws = Workspace::new();
        ws.put("a.txt", "hello\n");
        let error = edit(
            &ws,
            json!({"path": "a.txt", "old_string": "hello", "new_string": "bye"}),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "a.txt has not been read yet. Read it before changing it."
        );
        assert_eq!(ws.get("a.txt"), b"hello\n");
    }

    #[tokio::test]
    async fn a_stale_file_is_not_edited() {
        let ws = Workspace::new();
        ws.put("a.txt", "hello\nworld\n");
        ws.read("a.txt").await;
        // Another process changes the file after the read.
        ws.put("a.txt", "hello\nthere\n");
        let error = edit(
            &ws,
            json!({"path": "a.txt", "old_string": "hello", "new_string": "bye"}),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "a.txt has changed since it was last read, by the user or another process. Read it again before changing it."
        );
        assert_eq!(ws.get("a.txt"), b"hello\nthere\n");

        // Reading again makes it editable.
        ws.read("a.txt").await;
        edit(
            &ws,
            json!({"path": "a.txt", "old_string": "hello", "new_string": "bye"}),
        )
        .await
        .unwrap();
        assert_eq!(ws.get("a.txt"), b"bye\nthere\n");
    }

    #[tokio::test]
    async fn the_read_tool_unlocks_edits_and_writes() {
        let ws = Workspace::new();
        ws.put("src/lib.rs", "fn one() {}\nfn two() {}\nfn three() {}\n");
        let read = ReadTool::new(Arc::clone(&ws.files));
        let write = WriteTool::new(Arc::clone(&ws.files));

        // A ranged read through the real read tool allows an edit, but not
        // a whole-file write.
        read.call(
            &ws.ctx,
            json!({"path": "src/lib.rs", "offset": 2, "limit": 1}),
        )
        .await
        .unwrap();
        edit(
            &ws,
            json!({"path": "./src/lib.rs", "old_string": "fn two() {}", "new_string": "fn two() -> u8 { 2 }"}),
        )
        .await
        .unwrap();
        let error = write
            .call(&ws.ctx, json!({"path": "src/lib.rs", "content": "x\n"}))
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("Only part of src/lib.rs has been read"),
            "{error}"
        );

        // A full read allows it.
        read.call(&ws.ctx, json!({"path": "src/lib.rs"}))
            .await
            .unwrap();
        write
            .call(&ws.ctx, json!({"path": "src/lib.rs", "content": "x\n"}))
            .await
            .unwrap();
        assert_eq!(ws.get("src/lib.rs"), b"x\n");
    }

    #[tokio::test]
    async fn a_partial_read_is_enough_to_edit() {
        let ws = Workspace::new();
        ws.put("a.txt", "1\n2\n3\n");
        ws.read_range(
            "a.txt",
            ReadRange::Lines {
                first: LineNumber::FIRST.saturating_add(1),
                count: 1,
            },
        )
        .await;
        edit(
            &ws,
            json!({"path": "a.txt", "old_string": "2", "new_string": "two"}),
        )
        .await
        .unwrap();
        assert_eq!(ws.get("a.txt"), b"1\ntwo\n3\n");

        // The edit does not count as reading the rest of the file, so a
        // whole-file write is still refused.
        let error = WriteTool::new(Arc::clone(&ws.files))
            .call(&ws.ctx, json!({"path": "a.txt", "content": "x\n"}))
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("Only part of a.txt has been read"),
            "{error}"
        );
        assert_eq!(ws.get("a.txt"), b"1\ntwo\n3\n");

        // Further edits still go through without a new read.
        edit(
            &ws,
            json!({"path": "a.txt", "old_string": "3", "new_string": "three"}),
        )
        .await
        .unwrap();
        assert_eq!(ws.get("a.txt"), b"1\ntwo\nthree\n");
    }

    #[tokio::test]
    async fn successive_edits_need_no_new_read() {
        let ws = Workspace::new();
        ws.put("a.txt", "a\nb\n");
        ws.read("a.txt").await;
        for (old, new) in [("a", "A"), ("b", "B"), ("A\nB", "C")] {
            edit(
                &ws,
                json!({"path": "a.txt", "old_string": old, "new_string": new}),
            )
            .await
            .unwrap();
        }
        assert_eq!(ws.get("a.txt"), b"C\n");

        // After a full read, an edit leaves the whole file known.
        WriteTool::new(Arc::clone(&ws.files))
            .call(&ws.ctx, json!({"path": "a.txt", "content": "D\n"}))
            .await
            .unwrap();
        assert_eq!(ws.get("a.txt"), b"D\n");
    }

    #[tokio::test]
    async fn a_non_unique_match_leaves_the_file_alone() {
        let ws = Workspace::new();
        ws.put("a.txt", "x = 1\ny = 1\n");
        ws.read("a.txt").await;
        let error = edit(
            &ws,
            json!({"path": "a.txt", "old_string": "= 1", "new_string": "= 2"}),
        )
        .await
        .unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("old_string matches 2 places in the file, at lines 1 and 2."),
            "{error}"
        );
        assert_eq!(ws.get("a.txt"), b"x = 1\ny = 1\n");

        let result = edit(
            &ws,
            json!({"path": "a.txt", "old_string": "= 1", "new_string": "= 2", "replace_all": true}),
        )
        .await
        .unwrap();
        assert_eq!(
            result.joined_text(),
            "Edited a.txt: replaced 2 occurrences at lines 1 and 2."
        );
        assert_eq!(ws.get("a.txt"), b"x = 2\ny = 2\n");
    }

    #[tokio::test]
    async fn crlf_files_keep_their_line_endings() {
        let ws = Workspace::new();
        ws.put("win.txt", "first\r\nsecond\r\nthird\r\n");
        ws.read("win.txt").await;
        let result = edit(
            &ws,
            json!({"path": "win.txt", "old_string": "second\n", "new_string": "second\nsecond and a half\n"}),
        )
        .await
        .unwrap();
        assert_eq!(
            ws.get("win.txt"),
            b"first\r\nsecond\r\nsecond and a half\r\nthird\r\n"
        );
        // The diff is in `\n` terms, so carriage returns do not clutter it.
        assert!(!diff_of(&result).contains('\r'));
    }

    #[tokio::test]
    async fn utf16_with_a_bom_is_kept() {
        let ws = Workspace::new();
        let utf16le =
            |text: &str| -> Vec<u8> { text.encode_utf16().flat_map(u16::to_le_bytes).collect() };
        let mut original = b"\xFF\xFE".to_vec();
        original.extend(utf16le("key=value\r\nname=wörld\r\n"));
        ws.put("app.ini", &original);
        ws.read("app.ini").await;
        edit(
            &ws,
            json!({"path": "app.ini", "old_string": "name=wörld", "new_string": "name=世界"}),
        )
        .await
        .unwrap();
        let mut expected = b"\xFF\xFE".to_vec();
        expected.extend(utf16le("key=value\r\nname=世界\r\n"));
        assert_eq!(ws.get("app.ini"), expected);
    }

    #[tokio::test]
    async fn a_failed_multi_edit_is_rolled_back() {
        let ws = Workspace::new();
        let original = "alpha\r\nbeta\r\ngamma\r\n";
        ws.put("a.txt", original);
        ws.read("a.txt").await;
        let error = multi(
            &ws,
            json!({"path": "a.txt", "edits": [
                {"old_string": "alpha", "new_string": "ALPHA"},
                {"old_string": "beta", "new_string": "gamma"},
                {"old_string": "gamma", "new_string": "GAMMA"},
            ]}),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Edit 3 of 3 failed: old_string matches 2 places in the file, at lines 2 and 3. Include more of the surrounding text so that it matches only one, or set replace_all to change every match. No edits were applied, and the file is unchanged."
        );
        assert_eq!(ws.get("a.txt"), original.as_bytes());

        // The tracker still holds the read, so a corrected call goes through.
        let result = multi(
            &ws,
            json!({"path": "a.txt", "edits": [
                {"old_string": "alpha", "new_string": "ALPHA"},
                {"old_string": "beta", "new_string": "gamma"},
                {"old_string": "gamma", "new_string": "GAMMA", "replace_all": true},
            ]}),
        )
        .await
        .unwrap();
        assert_eq!(
            result.joined_text(),
            "Edited a.txt: applied 3 edits, replacing 4 occurrences."
        );
        assert_eq!(
            result.structured,
            Some(json!({"path": "a.txt", "edits": 3, "replacements": 4}))
        );
        assert_eq!(ws.get("a.txt"), b"ALPHA\r\nGAMMA\r\nGAMMA\r\n");
    }

    #[tokio::test]
    async fn a_later_edit_that_misses_gets_a_hint_about_order() {
        let ws = Workspace::new();
        ws.put("a.txt", "one\ntwo\n");
        ws.read("a.txt").await;
        let error = multi(
            &ws,
            json!({"path": "a.txt", "edits": [
                {"old_string": "one", "new_string": "1"},
                {"old_string": "one\ntwo", "new_string": "1\n2"},
            ]}),
        )
        .await
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("an earlier edit may have changed the text this one looks for"),
            "{error}"
        );
        assert_eq!(ws.get("a.txt"), b"one\ntwo\n");
    }

    #[tokio::test]
    async fn edits_that_cancel_out_write_nothing() {
        let ws = Workspace::new();
        ws.put("a.txt", "x\n");
        ws.read("a.txt").await;
        let error = multi(
            &ws,
            json!({"path": "a.txt", "edits": [
                {"old_string": "x", "new_string": "y"},
                {"old_string": "y", "new_string": "x"},
            ]}),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("cancel out"), "{error}");
    }

    #[tokio::test]
    async fn bad_arguments_are_refused_before_touching_the_file() {
        let ws = Workspace::new();
        // The file was never read, but the arguments are checked first.
        ws.put("a.txt", "x\n");
        let error = edit(
            &ws,
            json!({"path": "a.txt", "old_string": "x", "new_string": "x"}),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Invalid arguments: old_string and new_string are the same, so the edit would change nothing."
        );

        let error = multi(&ws, json!({"path": "a.txt", "edits": []}))
            .await
            .unwrap_err();
        assert!(
            matches!(error, ToolError::InvalidArguments { .. }),
            "{error}"
        );

        let error = multi(
            &ws,
            json!({"path": "a.txt", "edits": [
                {"old_string": "x", "new_string": "y"},
                {"old_string": "", "new_string": "y"},
            ]}),
        )
        .await
        .unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("Invalid arguments: edit 2 of 2: old_string is empty."),
            "{error}"
        );

        let error = edit(&ws, json!({"path": "a.txt", "old_string": "x"}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("new_string"), "{error}");
    }

    #[tokio::test]
    async fn missing_files_and_directories_are_reported() {
        let ws = Workspace::new();
        let args = |path: &str| json!({"path": path, "old_string": "a", "new_string": "b"});
        let error = edit(&ws, args("nope.txt")).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "nope.txt does not exist. Check the path, or use write to create a new file."
        );

        ws.put("gone.txt", "a\n");
        ws.read("gone.txt").await;
        std::fs::remove_file(ws.path("gone.txt")).unwrap();
        let error = edit(&ws, args("gone.txt")).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "gone.txt was deleted after it was last read."
        );

        std::fs::create_dir_all(ws.path("dir")).unwrap();
        let error = edit(&ws, args("dir")).await.unwrap_err();
        assert_eq!(error.to_string(), "dir is a directory, not a file.");

        let error = edit(&ws, args("../outside.txt")).await.unwrap_err();
        assert!(
            matches!(error, ToolError::PermissionDenied { .. }),
            "{error}"
        );
    }

    #[tokio::test]
    async fn binary_lossy_and_oversized_files_are_refused() {
        let ws = Workspace::new();
        ws.put(
            "image.png",
            b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR\x00\x00\x00\x01",
        );
        ws.read("image.png").await;
        let error = edit(
            &ws,
            json!({"path": "image.png", "old_string": "PNG", "new_string": "GIF"}),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "image.png is a binary file (image/png), so it cannot be edited as text."
        );

        let mut lossy = "naïve café résumé, déjà vu, coöperate, smörgåsbord\n"
            .repeat(4)
            .into_bytes();
        lossy.push(0x80);
        ws.put("lossy.txt", &lossy);
        ws.read("lossy.txt").await;
        let error = edit(
            &ws,
            json!({"path": "lossy.txt", "old_string": "naïve", "new_string": "naive"}),
        )
        .await
        .unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("lossy.txt has bytes that are not valid UTF-8"),
            "{error}"
        );
        assert_eq!(ws.get("lossy.txt"), lossy);

        ws.put("big.txt", "0123456789\n");
        ws.read("big.txt").await;
        let small = FileLimits {
            max_text_bytes: ByteSize::new(4),
        };
        let error = edit_tool(&ws)
            .with_limits(small)
            .call(
                &ws.ctx,
                json!({"path": "big.txt", "old_string": "0", "new_string": "1"}),
            )
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("big.txt cannot be changed: the file is 11 bytes"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_cancelled_edit_writes_nothing() {
        let ws = Workspace::new();
        ws.put("a.txt", "a\n");
        ws.read("a.txt").await;
        let token = CancellationToken::new();
        let ctx = ws.ctx.clone().with_cancellation(token.clone());
        token.cancel();
        let error = edit_tool(&ws)
            .call(
                &ctx,
                json!({"path": "a.txt", "old_string": "a", "new_string": "b"}),
            )
            .await
            .unwrap_err();
        assert_eq!(error, ToolError::Cancelled);
        assert_eq!(ws.get("a.txt"), b"a\n");
    }

    #[test]
    fn an_edit_cancelled_during_its_diff_still_reports_the_change() {
        with_one_blocking_thread(async {
            let ws = Workspace::new();
            ws.put("a.txt", "one\ntwo\n");
            ws.read("a.txt").await;
            let args = json!({"path": "a.txt", "old_string": "two", "new_string": "2"});
            let result = ws.cancel_during_diff(&edit_tool(&ws), "a.txt", args).await;
            assert_eq!(ws.get("a.txt"), b"one\n2\n");
            assert_eq!(
                result.rendering,
                Some(ClientRendering::Diff {
                    files: vec![FileDiff::new(
                        "a.txt",
                        "--- a.txt\n+++ a.txt\n@@ -1,2 +1,2 @@\n one\n-two\n+2\n"
                    )],
                })
            );
        });
    }

    #[tokio::test]
    async fn agent_ignored_paths_are_not_edited() {
        let ws = Workspace::new();
        ws.put_ignore_files().await;
        let mut refused = vec!["secrets/key.txt", "src/../secrets/key.txt"];
        #[cfg(unix)]
        refused.extend(["alias", "door/key.txt"]);
        for path in refused {
            let single = edit(
                &ws,
                json!({"path": path, "old_string": "hunter2", "new_string": "leaked"}),
            )
            .await;
            let several = multi(
                &ws,
                json!({"path": path, "edits": [{"old_string": "hunter2", "new_string": "leaked"}]}),
            )
            .await;
            for result in [single, several] {
                let error = result.unwrap_err();
                assert!(
                    matches!(error, ToolError::PermissionDenied { .. }),
                    "{path}: {error}"
                );
                assert!(
                    error
                        .to_string()
                        .contains("so the agent may not create, change or delete it"),
                    "{path}: {error}"
                );
            }
        }
        assert_eq!(ws.get("secrets/key.txt"), b"hunter2\n");

        // A chain of links through an excluded directory, back out to a file
        // that could otherwise be edited.
        #[cfg(unix)]
        {
            let single = edit(
                &ws,
                json!({"path": "chain", "old_string": "started", "new_string": "leaked"}),
            )
            .await;
            let several = multi(
                &ws,
                json!({"path": "chain", "edits": [{"old_string": "started", "new_string": "leaked"}]}),
            )
            .await;
            for result in [single, several] {
                let error = result.unwrap_err();
                assert!(
                    error.to_string().starts_with(
                        "Permission denied: `chain` follows symbolic links through a path a \
                         .veronaignore file excludes, so the agent may not create, change or \
                         delete it."
                    ),
                    "{error}"
                );
            }
            assert_eq!(ws.get("debug.log"), b"started\n");
        }

        // A `.gitignore` rule does not stop an edit.
        edit(
            &ws,
            json!({"path": "debug.log", "old_string": "started", "new_string": "running"}),
        )
        .await
        .unwrap();
        multi(
            &ws,
            json!({"path": "debug.log", "edits": [{"old_string": "running", "new_string": "done"}]}),
        )
        .await
        .unwrap();
        assert_eq!(ws.get("debug.log"), b"done\n");

        // Nor does a chain of links through allowed paths only.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("debug.log", ws.path("log-link")).unwrap();
            std::os::unix::fs::symlink("log-link", ws.path("log-chain")).unwrap();
            ws.read("log-chain").await;
            edit(
                &ws,
                json!({"path": "log-chain", "old_string": "done", "new_string": "linked"}),
            )
            .await
            .unwrap();
            assert_eq!(ws.get("debug.log"), b"linked\n");
        }
    }

    #[test]
    fn definitions_describe_the_tools() {
        let files = Arc::new(FileStateTracker::new());
        let note = "\n- Paths that a .veronaignore file excludes cannot be edited, whatever the \
                    permission rules or approvals say. Do not reach them another way, such as \
                    with a shell command; ask the user to change .veronaignore if you need one.";
        let edit = EditTool::new(Arc::clone(&files));
        assert_eq!(edit.description(), format!("{EDIT_DESCRIPTION}{note}"));
        let multi = MultiEditTool::new(Arc::clone(&files));
        assert_eq!(
            multi.description(),
            format!("{MULTI_EDIT_DESCRIPTION}{note}")
        );
        let off = PathVisibility::everything();
        assert_eq!(
            edit.with_visibility(off.clone()).description(),
            EDIT_DESCRIPTION
        );
        assert_eq!(
            multi.with_visibility(off).description(),
            MULTI_EDIT_DESCRIPTION
        );

        let edit = EditTool::new(Arc::clone(&files)).definition();
        assert_eq!(edit.name.as_str(), "edit");
        assert_eq!(
            edit.input_schema["required"],
            json!(["path", "old_string", "new_string"])
        );
        assert_eq!(
            edit.input_schema["properties"]["replace_all"]["type"],
            "boolean"
        );

        let multi = MultiEditTool::new(files).definition();
        assert_eq!(multi.name.as_str(), "multi_edit");
        assert_eq!(multi.input_schema["required"], json!(["path", "edits"]));
        assert_eq!(
            multi.input_schema["properties"]["edits"]["items"]["required"],
            json!(["old_string", "new_string"])
        );

        for meta in [edit.meta, multi.meta] {
            assert!(!meta.read_only && meta.is_destructive());
            assert!(!meta.idempotent && !meta.open_world);
            assert_eq!(meta.concurrency, ConcurrencyClass::Write);
        }
    }
}
