//! Subscriber setup for logs and spans. Owned by #74 (Logging and tracing
//! setup).
//!
//! [`LogConfig`] describes where logs go and how verbose they are. [`init`]
//! installs it as the process-wide subscriber; [`LogConfig::build`] and
//! [`LogConfig::build_with_writer`] return a [`Dispatch`] instead, for tests
//! and for embedders that must keep stderr free.
//!
//! Use [`init_strict`] to initialize privacy and the global subscriber
//! together. A scoped host can call [`verona_log::install_strict`] once
//! independently. Building a dispatch never installs process privacy.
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
//! 1. [`LogConfig::filter`], directives that the binary chose, such as
//!    `verona_core=debug,info`. They come from its command-line flags or its
//!    own default level. A blank value counts as absent.
//! 2. The [`LOG_ENV_VAR`] environment variable, then `RUST_LOG`, as
//!    [`env_directives`] reads them. A value that is empty, only whitespace,
//!    or not valid Unicode counts as unset.
//! 3. `info`.
//!
//! This crate does not map `-v` or `-q` flags to a level. A binary that has
//! such flags maps them itself and passes the level as [`LogConfig::filter`],
//! as the `verona` CLI does with `-v`, `-q` and `--log-level`.
//!
//! Directives use the [`EnvFilter`] syntax. This module is the one reader of
//! the two log variables and of `NO_COLOR`. A host that picks its own
//! default level asks [`env_directives`] whether the environment sets one.
//!
//! # Content and secrets
//!
//! Verona does not log prompt text, model output, or tool input and output.
//! Use [`ContentSummary`] for byte and line counts. Every [`LogConfig`] sink
//! drops events whose target starts with [`CONTENT_TARGET`], even at `TRACE`
//! or inside a span with more verbose directives (#908). Sinks also drop
//! the `notify` crate's diagnostics, which can include tool paths (#1074).
//!
//! Every line written to any sink first passes through the configured
//! [`Redact`] hook, if there is one. [`SecretList`] is a hook that replaces
//! known secret values, such as API keys resolved at startup.
//!
//! # The last line
//!
//! A thread can still log while the process exits, which can cut its line.
//! A program that is about to exit calls [`finish`]. It finishes that line and
//! ends the log of the subscriber that [`init`] installed.

use std::borrow::Cow;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;

use tracing::Dispatch;
use tracing_subscriber::filter::{EnvFilter, LevelFilter};
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::{Layer, Layered, SubscriberExt};
use tracing_subscriber::registry::Registry;
use tracing_subscriber::util::SubscriberInitExt;
use verona_types::error::ForeignError;
use verona_types::secret::{Scrubber, Secret};
use verona_types::{CONTENT_TARGET, LOG_ENV_VAR};

mod gate;
mod json;

#[cfg(all(debug_assertions, feature = "dev-disclosure"))]
mod cli;
#[cfg(all(debug_assertions, feature = "dev-disclosure"))]
pub use cli::init_cli_stderr;

#[cfg(test)]
mod json_tests;

/// The environment variable read when [`LOG_ENV_VAR`] is unset or empty.
pub const FALLBACK_ENV_VAR: &str = "RUST_LOG";

/// The directives used when neither a flag nor an environment variable sets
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

/// Where the active filter directives came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterSource {
    /// [`LogConfig::filter`].
    Flag,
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

    /// Redact a complete human log line. Existing hooks receive the line
    /// through [`Self::redact`] once.
    fn redact_human<'a>(&self, line: &'a str) -> Cow<'a, str> {
        self.redact(line)
    }

    /// Redact a complete JSON event. Existing hooks receive the formatted
    /// line once through [`Self::redact`]. The sink substitutes a fixed
    /// redacted event if the result is not a single JSON object.
    fn redact_json<'a>(&self, line: &'a str) -> Cow<'a, str> {
        self.redact(line)
    }
}

