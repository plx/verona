//! Subscriber setup for logs and spans. Owned by #74 (Logging and tracing
//! setup).
//!
//! [`LogConfig`] describes where logs go and how verbose they are. [`init`]
//! installs it as the process-wide subscriber; [`LogConfig::build`] and
//! [`LogConfig::build_with_writer`] return a [`Dispatch`] instead, for tests
//! and for embedders that must keep stderr free.
//!
//! # Sinks
//!
//! - **stderr**, in [`LogFormat::Human`] or [`LogFormat::Json`] form. ANSI
//!   colour is used only when stderr is a terminal and `NO_COLOR` is unset,
//!   unless [`LogConfig::ansi`] says otherwise.
//! - **a file** ([`FileSink`]), appended to, never coloured.
//!
//! Both sinks share one level filter.
//!
//! # Levels
//!
//! The filter is chosen from the first of these that is present:
//!
//! 1. [`LogConfig::filter`], the directives given with a command-line flag
//!    such as `--log verona_core=debug,info`.
//! 2. [`LogConfig::verbosity`], from `-v` and `-q` counts, when nonzero.
//! 3. The [`LOG_ENV_VAR`] environment variable, then `RUST_LOG`, as
//!    [`env_directives`] reads them. A value that is empty, only whitespace,
//!    or not valid Unicode counts as unset.
//! 4. `info`.
//!
//! Directives use the [`EnvFilter`] syntax. This module is the one reader of
//! the two log variables and of `NO_COLOR`. A host that picks its own
//! default level asks [`env_directives`] whether the environment sets one.
//!
//! # Content and secrets
//!
//! Prompt text, model output, and tool input and output are *content*. Code
//! records content only through [`record_content`], which emits a `TRACE`
//! event on the [`CONTENT_TARGET`] target. That target is switched off unless
//! [`LogConfig::log_content`] is set, whatever the other directives say, so
//! content never appears at `info` and does not appear at `trace` by accident.
//! At `info` and above, describe content with [`ContentSummary`], which shows
//! only its size.
//!
//! Every line written to any sink first passes through the configured
//! [`Redact`] hook, if there is one. [`SecretList`] is a hook that replaces
//! known secret values, such as API keys resolved at startup.

use std::borrow::Cow;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock};

use tracing::Dispatch;
use tracing_subscriber::filter::{EnvFilter, LevelFilter};
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::{Layer, Layered, SubscriberExt};
use tracing_subscriber::registry::Registry;
use tracing_subscriber::util::SubscriberInitExt;

/// The environment variable read for filter directives.
pub const LOG_ENV_VAR: &str = "VERONA_LOG";

/// The environment variable read when [`LOG_ENV_VAR`] is unset or empty.
pub const FALLBACK_ENV_VAR: &str = "RUST_LOG";

/// The target of every event that carries content. See [`record_content`].
pub const CONTENT_TARGET: &str = "verona::content";

/// The text that replaces a redacted secret.
pub const REDACTED: &str = "[REDACTED]";

/// The directives used when no flag, verbosity, or environment variable sets
/// one.
pub const DEFAULT_DIRECTIVES: &str = "info";

/// How log lines are rendered.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LogFormat {
    /// One readable line per event, with the span context before the message.
    #[default]
    Human,
    /// One JSON object per line, with the current span and the span list.
    Json,
}

/// A file that receives a copy of every log line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileSink {
    /// The file to append to. Missing parent directories are created.
    pub path: PathBuf,
    /// How lines in the file are rendered.
    pub format: LogFormat,
}

impl FileSink {
    /// A file sink that writes JSON lines to `path`.
    #[must_use]
    pub fn json(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            format: LogFormat::Json,
        }
    }
}

/// A verbosity offset from `-v` and `-q` flags.
///
/// Zero means the flags were not given, so the environment decides. Each `-v`
/// moves one level toward `trace` from `info`, and each `-q` one level toward
/// `off`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Verbosity(i8);

impl Verbosity {
    /// The offset for `verbose` uses of `-v` and `quiet` uses of `-q`.
    #[must_use]
    pub fn from_counts(verbose: u8, quiet: u8) -> Self {
        let offset = i16::from(verbose) - i16::from(quiet);
        let clamped = offset.clamp(i16::from(i8::MIN), i16::from(i8::MAX));
        Self(i8::try_from(clamped).unwrap_or_default())
    }

