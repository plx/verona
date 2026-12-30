//! The template engine: environment setup, ids (#1005), digests, filters, and errors.
//!
//! Owned by #59: Template engine with versioned templates.
//!
//! Every piece of harness-authored text is rendered from a template whose
//! identity can be written to the journal. A [`TemplateRef`] names the
//! template by id and by the BLAKE3 digest of its exact source text, so a
//! replay can tell whether the text that produced an entry has since changed.
//!
//! The environment built by [`new_environment`] is strict: printing,
//! iterating, or filtering an undefined variable is an error rather than an
//! empty string. Auto-escaping is off, since prompts are not HTML.
//!
//! Besides the minijinja builtins (including `indent`), the harness environment
//! carries these filters:
//!
//! - `truncate_middle(max_chars, marker="…")` keeps the start and end of a
//!   string and replaces the middle with `marker`, so the result is at most
//!   `max_chars` characters long. The marker can be given positionally or as
//!   the keyword `marker`, but not both.
//! - `json(indent=none)` serializes a value as JSON. With no indent it is
//!   compact; with an indent it is pretty-printed with that many spaces.

use std::fmt;
use std::io::{self, Write};
use std::path::PathBuf;
use std::str::FromStr;

use minijinja::syntax::SyntaxConfig;
use minijinja::value::{Kwargs, Rest, StringInput, ValueOrKwargs, from_args};
use minijinja::{AutoEscape, Environment, ErrorKind, UndefinedBehavior, Value};
use serde::{Deserialize, Serialize};
use verona_types::{Blake3Digest, ByteSize, ParseDigestError};

/// The marker `truncate_middle` uses when none is given.
pub const DEFAULT_TRUNCATION_MARKER: &str = "…";

/// The BLAKE3 digest of a template's exact source text.
///
/// Its text form, used for serialization, is `blake3:` followed by 64
/// lowercase hex digits: the prefixed form of the [`Blake3Digest`] it wraps.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TemplateDigest(#[serde(with = "verona_types::digest::prefixed")] Blake3Digest);

impl TemplateDigest {
    /// Computes the digest of a template's source text.
    #[must_use]
    pub fn of(source: &str) -> Self {
        Self(Blake3Digest::of(source.as_bytes()))
    }

    /// The digest of the source text.
    #[must_use]
    pub const fn as_digest(&self) -> &Blake3Digest {
        &self.0
    }

    /// Returns the raw 32 digest bytes.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        self.0.as_bytes()
    }
}

impl From<Blake3Digest> for TemplateDigest {
    fn from(digest: Blake3Digest) -> Self {
        Self(digest)
    }
}

impl From<TemplateDigest> for Blake3Digest {
    fn from(digest: TemplateDigest) -> Self {
        digest.0
    }
}

impl fmt::Display for TemplateDigest {
    /// Writes the prefixed form, `blake3:` followed by 64 lowercase hex
    /// digits.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.to_prefixed())
    }
}

impl fmt::Debug for TemplateDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TemplateDigest({self})")
    }
}

impl FromStr for TemplateDigest {
    type Err = ParseDigestError;

    /// Parses the prefixed form, as
    /// [`Blake3Digest::parse_prefixed`] does.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Blake3Digest::parse_prefixed(text).map(Self)
    }
}

verona_types::validated_string! {
    /// A relative slash path in a template registry, such as `system/base.md`.
    /// [`validate_id`] checks each segment without changing its spelling,
    /// including when a recorded [`TemplateRef`] is read.
    pub struct TemplateId(String);
    error = TemplateError;
    validate = validate_id;
}

/// The identity of a template, as recorded in the journal.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TemplateRef {
    /// The template's id in the registry, such as `system/base.md`.
    pub id: TemplateId,
    /// The digest of the template's source text.
    pub digest: TemplateDigest,
}

/// Where a registered template's text came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TemplateOrigin {
    /// Compiled into the binary.
    Embedded,
    /// Read from a file in an override directory.
    Override {
        /// The file the text was read from.
        path: PathBuf,
    },
}