/// A [`Redact`] hook that replaces known secret values with
/// [`verona_types::secret::REDACTED`].
///
/// Match each registered value as written and with JSON and Rust `Debug`
/// escaping. At log sinks also match the complete checked text, including nested
/// strings and the outer quoting on human fields (#1162).
/// For JSON sinks, match the decoded string values in events and spans.
/// Preserve field names, native numbers and booleans, and the formatter's
/// timestamp and level. The human formatter supplies a single text line.
///
/// Secrets can be added after the subscriber is installed, for example once
/// credentials are resolved. [`SecretList::add_credential`] accepts even
/// short credentials. [`SecretList::add`] is for inferred values.
#[derive(Default)]
pub struct SecretList {
    inner: RwLock<Scrubber>,
}

impl fmt::Debug for SecretList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretList")
            .field("count", &self.len())
            .finish()
    }
}

impl SecretList {
    /// An empty list.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn read(&self) -> RwLockReadGuard<'_, Scrubber> {
        self.inner.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> RwLockWriteGuard<'_, Scrubber> {
        self.inner.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// Register a possible secret of at least [`Scrubber::MIN_LEARNED_BYTES`]
    /// bytes. Returns whether it was added.
    pub fn add(&self, secret: impl Into<String>) -> bool {
        // The caller's conversion may itself log through this list.
        let secret = secret.into();
        self.write().add(secret)
    }

    /// Register a credential of any nonblank length. Returns whether it was added.
    pub fn add_credential(&self, value: &Secret) -> bool {
        self.write().add_credential(value)
    }

    /// Whether binary data contains the literal bytes of a known credential.
    #[must_use]
    pub fn contains_bytes(&self, bytes: &[u8]) -> bool {
        self.read().contains_bytes(bytes)
    }

    /// The number of secrets in the list.
    #[must_use]
    pub fn len(&self) -> usize {
        self.read().len()
    }

    /// Whether the list is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.read().is_empty()
    }
}

impl Redact for SecretList {
    fn redact<'a>(&self, line: &'a str) -> Cow<'a, str> {
        self.read().redact(line)
    }

    fn redact_human<'a>(&self, line: &'a str) -> Cow<'a, str> {
        self.read().redact_log(line)
    }

    fn redact_json<'a>(&self, line: &'a str) -> Cow<'a, str> {
        json::scrub(&self.read(), line)
    }
}

/// Logging configuration, which a binary fills in from its own command-line
/// flags. [`LOG_ENV_VAR`] and then [`FALLBACK_ENV_VAR`] set the filter only
/// when [`LogConfig::filter`] is `None` or blank.
///
/// A trace directive can show a [size summary](ContentSummary). The raw
/// content switch and emitter were retired together (#908, #1074).
///
/// ```
/// use verona_telemetry::init;
/// let config = init::LogConfig { filter: Some("trace".into()), ..Default::default() };
/// let summary = init::ContentSummary::new("input");
/// ```
///
/// ```compile_fail,E0560
/// use verona_telemetry::init;
/// let config = init::LogConfig { log_content: true, ..Default::default() };
/// let summary = init::ContentSummary::new("input");
/// ```
///
/// ```compile_fail,E0425
/// use verona_telemetry::init;
/// let config = init::LogConfig { filter: Some("trace".into()), ..Default::default() };
/// let summary = init::record_content("prompt", "input");
/// ```
#[derive(Clone, Debug)]
pub struct LogConfig {
    /// Filter directives that the binary chose, such as a level from its
    /// flags or its own default level. They win over the environment
    /// variables, so a binary that wants its default to yield to them checks
    /// [`env_directives`] first.
    pub filter: Option<String>,
    /// The stderr format, or `None` to write nothing to stderr.
    pub stderr: Option<LogFormat>,
    /// Force ANSI colour on or off for human stderr output. `None` detects a
    /// terminal and honours `NO_COLOR`.
    pub ansi: Option<bool>,
    /// An optional file that receives every line, whether or not stderr does.
    pub file: Option<FileSink>,
    /// A hook applied to every line before it is written.
    pub redactor: Option<Arc<dyn Redact>>,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            filter: None,
            stderr: Some(LogFormat::Human),
            ansi: None,
            file: None,
            redactor: None,
        }
    }
}