    /// The level this offset selects, or `None` for zero.
    #[must_use]
    pub fn level(self) -> Option<LevelFilter> {
        match self.0 {
            0 => None,
            1 => Some(LevelFilter::DEBUG),
            2.. => Some(LevelFilter::TRACE),
            -1 => Some(LevelFilter::WARN),
            -2 => Some(LevelFilter::ERROR),
            ..=-3 => Some(LevelFilter::OFF),
        }
    }
}

/// Where the active filter directives came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterSource {
    /// [`LogConfig::filter`].
    Flag,
    /// [`LogConfig::verbosity`].
    Verbosity,
    /// [`LOG_ENV_VAR`] or [`FALLBACK_ENV_VAR`].
    Environment,
    /// [`DEFAULT_DIRECTIVES`].
    Default,
}

/// Filter directives and where they came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedFilter {
    /// The directives, in [`EnvFilter`] syntax, before the content directive
    /// is added.
    pub directives: String,
    /// Where they came from.
    pub source: FilterSource,
}

/// A hook that removes secrets from a formatted log line before any sink
/// sees it.
pub trait Redact: fmt::Debug + Send + Sync {
    /// Returns `line` with every secret replaced, borrowing it when nothing
    /// changed.
    fn redact<'a>(&self, line: &'a str) -> Cow<'a, str>;
}

/// A [`Redact`] hook that replaces known secret values with [`REDACTED`].
///
/// Each secret is matched as written and in the escaped forms the formatters
/// produce: JSON string escaping and Rust `Debug` escaping, so a secret with
/// a quote, backslash, or control character is still caught.
///
/// Secrets can be added after the subscriber is installed, for example once
/// credentials are resolved. Values shorter than [`SecretList::MIN_LEN`] are
/// ignored, since replacing them would mangle ordinary text.
#[derive(Default)]
pub struct SecretList {
    inner: RwLock<Secrets>,
}

#[derive(Default)]
struct Secrets {
    /// The secrets as added.
    values: Vec<String>,
    /// Every form to replace, longest first, so a secret that contains
    /// another is replaced whole.
    patterns: Vec<String>,
}

impl fmt::Debug for SecretList {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SecretList")
            .field("count", &self.len())
            .finish()
    }
}

impl SecretList {
    /// The shortest value that is treated as a secret.
    pub const MIN_LEN: usize = 8;

    /// An empty list.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a secret. Returns whether it was added: values shorter than
    /// [`SecretList::MIN_LEN`] and values already present are not.
    pub fn add(&self, secret: impl Into<String>) -> bool {
        let secret = secret.into();
        secret.len() >= Self::MIN_LEN && self.add_credential(&secret)
    }

    /// Add an explicitly identified credential, including short local tokens.
    /// Blank values do not identify credentials. Returns whether it was added.
    pub fn add_credential(&self, value: &str) -> bool {
        if value.trim().is_empty() {
            return false;
        }
        let secret = value.to_owned();
        let mut inner = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        if inner.values.contains(&secret) {
            return false;
        }
        let debug = format!("{secret:?}");
        let debug = debug[1..debug.len() - 1].to_owned();
        for pattern in [json_escape(&secret), debug, secret.clone()] {
            if !inner.patterns.contains(&pattern) {
                inner.patterns.push(pattern);
            }
        }
        inner.patterns.sort_by_key(|s| std::cmp::Reverse(s.len()));
        inner.values.push(secret);
        true
    }

    /// Whether binary data contains the literal bytes of a known credential.
    #[must_use]
    pub fn contains_bytes(&self, bytes: &[u8]) -> bool {
        let inner = self.inner.read().unwrap_or_else(PoisonError::into_inner);
        inner.values.iter().any(|value| {
            bytes
                .windows(value.len())
                .any(|chunk| chunk == value.as_bytes())
        })
    }

    /// The number of secrets in the list.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .values
            .len()
    }

    /// Whether the list is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Redact for SecretList {
    fn redact<'a>(&self, line: &'a str) -> Cow<'a, str> {
        let inner = self.inner.read().unwrap_or_else(PoisonError::into_inner);
        let mut out = Cow::Borrowed(line);
        for pattern in &inner.patterns {
            if out.contains(pattern.as_str()) {
                out = Cow::Owned(out.replace(pattern.as_str(), REDACTED));
            }
        }
        out
    }
}