/// The output of rendering a template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rendered {
    /// The rendered text.
    pub text: String,
    /// The template that was rendered.
    pub template: TemplateRef,
    /// Other templates whose text the render used, through `include`,
    /// `extends`, or `import`, in the order they were first loaded.
    pub dependencies: Vec<TemplateRef>,
}

/// An error from registering or rendering a template.
#[derive(Debug, thiserror::Error)]
pub enum TemplateError {
    /// The id is empty, absolute, contains a backslash, or has an empty, `.`, or `..` segment.
    #[error("invalid template id {id:?}: {reason}")]
    InvalidId {
        /// The rejected id.
        id: String,
        /// Why it was rejected.
        reason: &'static str,
    },
    /// No template with this id is registered.
    #[error("unknown template {0:?}")]
    Unknown(String),
    /// The template's text does not parse.
    #[error("template {id:?} does not parse")]
    Syntax {
        /// The template's id.
        id: String,
        /// The parser's error.
        source: minijinja::Error,
    },
    /// Rendering failed, for example on an undefined variable.
    #[error("rendering template {id:?} failed")]
    Render {
        /// The id of the template being rendered.
        id: String,
        /// The engine's error.
        source: minijinja::Error,
    },
    /// An override directory or file could not be read.
    #[error("reading template override {path}")]
    Io {
        /// The path that could not be read.
        path: PathBuf,
        /// The underlying error.
        source: io::Error,
    },
}

impl TemplateError {
    /// Returns the engine's error kind for syntax and render errors.
    #[must_use]
    pub fn engine_kind(&self) -> Option<ErrorKind> {
        match self {
            Self::Syntax { source, .. } | Self::Render { source, .. } => Some(source.kind()),
            _ => None,
        }
    }
}

/// Checks that `id` is a usable template id.
///
/// An id is a relative, `/`-separated path such as `system/base.md`, so
/// that it maps onto a file in an override directory. Segments must be
/// non-empty and must not be `.` or `..`, and backslashes are not allowed.
///
/// # Errors
///
/// Returns [`TemplateError::InvalidId`] if the id breaks any of these rules.
pub fn validate_id(id: &str) -> Result<(), TemplateError> {
    let invalid = |reason| TemplateError::InvalidId {
        id: id.to_owned(),
        reason,
    };
    if id.is_empty() {
        return Err(invalid("it is empty"));
    }
    if id.contains('\\') {
        return Err(invalid("it contains a backslash"));
    }
    if id.starts_with('/') {
        return Err(invalid("it is absolute"));
    }
    for segment in id.split('/') {
        match segment {
            "" => return Err(invalid("it has an empty segment")),
            "." | ".." => return Err(invalid("it has a `.` or `..` segment")),
            _ => {}
        }
    }
    Ok(())
}

/// Builds an environment configured the way every Verona template renders.
///
/// The environment has strict undefined behavior, no auto-escaping, the
/// Verona filters, and whitespace control suited to prompt text: block tags
/// on their own line leave no blank line behind (`trim_blocks` and
/// `lstrip_blocks`), and a final newline is kept.
#[must_use]
pub fn new_environment() -> Environment<'static> {
    let mut env = Environment::new();
    env.set_undefined_behavior(UndefinedBehavior::Strict);
    env.set_auto_escape_callback(|_| AutoEscape::None);
    // The builder only fails on bad custom delimiters, which this sets none of.
    let syntax = SyntaxConfig::builder()
        .trim_blocks(true)
        .lstrip_blocks(true)
        .keep_trailing_newline(true)
        .build()
        .unwrap_or_default();
    env.set_syntax(syntax);
    env.add_filter("truncate_middle", truncate_middle_filter);
    env.add_filter("json", json_filter);
    env
}

/// A host-selected profile for a native resource (#1583). Existing harness
/// templates and legacy command adapters keep using [`new_environment`].
///
/// Both native profiles exclude `+` and `*` even for numbers.
/// They can create lazy sequences whose expanded size is unknown until
/// formatting. Use `~` for concatenation. Subtraction, division, floor
/// division, remainder, exponentiation and comparisons remain available.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderProfile {
    /// A command sees only its validated named parameters.
    Command,
    /// A view sees the result and two records supplied by the host.
    View,
}