/// An error setting up logging.
#[derive(Debug, thiserror::Error)]
pub enum InitError {
    /// The filter directives did not parse.
    #[error("invalid log filter {directives:?} from {source_kind:?}")]
    InvalidFilter {
        /// The directives that failed.
        directives: String,
        /// Where they came from.
        source_kind: FilterSource,
        /// The parse error.
        source: ForeignError<tracing_subscriber::filter::ParseError>,
    },
    /// The log file could not be opened.
    #[error("cannot open log file {path}")]
    OpenFile {
        /// The file.
        path: PathBuf,
        /// The I/O error.
        source: io::Error,
    },
    /// The global subscriber or the log bridge could not be installed.
    #[error("cannot install global logging")]
    AlreadyInitialized(#[from] tracing_subscriber::util::TryInitError),
    /// Another caller already set the process logging policy.
    #[error(transparent)]
    Privacy(#[from] verona_log::AlreadyInstalled),
    /// A private logging warning could not be delivered.
    #[cfg(all(debug_assertions, feature = "dev-disclosure"))]
    #[error("cannot write the private logging warning")]
    Warning(#[source] io::Error),
}

mod scoped;

use gate::Gate;

/// The gate of the global subscriber, which a process installs only once.
static GLOBAL: Gate = Gate::new();

type Base = Layered<scoped::ScopedFilter, Registry>;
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

    /// Builds the [`EnvFilter`] for `resolved` with [`CONTENT_TARGET`] set to
    /// `off`. On its own this filter can still enable that target inside a
    /// span with a dynamic directive. [`Self::build`] and
    /// [`Self::build_with_writer`] enforce the separate target check.
    ///
    /// # Errors
    ///
    /// [`InitError::InvalidFilter`] if a directive does not parse.
    pub fn env_filter(&self, resolved: &ResolvedFilter) -> Result<EnvFilter, InitError> {
        let off = format!("{CONTENT_TARGET}=off");
        let directives = resolved
            .directives
            .split(',')
            .map(str::trim)
            .filter(|d| !d.is_empty() && !d.starts_with(CONTENT_TARGET))
            .chain([off.as_str()])
            .collect::<Vec<_>>()
            .join(",");
        EnvFilter::builder()
            .with_default_directive(LevelFilter::INFO.into())
            .parse(&directives)
            .map_err(|source| InitError::InvalidFilter {
                directives: resolved.directives.clone(),
                source_kind: resolved.source,
                source: source.into(),
            })
    }

    /// Builds a dispatcher that writes to stderr and the file sink, reading
    /// the environment for the filter.
    ///
    /// # Errors
    ///
    /// [`InitError::InvalidFilter`] or [`InitError::OpenFile`].
    pub fn build(&self) -> Result<Dispatch, InitError> {
        self.build_process(None)
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "verona-telemetry is the one reader of NO_COLOR"
    )]
    fn build_process(&self, gate: Option<&'static Gate>) -> Result<Dispatch, InitError> {
        let ansi = self.ansi.unwrap_or_else(|| {
            // This module owns `NO_COLOR`; nothing else in Verona reads it.
            io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
        });
        self.build_inner(io::stderr, ansi, env_directives().as_deref(), gate)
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
        self.build_inner(writer, self.ansi.unwrap_or(false), env, None)
    }

    fn build_inner<W>(
        &self,
        writer: W,
        ansi: bool,
        env: Option<&str>,
        gate: Option<&'static Gate>,
    ) -> Result<Dispatch, InitError>
    where
        W: for<'w> MakeWriter<'w> + Send + Sync + 'static,
    {
        let filter = self.env_filter(&self.resolve_filter(env))?;
        let mut layers: Vec<BoxedLayer> = Vec::new();
        if let Some(format) = self.stderr {
            layers.push(fmt_layer(format, writer, self.redactor.clone(), ansi, gate));
        }
        if let Some(sink) = &self.file {
            let file = open_log_file(&sink.path)?;
            layers.push(fmt_layer(
                sink.format,
                Arc::new(file),
                self.redactor.clone(),
                false,
                gate,
            ));
        }
        Ok(Self::dispatch(filter, layers))
    }

    fn dispatch(filter: EnvFilter, layers: Vec<BoxedLayer>) -> Dispatch {
        // An empty layer list can report enabled when another dispatch is
        // live. With no local sinks the writer only needs its OTLP path.
        if layers.is_empty() {
            return Dispatch::none();
        }
        let subscriber = Registry::default()
            .with(scoped::ScopedFilter::new(filter))
            .with(layers);
        Dispatch::new(subscriber)
    }
}

/// Installs `config` as the global subscriber, and routes `log` records into
/// it.
///
/// # Errors
///
/// [`InitError::InvalidFilter`], [`InitError::OpenFile`], or
/// [`InitError::AlreadyInitialized`] if the subscriber or log bridge is
/// already occupied. A bridge failure leaves the global subscriber in
/// place. Installation cannot be retried.
pub fn init(config: &LogConfig) -> Result<(), InitError> {
    config.build_process(Some(&GLOBAL))?.try_init()?;
    Ok(())
}

/// Ends the log of the subscriber that [`init`] or [`init_strict`] installed,
/// so that the exit of the process cannot cut its last line. A line in
/// progress is finished, and no other line starts.
///
/// Call this only as the last step before the process exits. Later log calls
/// return at once and write nothing, for the rest of the process. This has no
/// effect on a subscriber from [`LogConfig::build`] or
/// [`LogConfig::build_with_writer`].
///
/// The wait takes at most `limit`, because a sink can block for ever, such as
/// a pipe that nobody reads. The line in progress can then still be cut.
pub fn finish(limit: Duration) {
    // Nobody can be told that a line did not end, because the log is where to
    // tell it.
    let _ = GLOBAL.close(limit);
}

/// Install strict process privacy before the global subscriber. Hosts that
/// already installed privacy separately can still use [`init`].
///
/// # Errors
/// A previous privacy installation or any [`init`] error. A failed
/// subscriber setup leaves the process strict and cannot be retried with
/// a more permissive policy.
pub fn init_strict(config: &LogConfig) -> Result<(), InitError> {
    verona_log::install_strict()?;
    init(config)
}

/// Shows only the size of some content. Checked logging, `Display` and
/// `Debug` all report the UTF-8 byte count and the count from [`str::lines`].
///
/// ```
/// use verona_telemetry::init::ContentSummary;
/// let summary = ContentSummary::new("two\nlines");
/// assert_eq!(summary.to_string(), "<9 bytes, 2 lines>");
/// assert_eq!(format!("{summary:?}"), summary.to_string());
/// verona_log::info!("prepared"; summary);
/// ```
#[derive(Clone, Copy)]
pub struct ContentSummary<'a>(&'a str);