/// Escapes `s` the way a JSON string writer does (as `serde_json` does for
/// the JSON format): quotes, backslashes, and control characters.
fn json_escape(s: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if u32::from(c) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out
}

/// Logging configuration, normally filled in from flags and config files.
#[derive(Clone, Debug)]
pub struct LogConfig {
    /// Filter directives from a command-line flag. These win over everything
    /// else.
    pub filter: Option<String>,
    /// The `-v`/`-q` offset. Used when [`LogConfig::filter`] is unset and the
    /// offset is nonzero.
    pub verbosity: Verbosity,
    /// The stderr format, or `None` to write nothing to stderr.
    pub stderr: Option<LogFormat>,
    /// Force ANSI colour on or off for human stderr output. `None` detects a
    /// terminal and honours `NO_COLOR`.
    pub ansi: Option<bool>,
    /// An optional file that receives every line too.
    pub file: Option<FileSink>,
    /// Allow events on [`CONTENT_TARGET`] through the filter. Off by default.
    pub log_content: bool,
    /// A hook applied to every line before it is written.
    pub redactor: Option<Arc<dyn Redact>>,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            filter: None,
            verbosity: Verbosity::default(),
            stderr: Some(LogFormat::Human),
            ansi: None,
            file: None,
            log_content: false,
            redactor: None,
        }
    }
}

/// An error setting up logging.
#[derive(Debug, thiserror::Error)]
pub enum InitError {
    /// The filter directives did not parse.
    #[error("invalid log filter {directives:?} from {source_kind:?}: {source}")]
    InvalidFilter {
        /// The directives that failed.
        directives: String,
        /// Where they came from.
        source_kind: FilterSource,
        /// The parse error.
        source: tracing_subscriber::filter::ParseError,
    },
    /// The log file could not be opened.
    #[error("cannot open log file {path}: {source}")]
    OpenFile {
        /// The file.
        path: PathBuf,
        /// The I/O error.
        source: io::Error,
    },
    /// A global subscriber was already installed.
    #[error("a global tracing subscriber is already installed: {0}")]
    AlreadyInitialized(#[from] tracing_subscriber::util::TryInitError),
}

type Base = Layered<EnvFilter, Registry>;
type BoxedLayer = Box<dyn Layer<Base> + Send + Sync>;

impl LogConfig {
    /// Chooses the filter directives. `env` is the value of the log
    /// variables, as [`env_directives`] reads them. Empty values count as
    /// absent.
    #[must_use]
    pub fn resolve_filter(&self, env: Option<&str>) -> ResolvedFilter {
        let non_empty = |s: &str| !s.trim().is_empty();
        if let Some(flag) = self.filter.as_deref().filter(|s| non_empty(s)) {
            return ResolvedFilter {
                directives: flag.to_owned(),
                source: FilterSource::Flag,
            };
        }
        if let Some(level) = self.verbosity.level() {
            return ResolvedFilter {
                directives: level.to_string().to_lowercase(),
                source: FilterSource::Verbosity,
            };
        }
        if let Some(env) = env.filter(|s| non_empty(s)) {
            return ResolvedFilter {
                directives: env.to_owned(),
                source: FilterSource::Environment,
            };
        }
        ResolvedFilter {
            directives: DEFAULT_DIRECTIVES.to_owned(),
            source: FilterSource::Default,
        }
    }

    /// Builds the [`EnvFilter`] for `resolved`, adding the directive that
    /// keeps [`CONTENT_TARGET`] off unless [`LogConfig::log_content`] is set.
    ///
    /// # Errors
    ///
    /// [`InitError::InvalidFilter`] if a directive does not parse.
    pub fn env_filter(&self, resolved: &ResolvedFilter) -> Result<EnvFilter, InitError> {
        // Drop any directive the caller wrote for the content target, so the
        // only switch for content is `log_content`.
        let directives = resolved
            .directives
            .split(',')
            .map(str::trim)
            .filter(|d| !d.is_empty() && !d.starts_with(CONTENT_TARGET))
            .collect::<Vec<_>>()
            .join(",");
        let content_level = if self.log_content { "trace" } else { "off" };
        let full = if directives.is_empty() {
            format!("{CONTENT_TARGET}={content_level}")
        } else {
            format!("{directives},{CONTENT_TARGET}={content_level}")
        };
        EnvFilter::builder()
            .with_default_directive(LevelFilter::INFO.into())
            .parse(&full)
            .map_err(|source| InitError::InvalidFilter {
                directives: resolved.directives.clone(),
                source_kind: resolved.source,
                source,
            })
    }