impl RenderProfile {
    /// Include this in the bound definition alongside its context contract.
    /// Changing the allowed syntax, filters or limits requires a new version.
    #[must_use]
    pub const fn version(self) -> &'static str {
        match self {
            Self::Command => "command-v1.1",
            Self::View => "view-v1.1",
        }
    }

    /// All and only the top-level fields of the closed context contract.
    #[must_use]
    pub const fn fields(self) -> &'static [&'static str] {
        match self {
            Self::Command => &["params"],
            Self::View => &["result", "invocation", "presentation"],
        }
    }

    pub(crate) fn accepts(self, context: &serde_json::Value) -> bool {
        let Some(object) = context.as_object() else {
            return false;
        };
        let fields = self.fields();
        object.len() == fields.len()
            && fields.iter().all(|&name| {
                object
                    .get(name)
                    .is_some_and(|value| name == "result" || value.is_object())
            })
    }
}

const CONTEXT_BYTES: ByteSize = ByteSize::from_mib(1);
pub(crate) const OUTPUT_BYTES: ByteSize = ByteSize::from_kib(256);

/// No loader, globals or host objects. Registration checks the short filter
/// list on the compiled template, including code on unexecuted branches.
pub(crate) fn profile_environment() -> Environment<'static> {
    let mut env = new_environment();
    let globals: Vec<_> = env.globals().map(|(name, _)| name.to_owned()).collect();
    for name in globals {
        env.remove_global(&name);
    }
    env.set_debug(false);
    env.set_fuel(Some(100_000));
    env.set_recursion_limit(32);
    env.add_filter("json", compact_json);
    env.add_filter("indent", strict_indent);
    env.add_filter("join", strict_join);
    env.add_filter("attr_escape", attr_escape);
    env.add_filter("fenced", fenced);
    env
}

/// Check before optional filter parameters convert a missing lookup into
/// an omitted argument. This includes keyword arguments to `indent`.
fn strict_args(args: Rest<ValueOrKwargs>) -> Result<Vec<Value>, minijinja::Error> {
    let values = args.into_values();
    if values.iter().any(Value::is_undefined) {
        return Err(ErrorKind::UndefinedError.into());
    }
    let (_, kwargs): (&[Value], Kwargs) = from_args(&values)?;
    for name in kwargs.args() {
        if kwargs.peek::<&Value>(name)?.is_undefined() {
            return Err(ErrorKind::UndefinedError.into());
        }
    }
    Ok(values)
}

/// The built-in metered indent parses its arguments without the strict
/// state. Check the allocation before calling the public built-in, which
/// does not receive a fuel tracker.
fn strict_indent(args: Rest<ValueOrKwargs>) -> Result<Value, minijinja::Error> {
    let args = strict_args(args)?;
    let (value, width, first, blank, kwargs): (
        StringInput<'_>,
        Option<usize>,
        Option<bool>,
        Option<bool>,
        Kwargs,
    ) = from_args(&args)?;
    let columns = width.or(kwargs.peek("width")?).unwrap_or(4);
    let text = value.as_str();
    let lines = text.bytes().filter(|&byte| byte == b'\n').count() + 1;
    let bytes = columns.saturating_mul(lines).saturating_add(text.len());
    if ByteSize::from_len(bytes) > OUTPUT_BYTES {
        return Err(ErrorKind::WriteFailure.into());
    }
    minijinja::filters::indent(value, width, first, blank, kwargs)
}