impl<'a> ContentSummary<'a> {
    /// Borrow content for a byte and line count. Both `Display` and `Debug`
    /// show only these counts.
    #[must_use]
    pub const fn new(content: &'a str) -> Self {
        Self(content)
    }
}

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

impl verona_log::Loggable for ContentSummary<'_> {
    type Policy = verona_log::policy::Rules<verona_log::policy::Public>;

    fn write_visible(&self, out: &mut verona_log::Visible<'_>) -> verona_log::RenderResult {
        // Only the two counts in the fixed Display format are public (#1074).
        out.text(&self.to_string())
    }
}

/// The filter directives the environment sets: the value of [`LOG_ENV_VAR`],
/// or of [`FALLBACK_ENV_VAR`] when that is unset. A value that is empty, only
/// whitespace, or not valid Unicode counts as unset. `None` means the
/// environment sets no filter, and [`LogConfig::build`] then falls back to
/// [`DEFAULT_DIRECTIVES`] unless a flag chose one.
#[must_use]
#[expect(
    clippy::disallowed_methods,
    reason = "verona-telemetry is the one reader of VERONA_LOG and RUST_LOG"
)]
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

fn fmt_layer<W>(
    format: LogFormat,
    writer: W,
    redactor: Option<Arc<dyn Redact>>,
    ansi: bool,
    gate: Option<&'static Gate>,
) -> BoxedLayer
where
    W: for<'w> MakeWriter<'w> + Send + Sync + 'static,
{
    let writer = Redacting {
        inner: writer,
        redactor,
        format,
        gate,
    };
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
    format: LogFormat,
    /// Passed for each line, if the sinks are those of the global subscriber.
    gate: Option<&'static Gate>,
}