    /// Builds a dispatcher that writes to stderr and the file sink, reading
    /// the environment for the filter.
    ///
    /// # Errors
    ///
    /// [`InitError::InvalidFilter`] or [`InitError::OpenFile`].
    pub fn build(&self) -> Result<Dispatch, InitError> {
        let ansi = self.ansi.unwrap_or_else(|| {
            // This module owns `NO_COLOR`; nothing else in Verona reads it.
            io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
        });
        self.build_inner(io::stderr, ansi, env_directives().as_deref())
    }

    /// Builds a dispatcher that writes what would go to stderr to `writer`
    /// instead. The filter is taken from `env` rather than the process
    /// environment, and colour is off unless [`LogConfig::ansi`] turns it on.
    ///
    /// # Errors
    ///
    /// [`InitError::InvalidFilter`] or [`InitError::OpenFile`].
    pub fn build_with_writer<W>(&self, writer: W, env: Option<&str>) -> Result<Dispatch, InitError>
    where
        W: for<'w> MakeWriter<'w> + Send + Sync + 'static,
    {
        self.build_inner(writer, self.ansi.unwrap_or(false), env)
    }

    fn build_inner<W>(
        &self,
        writer: W,
        ansi: bool,
        env: Option<&str>,
    ) -> Result<Dispatch, InitError>
    where
        W: for<'w> MakeWriter<'w> + Send + Sync + 'static,
    {
        let filter = self.env_filter(&self.resolve_filter(env))?;
        let mut layers: Vec<BoxedLayer> = Vec::new();
        if let Some(format) = self.stderr {
            let writer = Redacting::new(writer, self.redactor.clone());
            layers.push(fmt_layer(format, writer, ansi));
        }
        if let Some(sink) = &self.file {
            let file = open_log_file(&sink.path)?;
            let writer = Redacting::new(Arc::new(file), self.redactor.clone());
            layers.push(fmt_layer(sink.format, writer, false));
        }
        let subscriber = Registry::default().with(filter).with(layers);
        Ok(Dispatch::new(subscriber))
    }
}

/// Installs `config` as the global subscriber, and routes `log` records into
/// it.
///
/// # Errors
///
/// [`InitError::InvalidFilter`], [`InitError::OpenFile`], or
/// [`InitError::AlreadyInitialized`] if a subscriber is already installed.
pub fn init(config: &LogConfig) -> Result<(), InitError> {
    config.build()?.try_init()?;
    Ok(())
}

/// Records content (prompt text, model output, tool input or output) at
/// `TRACE` on [`CONTENT_TARGET`]. Nothing is written unless
/// [`LogConfig::log_content`] is set.
///
/// `kind` names what the content is, such as `"prompt"` or `"tool_output"`.
pub fn record_content(kind: &str, content: &str) {
    tracing::trace!(
        target: CONTENT_TARGET,
        kind,
        bytes = content.len(),
        content,
        "content"
    );
}

/// Shows the size of some content without the content itself, for use in
/// fields at `info` and above.
///
/// ```
/// use verona_telemetry::init::ContentSummary;
/// assert_eq!(ContentSummary("two\nlines").to_string(), "<9 bytes, 2 lines>");
/// ```
///
/// `Debug` prints the same summary, so `?ContentSummary(..)` is safe too.
#[derive(Clone, Copy)]
pub struct ContentSummary<'a>(pub &'a str);

impl fmt::Display for ContentSummary<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let bytes = self.0.len();
        let lines = self.0.lines().count();
        let line_word = if lines == 1 { "line" } else { "lines" };
        write!(f, "<{bytes} bytes, {lines} {line_word}>")
    }
}