/// Joining an attribute can turn a missing field into empty text. Use a
/// loop for field access so that the strict undefined rule applies there.
fn strict_join(
    state: &mut minijinja::State<'_, '_>,
    args: Rest<ValueOrKwargs>,
) -> Result<Value, minijinja::Error> {
    let args = strict_args(args)?;
    let (value, separator, kwargs): (&Value, Option<StringInput<'_>>, Kwargs) = from_args(&args)?;
    kwargs.assert_all_used()?;
    minijinja::filters::join(state, value, separator, None, kwargs)
}

/// Bound a custom filter's allocation before `MiniJinja` charges for its
/// return value. Only compact JSON is available in these profiles.
fn compact_json(value: &Value) -> Result<String, minijinja::Error> {
    if value.is_undefined() {
        return Err(ErrorKind::UndefinedError.into());
    }
    filter_text(|output| serde_json::to_writer(output, value))
}

/// Escape one double-quoted attribute. The surrounding text may mix
/// Markdown, tag-like delimiters and arbitrary data (#1584).
fn attr_escape(text: &str) -> Result<String, minijinja::Error> {
    filter_text(|output| {
        for byte in text.bytes() {
            output.write_all(match byte {
                b'&' => b"&amp;",
                b'"' => b"&quot;",
                b'<' => b"&lt;",
                b'>' => b"&gt;",
                _ => std::slice::from_ref(&byte),
            })?;
        }
        io::Result::Ok(())
    })
}

/// Keep the original body and its final newline(s). Add a separator only
/// when one is needed to place the closing fence on its own line (#1584).
fn fenced(text: &str) -> Result<String, minijinja::Error> {
    let longest = text
        .as_bytes()
        .split(|&byte| byte != b'`')
        .map(<[u8]>::len)
        .max()
        .unwrap_or_default();
    let width = longest.saturating_add(1).max(3);
    let separator = if text.is_empty() || text.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    let size = width
        .saturating_mul(2)
        .saturating_add(text.len())
        .saturating_add(1 + separator.len());
    if ByteSize::from_len(size) > OUTPUT_BYTES {
        return Err(ErrorKind::WriteFailure.into());
    }
    let fence = "`".repeat(width);
    Ok(format!("{fence}\n{text}{separator}{fence}"))
}

fn filter_text<E: std::error::Error + Send + Sync + 'static>(
    write: impl FnOnce(&mut Limited<&mut Vec<u8>>) -> Result<(), E>,
) -> Result<String, minijinja::Error> {
    let mut bytes = Vec::new();
    write(&mut Limited::new(&mut bytes, OUTPUT_BYTES))
        .map_err(|source| minijinja::Error::from(ErrorKind::WriteFailure).with_source(source))?;
    String::from_utf8(bytes)
        .map_err(|source| minijinja::Error::from(ErrorKind::InvalidOperation).with_source(source))
}

/// Check depth before either serializer descends. The node budget bounds
/// this walk even for a caller-built value that never passed a JSON parser.
pub(crate) fn fits_context(context: &serde_json::Value) -> bool {
    fn fits(value: &serde_json::Value, depth: usize, left: &mut usize) -> bool {
        if depth == 0 || *left == 0 {
            return false;
        }
        *left -= 1;
        let next = |child| fits(child, depth - 1, left);
        match value {
            serde_json::Value::Array(array) => array.iter().all(next),
            serde_json::Value::Object(map) => map.values().all(next),
            _ => true,
        }
    }
    let mut nodes = 65_536;
    // JSON values serialize infallibly into a sink unless the byte cap trips.
    fits(context, 32, &mut nodes)
        && serde_json::to_writer(Limited::new(io::sink(), CONTEXT_BYTES), context).is_ok()
}

/// Reject a write before any bytes past the limit leave the renderer.
pub(crate) struct Limited<W> {
    writer: W,
    remaining: u64,
}

impl<W> Limited<W> {
    pub(crate) const fn new(writer: W, limit: ByteSize) -> Self {
        Self {
            writer,
            remaining: limit.get(),
        }
    }
}

impl<W: Write> Write for Limited<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if ByteSize::from_len(buf.len()).get() > self.remaining {
            return Err(io::Error::other("rendering byte limit exceeded"));
        }
        let written = self.writer.write(buf)?;
        self.remaining -= ByteSize::from_len(written).get();
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