impl<'a, M: MakeWriter<'a>> MakeWriter<'a> for Redacting<M> {
    type Writer = RedactingWriter<'a, M::Writer>;

    fn make_writer(&'a self) -> Self::Writer {
        RedactingWriter {
            inner: self.inner.make_writer(),
            redactor: self.redactor.as_deref(),
            format: self.format,
            gate: self.gate,
            buf: Vec::new(),
        }
    }

    fn make_writer_for(&'a self, meta: &tracing::Metadata<'_>) -> Self::Writer {
        RedactingWriter {
            inner: self.inner.make_writer_for(meta),
            redactor: self.redactor.as_deref(),
            format: self.format,
            gate: self.gate,
            buf: Vec::new(),
        }
    }
}

/// One event's worth of output, redacted and written on flush or drop.
struct RedactingWriter<'a, W: Write> {
    inner: W,
    redactor: Option<&'a dyn Redact>,
    format: LogFormat,
    gate: Option<&'static Gate>,
    buf: Vec<u8>,
}

impl<W: Write> RedactingWriter<'_, W> {
    fn emit(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let buf = std::mem::take(&mut self.buf);
        let Some(redactor) = self.redactor else {
            return self.write_line(&buf);
        };
        // The formatters only write UTF-8; a lossy decode keeps any stray
        // bytes from bypassing the hook.
        let text = String::from_utf8_lossy(&buf);
        let output = match self.format {
            LogFormat::Human => redactor.redact_human(&text),
            LogFormat::Json => json::checked(redactor.redact_json(&text), &text),
        };
        self.write_line(output.as_bytes())
    }

    fn write_line(&mut self, line: &[u8]) -> io::Result<()> {
        let _line = match self.gate.map(Gate::enter) {
            // The process is about to exit, so the log ends without this line.
            Some(None) => return Ok(()),
            entered => entered,
        };
        self.inner.write_all(line)
    }
}

impl<W: Write> Write for RedactingWriter<'_, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.emit()?;
        self.inner.flush()
    }
}

impl<W: Write> Drop for RedactingWriter<'_, W> {
    fn drop(&mut self) {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "a logger has nowhere to report its own write failure"
        )]
        let _ = self.flush();
    }
}