impl fmt::Debug for ContentSummary<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// The filter directives the environment sets: the value of [`LOG_ENV_VAR`],
/// or of [`FALLBACK_ENV_VAR`] when that is unset. A value that is empty, only
/// whitespace, or not valid Unicode counts as unset. `None` means the
/// environment sets no filter, and [`LogConfig::build`] then falls back to
/// [`DEFAULT_DIRECTIVES`] unless a flag or verbosity chose one.
#[must_use]
pub fn env_directives() -> Option<String> {
    // This module owns the log variables. Hosts ask here rather than reading
    // them, so that an empty value means the same thing everywhere.
    first_directives([LOG_ENV_VAR, FALLBACK_ENV_VAR].map(|name| std::env::var(name).ok()))
}

/// The first of `values` that is set and not blank.
fn first_directives(values: impl IntoIterator<Item = Option<String>>) -> Option<String> {
    values.into_iter().flatten().find(|v| !v.trim().is_empty())
}

fn open_log_file(path: &Path) -> Result<File, InitError> {
    let open = || -> io::Result<File> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        OpenOptions::new().create(true).append(true).open(path)
    };
    open().map_err(|source| InitError::OpenFile {
        path: path.to_owned(),
        source,
    })
}

fn fmt_layer<W>(format: LogFormat, writer: W, ansi: bool) -> BoxedLayer
where
    W: for<'w> MakeWriter<'w> + Send + Sync + 'static,
{
    let layer = tracing_subscriber::fmt::layer().with_writer(writer);
    match format {
        LogFormat::Human => layer.with_ansi(ansi).boxed(),
        LogFormat::Json => layer
            .json()
            .with_ansi(false)
            .with_current_span(true)
            .with_span_list(true)
            .boxed(),
    }
}

/// Wraps a [`MakeWriter`] so each formatted event is buffered and passed
/// through the redaction hook before it reaches the sink.
struct Redacting<M> {
    inner: M,
    redactor: Option<Arc<dyn Redact>>,
}

impl<M> Redacting<M> {
    fn new(inner: M, redactor: Option<Arc<dyn Redact>>) -> Self {
        Self { inner, redactor }
    }
}

impl<'a, M: MakeWriter<'a>> MakeWriter<'a> for Redacting<M> {
    type Writer = RedactingWriter<'a, M::Writer>;

    fn make_writer(&'a self) -> Self::Writer {
        RedactingWriter {
            inner: self.inner.make_writer(),
            redactor: self.redactor.as_deref(),
            buf: Vec::new(),
        }
    }

    fn make_writer_for(&'a self, meta: &tracing::Metadata<'_>) -> Self::Writer {
        RedactingWriter {
            inner: self.inner.make_writer_for(meta),
            redactor: self.redactor.as_deref(),
            buf: Vec::new(),
        }
    }
}

/// One event's worth of output, redacted and written on flush or drop.
struct RedactingWriter<'a, W: Write> {
    inner: W,
    redactor: Option<&'a dyn Redact>,
    buf: Vec<u8>,
}

impl<W: Write> RedactingWriter<'_, W> {
    fn emit(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let buf = std::mem::take(&mut self.buf);
        let Some(redactor) = self.redactor else {
            return self.inner.write_all(&buf);
        };
        // The formatters only write UTF-8; a lossy decode keeps any stray
        // bytes from bypassing the hook.
        let text = String::from_utf8_lossy(&buf);
        self.inner.write_all(redactor.redact(&text).as_bytes())
    }
}

impl<W: Write> Write for RedactingWriter<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.emit()?;
        self.inner.flush()
    }
}