/// Shortens `text` to at most `max_chars` characters by replacing its middle
/// with `marker`.
///
/// Text that already fits is returned unchanged. Otherwise the start keeps
/// the extra character when the remaining room is odd. If `marker` alone is
/// longer than `max_chars`, the result is the marker cut to `max_chars`.
/// Lengths count Unicode scalar values.
#[must_use]
pub fn truncate_middle(text: &str, max_chars: usize, marker: &str) -> String {
    let len = text.chars().count();
    if len <= max_chars {
        return text.to_owned();
    }
    let marker_len = marker.chars().count();
    if marker_len >= max_chars {
        return marker.chars().take(max_chars).collect();
    }
    let room = max_chars - marker_len;
    let tail = room / 2;
    let head = room - tail;
    let mut out: String = text.chars().take(head).collect();
    out.push_str(marker);
    out.extend(text.chars().skip(len - tail));
    out
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "minijinja filters take their arguments by value"
)]
fn truncate_middle_filter(
    value: StringInput<'_>,
    max_chars: usize,
    marker: Option<&str>,
    kwargs: Kwargs,
) -> Result<String, minijinja::Error> {
    let keyword: Option<String> = kwargs.get("marker")?;
    kwargs.assert_all_used()?;
    let marker = match (marker, keyword.as_deref()) {
        (Some(_), Some(_)) => {
            return Err(minijinja::Error::new(
                ErrorKind::TooManyArguments,
                "marker given both positionally and as a keyword",
            ));
        }
        (Some(marker), None) | (None, Some(marker)) => marker,
        (None, None) => DEFAULT_TRUNCATION_MARKER,
    };
    Ok(truncate_middle(value.as_str(), max_chars, marker))
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "minijinja filters take their arguments by value"
)]
fn json_filter(
    value: &Value,
    indent: Option<usize>,
    kwargs: Kwargs,
) -> Result<String, minijinja::Error> {
    let indent = match indent {
        Some(width) => Some(width),
        None => kwargs.get::<Option<usize>>("indent")?,
    };
    kwargs.assert_all_used()?;
    if value.is_undefined() {
        return Err(minijinja::Error::new(
            ErrorKind::UndefinedError,
            "cannot serialize an undefined value to JSON",
        ));
    }
    let to_error = |err: serde_json::Error| {
        minijinja::Error::new(ErrorKind::InvalidOperation, "cannot serialize to JSON")
            .with_source(err)
    };
    let Some(width) = indent else {
        return serde_json::to_string(value).map_err(to_error);
    };
    let indent = " ".repeat(width);
    let formatter = serde_json::ser::PrettyFormatter::with_indent(indent.as_bytes());
    let mut out = Vec::new();
    let mut serializer = serde_json::Serializer::with_formatter(&mut out, formatter);
    value.serialize(&mut serializer).map_err(to_error)?;
    String::from_utf8(out).map_err(|err| {
        minijinja::Error::new(ErrorKind::InvalidOperation, "JSON output is not UTF-8")
            .with_source(err)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use minijinja::context;

    fn render(source: &str, ctx: Value) -> Result<String, minijinja::Error> {
        new_environment().render_str(source, ctx)
    }

    #[test]
    fn digest_round_trips_through_text() {
        let digest = TemplateDigest::of("hello {{ name }}");
        let text = digest.to_string();
        assert!(text.starts_with("blake3:"));
        assert_eq!(text.len(), "blake3:".len() + 64);
        assert_eq!(text.parse::<TemplateDigest>(), Ok(digest));
        assert_eq!(
            digest.to_string(),
            format!("blake3:{}", blake3::hash(b"hello {{ name }}").to_hex())
        );
    }

    #[test]
    fn digest_changes_with_text() {
        assert_ne!(TemplateDigest::of("a"), TemplateDigest::of("a "));
        assert_eq!(TemplateDigest::of("a"), TemplateDigest::of("a"));
    }

    #[test]
    fn digest_rejects_malformed_text() {
        let hex = "0".repeat(64);
        for bad in [
            "",
            "blake3:",
            "sha256:00",
            &format!("blake3:{}", "0".repeat(63)),
            &format!("blake3:{}", "A".repeat(64)),
            &format!("blake3:{}g", "0".repeat(63)),
            // The bare form is the shared digest's, not a template digest's.
            &hex,
            &format!("blake3:{hex}0"),
            &format!(" blake3:{hex}"),
        ] {
            assert!(bad.parse::<TemplateDigest>().is_err(), "{bad:?} parsed");
            let json = serde_json::json!({"id": "a", "digest": bad});
            assert!(
                serde_json::from_value::<TemplateRef>(json).is_err(),
                "{bad:?} deserialized"
            );
        }
    }

    #[test]
    fn template_ref_serializes_digest_as_string() {
        let template = TemplateRef {
            id: TemplateId::new("system/base.md").unwrap(),
            digest: TemplateDigest::of("x"),
        };
        let json = serde_json::to_value(&template).expect("serialize");
        assert_eq!(json["id"], "system/base.md");
        assert_eq!(json["digest"], TemplateDigest::of("x").to_string());
        let back: TemplateRef = serde_json::from_value(json).expect("deserialize");
        assert_eq!(back, template);
    }

    #[test]
    fn a_template_ref_is_written_as_before() {
        // The JSON main wrote for the digest of `hello`.
        let hex = "ea8f163db38682925e4491c5e58d4bb3506ef8c14eb78a86e908c5624a67200f";
        let json = format!(r#"{{"id":"system/base.md","digest":"blake3:{hex}"}}"#);
        let template = TemplateRef {
            id: TemplateId::new("system/base.md").unwrap(),
            digest: TemplateDigest::of("hello"),
        };
        assert_eq!(serde_json::to_string(&template).expect("serialize"), json);
        assert_eq!(
            serde_json::from_str::<TemplateRef>(&json).expect("deserialize"),
            template
        );
        let invalid = json.replace("system/base.md", "a/../b");
        assert!(serde_json::from_str::<TemplateRef>(&invalid).is_err());
        assert_eq!(
            format!("{:?}", template.digest),
            format!("TemplateDigest(blake3:{hex})")
        );
        let digest = Blake3Digest::of(b"hello");
        assert_eq!(template.digest.as_digest(), &digest);
        assert_eq!(TemplateDigest::from(digest), template.digest);
        assert_eq!(Blake3Digest::from(template.digest), digest);
    }

    #[test]
    fn ids_are_relative_slash_paths() {
        use crate::registry::TemplateRegistry;

        let mut registry = TemplateRegistry::new();
        for good in [
            "a",
            "system/base.md",
            "notices/tool-error.j2",
            "a/..md",
            "é:Test 2.md",
        ] {
            let id = TemplateId::new(good).unwrap();
            registry
                .insert(good, "hello", TemplateOrigin::Embedded)
                .unwrap();
            assert_eq!(registry.get(good).unwrap().id(), &id);
            let data = serde_json::json!({"id": good, "digest": TemplateDigest::of("hello")});
            let reference: TemplateRef = serde_json::from_value(data).unwrap();
            assert_eq!(reference.id.as_str(), good);
            assert_eq!(registry.template_ref(good).unwrap(), reference);
        }
        for (bad, reason) in [
            ("", "it is empty"),
            ("/abs", "it is absolute"),
            ("a//b", "it has an empty segment"),
            ("a/", "it has an empty segment"),
            ("./a", "it has a `.` or `..` segment"),
            ("a/../b", "it has a `.` or `..` segment"),
            ("..", "it has a `.` or `..` segment"),
            ("a\\b", "it contains a backslash"),
        ] {
            let expected = TemplateError::InvalidId {
                id: bad.to_owned(),
                reason,
            }
            .to_string();
            assert_eq!(TemplateId::new(bad).unwrap_err().to_string(), expected);
            let error = registry
                .insert(bad, "hello", TemplateOrigin::Embedded)
                .unwrap_err();
            assert_eq!(error.to_string(), expected);
            assert!(registry.get(bad).is_none());
            let data = serde_json::json!({"id": bad, "digest": TemplateDigest::of("hello")});
            let error = serde_json::from_value::<TemplateRef>(data).unwrap_err();
            assert_eq!(error.to_string(), expected);
        }
    }

    #[test]
    fn undefined_variable_is_an_error() {
        let err = render("Hello {{ name }}!", context!()).expect_err("undefined");
        assert_eq!(err.kind(), ErrorKind::UndefinedError);
        let err =
            render("{% for x in items %}{{ x }}{% endfor %}", context!()).expect_err("undefined");
        assert_eq!(err.kind(), ErrorKind::UndefinedError);
        let err = render("{{ name | truncate_middle(3) }}", context!()).expect_err("undefined");
        assert_eq!(err.kind(), ErrorKind::UndefinedError);
        let err = render("{{ name | json }}", context!()).expect_err("undefined");
        assert_eq!(err.kind(), ErrorKind::UndefinedError);
    }

    #[test]
    fn no_html_escaping() {
        let out = render("{{ code }}", context!(code => "a < b && c > 'd'")).expect("render");
        assert_eq!(out, "a < b && c > 'd'");
    }

    #[test]
    fn block_tags_leave_no_blank_lines_and_final_newline_is_kept() {
        let source = "Items:\n{% for x in xs %}\n- {{ x }}\n{% endfor %}\nDone.\n";
        let out = render(source, context!(xs => vec!["a", "b"])).expect("render");
        assert_eq!(out, "Items:\n- a\n- b\nDone.\n");
    }

    #[test]
    fn truncate_middle_keeps_both_ends() {
        assert_eq!(truncate_middle("abcdefghij", 20, "…"), "abcdefghij");
        assert_eq!(truncate_middle("abcdefghij", 10, "…"), "abcdefghij");
        assert_eq!(truncate_middle("abcdefghij", 5, "…"), "ab…ij");
        assert_eq!(truncate_middle("abcdefghij", 6, "…"), "abc…ij");
        assert_eq!(truncate_middle("abcdefghij", 7, "[...]"), "a[...]j");
        assert_eq!(truncate_middle("abcdefghij", 3, "[...]"), "[..");
        assert_eq!(truncate_middle("abcdefghij", 0, "…"), "");
        assert_eq!(truncate_middle("ééééééé", 3, "…"), "é…é");
    }

    #[test]
    fn truncate_middle_filter() {
        let ctx = context!(s => "abcdefghij", n => 1_234_567);
        assert_eq!(
            render("{{ s | truncate_middle(5) }}", ctx.clone()).expect("render"),
            "ab…ij"
        );
        assert_eq!(
            render("{{ s | truncate_middle(7, '...') }}", ctx.clone()).expect("render"),
            "ab...ij"
        );
        assert_eq!(
            render("{{ s | truncate_middle(7, marker='...') }}", ctx.clone()).expect("render"),
            "ab...ij"
        );
        assert_eq!(
            render("{{ n | truncate_middle(5) }}", ctx.clone()).expect("render"),
            "12…67"
        );
        let err = render("{{ s | truncate_middle(7, '-', marker='+') }}", ctx.clone())
            .expect_err("marker twice");
        assert_eq!(err.kind(), ErrorKind::TooManyArguments);
        let err =
            render("{{ s | truncate_middle(7, mark='+') }}", ctx).expect_err("unknown keyword");
        assert_eq!(err.kind(), ErrorKind::TooManyArguments);
    }

    #[test]
    fn indent_filter() {
        let ctx = context!(body => "one\ntwo\n\nthree");
        assert_eq!(
            render("x:\n{{ body | indent(2) }}", ctx.clone()).expect("render"),
            "x:\none\n  two\n\n  three"
        );
        assert_eq!(
            render("{{ body | indent(4, true) }}", ctx).expect("render"),
            "    one\n    two\n\n    three"
        );
    }

    #[test]
    fn json_filter() {
        let ctx = context!(v => context!(name => "a\"b", tags => vec!["x", "<y>"], n => 3));
        assert_eq!(
            render("{{ v | json }}", ctx.clone()).expect("render"),
            r#"{"name":"a\"b","tags":["x","<y>"],"n":3}"#
        );
        assert_eq!(
            render("{{ v.tags | json(indent=2) }}", ctx.clone()).expect("render"),
            "[\n  \"x\",\n  \"<y>\"\n]"
        );
        assert_eq!(
            render("{{ v.tags | json(4) }}", ctx).expect("render"),
            "[\n    \"x\",\n    \"<y>\"\n]"
        );
        assert_eq!(
            render("{{ none | json }}", context!()).expect("render"),
            "null"
        );
    }
}