#[cfg(test)]
mod registration_tests;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Mutex;
    use verona_types::error::ErrorChain;
    use verona_types::secret::REDACTED;

    /// A sink that keeps everything written to it.
    #[derive(Clone, Default)]
    pub(crate) struct Capture(Arc<Mutex<Vec<u8>>>);

    impl Capture {
        pub(crate) fn text(&self) -> String {
            let bytes = self
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            String::from_utf8(bytes).expect("utf-8 log output")
        }
    }

    impl Write for Capture {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend_from_slice(buf);
            Ok(buf.len())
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
    fn filter_precedence_is_flag_then_env_then_default() {
        let mut config = LogConfig {
            filter: Some("warn".into()),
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
                directives: "error".into(),
                source: FilterSource::Environment
            }
        );
        config.filter = None;
        assert_eq!(
            config.resolve_filter(env),
            ResolvedFilter {
                directives: "error".into(),
                source: FilterSource::Environment
            }
        );
        for env in [None, Some("")] {
            assert_eq!(
                config.resolve_filter(env),
                ResolvedFilter {
                    directives: "info".into(),
                    source: FilterSource::Default
                }
            );
        }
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
    #[expect(
        clippy::disallowed_methods,
        reason = "the test reruns itself with the log variables set in the child's environment"
    )]
    fn env_directives_reads_the_log_variables_of_the_process() {
        const CHILD: &str = "VERONA_TELEMETRY_ENV_TEST_CHILD";
        assert_eq!(LOG_ENV_VAR, "VERONA_LOG");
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

    /// The parser writes a cause into its message and also returns it.
    #[test]
    fn an_invalid_directive_shows_its_cause_once() {
        for (filter, cause) in [
            ("verona=notalevel", "error parsing level filter: "),
            ("verona[span{field=/(/}]=info", "error building NFA"),
        ] {
            let config = LogConfig {
                filter: Some(filter.into()),
                ..LogConfig::default()
            };
            let err = config
                .build_with_writer(Capture::default(), None)
                .expect_err("bad directive");
            let chain = ErrorChain::new(&err).to_string();
            assert_eq!(chain.matches(cause).count(), 1, "{chain}");
        }
    }

    // A foreign callsite can use the target the checked facade reserves.
    pub(super) fn stray_content() {
        tracing::trace!(target: CONTENT_TARGET, "synthetic-raw-content");
    }

    #[test]
    fn content_is_off_even_at_trace() {
        let config = LogConfig {
            filter: Some(format!("trace,{CONTENT_TARGET}=trace")),
            ..LogConfig::default()
        };
        let out = capture(&config, None, || {
            stray_content();
            verona_log::trace!(target: "verona::context", "ordinary trace");
        });
        assert!(out.contains("ordinary trace"), "{out}");
        assert!(!out.contains(CONTENT_TARGET), "{out}");
        assert!(!out.contains("synthetic-raw-content"), "{out}");
    }

    #[test]
    fn content_summary_hides_text() {
        let strict = verona_log::Context::strict();
        for (content, expected) in [
            ("", "<0 bytes, 0 lines>"),
            ("x", "<1 bytes, 1 line>"),
            ("sentinel", "<8 bytes, 1 line>"),
            ("sentinel\nx\n", "<11 bytes, 2 lines>"),
            ("sentinel日é", "<13 bytes, 1 line>"),
            ("日\r\né\n", "<8 bytes, 2 lines>"),
        ] {
            let summary = ContentSummary::new(content);
            assert_eq!(summary.to_string(), expected);
            assert_eq!(format!("{summary:?}"), expected);
            assert_eq!(verona_log::render(&strict, &summary), expected);
            assert_eq!(
                verona_log::render_as!(strict, sensitive!(summary)),
                REDACTED
            );
            let out = capture(&LogConfig::default(), None, || {
                tracing::info!(display = %summary, debug = ?summary, "prepared");
                verona_log::info!("prepared {size}", size = summary; summary);
            });
            assert!(out.contains(&format!("display={expected}")), "{out}");
            assert!(out.contains(&format!("debug={expected}")), "{out}");
            assert!(out.contains(&format!("prepared {expected}")), "{out}");
            assert!(out.contains(&format!("summary={expected:?}")), "{out}");
            assert!(!out.contains("sentinel"), "{out}");
        }
    }

    #[test]
    fn secret_conversion_can_observe_the_same_list() {
        struct Candidate<'a>(&'a SecretList);

        impl From<Candidate<'_>> for String {
            fn from(value: Candidate<'_>) -> Self {
                // A log line in the conversion would take this read lock.
                assert!(value.0.inner.try_read().is_ok());
                "synthetic".into()
            }
        }

        let secrets = SecretList::new();
        assert!(secrets.add(Candidate(&secrets)));
        assert_eq!(secrets.redact("synthetic"), REDACTED);
    }

    #[test]
    fn explicit_short_credentials_and_the_redactor_debug_output_are_scrubbed() {
        let secrets = SecretList::new();
        assert!(secrets.add_credential(&Secret::new("a!")));
        assert!(!secrets.add_credential(&Secret::new("a!")));
        assert!(!secrets.add_credential(&Secret::new(" ")));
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
                redactor: Some(Arc::<SecretList>::clone(&secrets)),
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
                redactor: Some(Arc::<SecretList>::clone(&secrets)),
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
    fn secrets_added_after_build_are_redacted() {
        let secrets = Arc::new(SecretList::new());
        let config = LogConfig {
            redactor: Some(Arc::<SecretList>::clone(&secrets)),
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
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("nested").join("verona.log");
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
        assert!(written.contains(r#""message":"to file""#), "{written}");
        assert!(written.contains(REDACTED), "{written}");
        assert!(!written.contains("topsecretvalue"), "{written}");
    }

    #[test]
    fn unopenable_file_is_reported() {
        let dir = tempfile::tempdir().expect("temp dir");
        let config = LogConfig {
            file: Some(FileSink::json(dir.path())),
            ..LogConfig::default()
        };
        let err = config
            .build_with_writer(Capture::default(), None)
            .expect_err("a directory is not a log file");
        assert!(matches!(err, InitError::OpenFile { .. }), "{err}");
    }
}