impl<W: Write> Drop for RedactingWriter<'_, W> {
    fn drop(&mut self) {
        // A logger has nowhere to report its own write failure.
        let _ = self.flush();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A sink that keeps everything written to it.
    #[derive(Clone, Default)]
    pub(crate) struct Capture(Arc<Mutex<Vec<u8>>>);

    impl Capture {
        pub(crate) fn text(&self) -> String {
            let bytes = self.0.lock().expect("capture lock").clone();
            String::from_utf8(bytes).expect("utf-8 log output")
        }
    }

    impl Write for Capture {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .expect("capture lock")
                .extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<'a> MakeWriter<'a> for Capture {
        type Writer = Capture;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    pub(crate) fn capture(config: &LogConfig, env: Option<&str>, f: impl FnOnce()) -> String {
        let sink = Capture::default();
        let dispatch = config
            .build_with_writer(sink.clone(), env)
            .expect("valid config");
        tracing::dispatcher::with_default(&dispatch, f);
        sink.text()
    }

    #[test]
    fn human_output_has_level_target_message_and_fields() {
        let out = capture(&LogConfig::default(), None, || {
            tracing::info!(answer = 42, "hello");
            tracing::debug!("hidden at info");
        });
        assert!(out.contains("INFO"), "{out}");
        assert!(out.contains("verona_telemetry::init::tests"), "{out}");
        assert!(out.contains("hello answer=42"), "{out}");
        assert!(!out.contains("hidden at info"), "{out}");
        assert!(!out.contains('\u{1b}'), "no ANSI by default: {out}");
    }

    #[test]
    fn json_output_is_one_object_per_line_with_spans() {
        let config = LogConfig {
            stderr: Some(LogFormat::Json),
            ..LogConfig::default()
        };
        let out = capture(&config, None, || {
            let span = tracing::info_span!("operation", operation_id = "op-7");
            let _guard = span.enter();
            tracing::info!(n = 1, "inside");
        });
        let lines: Vec<_> = out.lines().collect();
        assert_eq!(lines.len(), 1, "{out}");
        let line = lines[0];
        assert!(line.starts_with('{') && line.ends_with('}'), "{line}");
        assert!(line.contains(r#""level":"INFO""#), "{line}");
        assert!(line.contains(r#""message":"inside""#), "{line}");
        assert!(line.contains(r#""n":1"#), "{line}");
        assert!(line.contains(r#""name":"operation""#), "{line}");
        assert!(line.contains(r#""operation_id":"op-7""#), "{line}");
    }

    #[test]
    fn stderr_can_be_disabled() {
        let config = LogConfig {
            stderr: None,
            ..LogConfig::default()
        };
        let out = capture(&config, None, || tracing::error!("nowhere"));
        assert_eq!(out, "");
    }

    #[test]
    fn filter_precedence_is_flag_then_verbosity_then_env_then_default() {
        let mut config = LogConfig {
            filter: Some("warn".into()),
            verbosity: Verbosity::from_counts(2, 0),
            ..LogConfig::default()
        };
        let env = Some("error");
        assert_eq!(
            config.resolve_filter(env),
            ResolvedFilter {
                directives: "warn".into(),
                source: FilterSource::Flag
            }
        );
        config.filter = Some("  ".into());
        assert_eq!(
            config.resolve_filter(env),
            ResolvedFilter {
                directives: "trace".into(),
                source: FilterSource::Verbosity
            }
        );
        config.verbosity = Verbosity::default();
        assert_eq!(
            config.resolve_filter(env),
            ResolvedFilter {
                directives: "error".into(),
                source: FilterSource::Environment
            }
        );
        assert_eq!(
            config.resolve_filter(Some("")),
            ResolvedFilter {
                directives: "info".into(),
                source: FilterSource::Default
            }
        );
    }

    #[test]
    fn a_blank_log_variable_counts_as_unset_and_yields_to_the_fallback() {
        let set = |value: &str| Some(value.to_owned());
        assert_eq!(first_directives([set("debug"), set("trace")]), set("debug"));
        assert_eq!(first_directives([set(""), set("trace")]), set("trace"));
        assert_eq!(first_directives([set(" \t"), set("trace")]), set("trace"));
        assert_eq!(first_directives([None, set("trace")]), set("trace"));
        assert_eq!(first_directives([set(""), None]), None);
        assert_eq!(first_directives([None, set("  ")]), None);
        assert_eq!(first_directives([None, None]), None);
    }

    /// Runs this test binary again with blank log variables, so that
    /// `env_directives` reads a real environment without mutating this
    /// process's.
    #[test]
    fn env_directives_reads_the_log_variables_of_the_process() {
        const CHILD: &str = "VERONA_TELEMETRY_ENV_TEST_CHILD";
        if let Some(expected) = std::env::var_os(CHILD) {
            let expected = expected.into_string().expect("UTF-8 expectation");
            assert_eq!(env_directives(), Some(expected).filter(|e| !e.is_empty()));
            return;
        }
        let exe = std::env::current_exe().expect("current exe");
        for (verona, rust, expected) in [
            (Some(""), None, ""),
            (Some("  "), Some(""), ""),
            (Some(""), Some("debug"), "debug"),
            (Some("trace"), Some("debug"), "trace"),
        ] {
            let mut command = std::process::Command::new(&exe);
            command
                .args([
                    "--exact",
                    "init::tests::env_directives_reads_the_log_variables_of_the_process",
                    "--test-threads=1",
                ])
                .env(CHILD, expected)
                .env_remove(LOG_ENV_VAR)
                .env_remove(FALLBACK_ENV_VAR);
            for (name, value) in [(LOG_ENV_VAR, verona), (FALLBACK_ENV_VAR, rust)] {
                if let Some(value) = value {
                    command.env(name, value);
                }
            }
            let output = command.output().expect("run child test");
            assert!(
                output.status.success(),
                "child test with {LOG_ENV_VAR}={verona:?} {FALLBACK_ENV_VAR}={rust:?} failed:\n{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[test]
    fn verbosity_levels() {
        let level = |v, q| Verbosity::from_counts(v, q).level();
        assert_eq!(level(0, 0), None);
        assert_eq!(level(1, 1), None);
        assert_eq!(level(1, 0), Some(LevelFilter::DEBUG));
        assert_eq!(level(5, 0), Some(LevelFilter::TRACE));
        assert_eq!(level(0, 1), Some(LevelFilter::WARN));
        assert_eq!(level(0, 2), Some(LevelFilter::ERROR));
        assert_eq!(level(0, 9), Some(LevelFilter::OFF));
        assert_eq!(level(255, 0), Some(LevelFilter::TRACE));
    }

    #[test]
    fn env_directives_apply() {
        let out = capture(&LogConfig::default(), Some("warn"), || {
            tracing::info!("quiet info");
            tracing::warn!("loud warn");
        });
        assert!(!out.contains("quiet info"), "{out}");
        assert!(out.contains("loud warn"), "{out}");
    }

    #[test]
    fn invalid_directives_are_reported() {
        let config = LogConfig {
            filter: Some("verona=notalevel".into()),
            ..LogConfig::default()
        };
        let err = config
            .build_with_writer(Capture::default(), None)
            .expect_err("bad directive");
        assert!(
            matches!(
                err,
                InitError::InvalidFilter {
                    source_kind: FilterSource::Flag,
                    ..
                }
            ),
            "{err}"
        );
    }

    #[test]
    fn content_is_off_even_at_trace() {
        let config = LogConfig {
            filter: Some(format!("trace,{CONTENT_TARGET}=trace")),
            ..LogConfig::default()
        };
        let out = capture(&config, None, || {
            record_content("prompt", "the secret plan");
            tracing::trace!("ordinary trace");
        });
        assert!(out.contains("ordinary trace"), "{out}");
        assert!(!out.contains("the secret plan"), "{out}");
    }

    #[test]
    fn content_is_logged_when_opted_in() {
        let config = LogConfig {
            filter: Some("info".into()),
            log_content: true,
            ..LogConfig::default()
        };
        let out = capture(&config, None, || {
            record_content("tool_output", "file listing");
        });
        assert!(out.contains("TRACE"), "{out}");
        assert!(out.contains(CONTENT_TARGET), "{out}");
        assert!(out.contains("kind=\"tool_output\""), "{out}");
        assert!(out.contains("file listing"), "{out}");
    }

    #[test]
    fn content_summary_hides_text() {
        let out = capture(&LogConfig::default(), None, || {
            tracing::info!(prompt = %ContentSummary("abc\ndef\n"), "prepared");
        });
        assert!(out.contains("prompt=<8 bytes, 2 lines>"), "{out}");
        assert!(!out.contains("abc"), "{out}");
        assert_eq!(ContentSummary("x").to_string(), "<1 bytes, 1 line>");
        let out = capture(&LogConfig::default(), None, || {
            tracing::info!(prompt = ?ContentSummary("private prompt"), "debug form");
        });
        assert!(out.contains("prompt=<14 bytes, 1 line>"), "{out}");
        assert!(!out.contains("private"), "{out}");
    }

    #[test]
    fn explicit_short_credentials_and_the_redactor_debug_output_are_scrubbed() {
        let secrets = SecretList::new();
        assert!(secrets.add_credential("a!"));
        assert!(!secrets.add_credential("a!"));
        assert!(!secrets.add_credential(" "));
        assert_eq!(secrets.redact("printed: a!"), "printed: [REDACTED]");
        assert!(secrets.contains_bytes(b"\xffa!"));
        assert!(!format!("{secrets:?}").contains("a!"));
    }

    #[test]
    fn secrets_are_redacted_in_every_format() {
        let secrets = Arc::new(SecretList::new());
        assert!(secrets.add("sk-test-0123456789"));
        assert!(!secrets.add("short"));
        assert!(!secrets.add("sk-test-0123456789"));
        assert_eq!(secrets.len(), 1);
        for format in [LogFormat::Human, LogFormat::Json] {
            let config = LogConfig {
                stderr: Some(format),
                redactor: Some(secrets.clone()),
                ..LogConfig::default()
            };
            let out = capture(&config, None, || {
                let span = tracing::info_span!("invocation", key = "sk-test-0123456789");
                let _guard = span.enter();
                tracing::info!(header = "Bearer sk-test-0123456789", "sending");
            });
            assert!(out.contains("sending"), "{out}");
            assert!(!out.contains("0123456789"), "{format:?}: {out}");
            assert!(out.contains(REDACTED), "{format:?}: {out}");
        }
    }

    #[test]
    fn escaped_secrets_are_redacted_in_every_format() {
        let secret = "ab\"c\\d\nef\u{1}gh";
        let secrets = Arc::new(SecretList::new());
        assert!(secrets.add(secret));
        for format in [LogFormat::Human, LogFormat::Json] {
            let config = LogConfig {
                stderr: Some(format),
                redactor: Some(secrets.clone()),
                ..LogConfig::default()
            };
            let out = capture(&config, None, || {
                tracing::info!(as_str = secret, as_display = %secret, "escaped");
            });
            assert!(out.contains("escaped"), "{out}");
            assert!(!out.contains("gh"), "{format:?}: {out}");
            assert!(!out.contains("ab"), "{format:?}: {out}");
            assert_eq!(out.matches(REDACTED).count(), 2, "{format:?}: {out}");
        }
    }

    #[test]
    fn json_escape_matches_json_strings() {
        assert_eq!(json_escape("a\"b\\c\n\t\u{1}"), r#"a\"b\\c\n\t\u0001"#);
    }

    #[test]
    fn secrets_added_after_build_are_redacted() {
        let secrets = Arc::new(SecretList::new());
        let config = LogConfig {
            redactor: Some(secrets.clone()),
            ..LogConfig::default()
        };
        let out = capture(&config, None, || {
            tracing::info!("before hunter2hunter2");
            secrets.add("hunter2hunter2");
            tracing::info!("after hunter2hunter2");
        });
        assert!(out.contains("before hunter2hunter2"), "{out}");
        assert!(out.contains(&format!("after {REDACTED}")), "{out}");
    }

    #[test]
    fn longer_secrets_win_over_their_prefixes() {
        let secrets = SecretList::new();
        secrets.add("abcdefgh");
        secrets.add("abcdefghijkl");
        assert_eq!(
            secrets.redact("x abcdefghijkl y"),
            format!("x {REDACTED} y")
        );
        assert!(matches!(secrets.redact("nothing here"), Cow::Borrowed(_)));
    }

    #[test]
    fn file_sink_receives_redacted_lines() {
        let dir = std::env::temp_dir().join(format!(
            "verona-telemetry-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let path = dir.join("nested").join("verona.log");
        let secrets = Arc::new(SecretList::new());
        secrets.add("topsecretvalue");
        let config = LogConfig {
            stderr: None,
            file: Some(FileSink::json(&path)),
            redactor: Some(secrets),
            ..LogConfig::default()
        };
        let out = capture(&config, None, || {
            tracing::warn!(token = "topsecretvalue", "to file");
        });
        assert_eq!(out, "", "stderr is off");
        let written = std::fs::read_to_string(&path).expect("log file written");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(written.contains(r#""message":"to file""#), "{written}");
        assert!(written.contains(REDACTED), "{written}");
        assert!(!written.contains("topsecretvalue"), "{written}");
    }

    #[test]
    fn unopenable_file_is_reported() {
        let dir = std::env::temp_dir().join(format!(
            "verona-telemetry-dir-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let config = LogConfig {
            file: Some(FileSink::json(&dir)),
            ..LogConfig::default()
        };
        let err = config
            .build_with_writer(Capture::default(), None)
            .expect_err("a directory is not a log file");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(matches!(err, InitError::OpenFile { .. }), "{err}");
    }
}
