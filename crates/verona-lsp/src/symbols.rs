//! Symbol queries and edit previews for a local workspace (#213).
//!
//! The scheduler authorizes a source file and provides a read filter for
//! secondary locations. The tool itself refuses a file that the model may not
//! see and leaves out the locations in one, as the file tools do
//! ([`PathVisibility`], #869). It only asks a language server for information.
//! No operation runs a server command or applies a workspace edit.

mod positions;
mod query;

use std::{
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use verona_types::BuiltinTool;

use async_trait::async_trait;
use lsp_types::Uri;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use verona_exec::env::Roots;
use verona_permissions::paths::{Access, CheckedPath, PathPolicy};
use verona_tools::{
    context::{ReadPathFilter, ToolContext},
    meta::{FileAccess, ToolMeta},
    result::{ToolError, ToolResult},
    tool::Tool,
};
use verona_tools_fs::visibility::{AgentAccess, AgentExclusion, PathVisibility};

use crate::{
    client::ClientError,
    manager::{Manager, ManagerError},
    registry::Registry,
    source::{self, Source, SourceError},
    uri,
};

const DESCRIPTION: &str = "Query a language server by path and symbol. Use path to select a server even for workspace_symbols. Omit symbol for document_symbols and formatting. Use occurrence to select a one-based textual match. Rename, code actions and formatting return edit previews only.";
const RESULT_BYTES: usize = 128 * 1024;
const DEADLINE: Duration = Duration::from_secs(30);

/// Canonical path approved for one operation. Supply it as the tool's
/// environment alongside a [read filter](ToolContext::with_read_filter).
///
/// It is built only from a [`CheckedPath`], the proof that a [`PathPolicy`]
/// allowed the path, so an arbitrary path cannot be passed off as approved:
///
/// ```compile_fail,E0308
/// use std::path::PathBuf;
/// use verona_lsp::symbols::AuthorizedFile;
/// use verona_permissions::paths::{Access, PathPolicy};
/// # fn policy() -> PathPolicy { unimplemented!() }
///
/// let policy = policy();
/// let path = PathBuf::from("/etc/shadow");
/// let file = AuthorizedFile::new(path); // error: expected `CheckedPath`, found `PathBuf`
/// # drop(file);
/// ```
///
/// The same code with the path checked by the policy compiles:
///
/// ```no_run
/// use std::path::PathBuf;
/// use verona_lsp::symbols::AuthorizedFile;
/// use verona_permissions::paths::{Access, PathPolicy};
/// # fn policy() -> PathPolicy { unimplemented!() }
///
/// let policy = policy();
/// let path = PathBuf::from("/etc/shadow");
/// let file = AuthorizedFile::new(policy.check(&path, Access::Read).unwrap());
/// # drop(file);
/// ```
#[derive(Debug)]
pub struct AuthorizedFile(CheckedPath);

impl AuthorizedFile {
    /// Bind a file path that the session's path policy allowed to this
    /// request.
    #[must_use]
    pub fn new(checked: CheckedPath) -> Self {
        Self(checked)
    }
}

/// A lazy language-server pool and a symbol-level tool for one local workspace.
///
/// When the server fails a query, or Verona cannot find out which server
/// handles the file, the model sees only a fixed text. The [`ToolError`]'s
/// `source()` is then the [`ManagerError`], which can name host paths and quote
/// the server. When the source file cannot be read or found again after the
/// read, it is the [`SourceError`].
#[derive(Debug)]
pub struct SymbolTool {
    root: PathBuf,
    seen: Arc<Seen>,
    description: String,
    manager: Mutex<Manager>,
}

/// What the model may see of the workspace. Its answers read the local disk, so
/// ask for them through [`off_runtime`].
#[derive(Clone, Debug)]
struct Seen {
    visibility: PathVisibility,
    roots: Roots,
    /// Follows the links in a path that a server names. It protects nothing
    /// by itself, since the call's read filter does.
    paths: PathPolicy,
}

impl Seen {
    /// How the path is hidden, at any hop on the way to it.
    fn exclusion(&self, checked: &CheckedPath) -> Option<AgentExclusion> {
        let route = checked.route().iter().map(PathBuf::as_path);
        self.visibility
            .exclusion_of(&self.roots, route.chain([checked.canonical()]))
    }

    /// Whether a location in this file is left out. A path whose links cannot
    /// all be followed, or lead out of the workspace on the way, is too.
    fn hides(&self, path: &Path) -> bool {
        self.paths
            .check(path, Access::Read)
            .map_or(true, |checked| self.exclusion(&checked).is_some())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Operation {
    Definition,
    References,
    Hover,
    DocumentSymbols,
    WorkspaceSymbols,
    IncomingCalls,
    OutgoingCalls,
    Rename,
    CodeActions,
    Formatting,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    operation: Operation,
    path: PathBuf,
    symbol: Option<String>,
    occurrence: Option<NonZeroUsize>,
    new_name: Option<String>,
}

impl Arguments {
    fn parse(value: Value) -> Result<Self, ToolError> {
        let args: Self = serde_json::from_value(value)
            .map_err(|error| ToolError::invalid_arguments(error.to_string()))?;
        let name =
            |s: &String| !s.trim().is_empty() && s.len() <= 1024 && !s.contains(['\0', '\n', '\r']);
        let named = !matches!(
            args.operation,
            Operation::DocumentSymbols | Operation::Formatting
        );
        if args.path.as_os_str().is_empty()
            || args.symbol.is_some() != named
            || args.symbol.as_ref().is_some_and(|s| !name(s))
            || args.new_name.is_some() != (args.operation == Operation::Rename)
            || args.new_name.as_ref().is_some_and(|s| !name(s))
            || args.occurrence.is_some()
                && (!named || args.operation == Operation::WorkspaceSymbols)
        {
            return Err(ToolError::invalid_arguments(
                "Supply path and symbol, omitting symbol for document_symbols or formatting. Only rename needs new_name.",
            ));
        }
        Ok(args)
    }
}

/// Where one query may lead. Clones share the filters.
#[derive(Clone)]
struct Scope {
    root: PathBuf,
    file: PathBuf,
    seen: Arc<Seen>,
    filter: Arc<dyn ReadPathFilter>,
}

impl Scope {
    /// Builds a result from what the server returned. Each location in it can
    /// make [`visible`](Self::visible) follow links and read ignore files, so
    /// this runs off the async runtime.
    async fn project<T: Send + 'static>(
        &self,
        build: impl FnOnce(&Self) -> Result<T, ToolError> + Send + 'static,
    ) -> Result<T, ToolError> {
        let scope = self.clone();
        off_runtime(move || build(&scope)).await?
    }

    /// The path to show for a location, or `None` to leave the location out.
    fn visible(&self, uri: &Uri) -> Option<String> {
        let path = uri::to_path(uri)?;
        path.strip_prefix(&self.root).ok()?;
        // absent-ok: where an unresolved location leads cannot be checked
        // against the ignore files, so treat it as hidden and leave it out. Say
        // nothing of it: a note or a count would tell that a file which may be
        // hidden mentions the symbol (`REVIEW.md`).
        let real = path.canonicalize().ok()?;
        let relative = real.strip_prefix(&self.root).ok()?;
        if (path != self.file || real != self.file)
            && (!self.filter.allows(&path) || !self.filter.allows(&real))
        {
            return None;
        }
        if self.seen.hides(&path) {
            return None;
        }
        relative.to_str().map(str::to_owned)
    }
}

impl SymbolTool {
    /// Build a pool only when the host opted into symbol queries.
    ///
    /// # Errors
    /// Returns a manager error for an inaccessible root.
    pub fn configured(registry: &Registry, root: &Path) -> Result<Option<Self>, ManagerError> {
        registry
            .tools
            .then(|| Self::new(registry.clone(), root))
            .transpose()
    }

    /// Create the tool without starting a server or enabling installation.
    ///
    /// # Errors
    /// Returns a manager error for an inaccessible root.
    pub fn new(registry: Registry, root: &Path) -> Result<Self, ManagerError> {
        let root = root.canonicalize()?;
        let manager = Mutex::new(Manager::new(registry, [root.clone()])?);
        let seen = Seen {
            visibility: PathVisibility::default(),
            roots: Roots::new(&root).map_err(std::io::Error::other)?,
            paths: PathPolicy::builder(&root)
                .without_defaults()
                .build()
                .map_err(std::io::Error::other)?,
        };
        Ok(Self {
            root,
            seen: Arc::new(seen),
            description: String::new(),
            manager,
        }
        .with_visibility(PathVisibility::default()))
    }

    /// Asks this filter which paths are off limits, the one that every tool
    /// of the session shares.
    #[must_use]
    pub fn with_visibility(mut self, visibility: PathVisibility) -> Self {
        self.description = match visibility.note("queried") {
            Some(note) => format!("{DESCRIPTION} {note} Results leave them out."),
            None => DESCRIPTION.to_owned(),
        };
        Arc::make_mut(&mut self.seen).visibility = visibility;
        self
    }

    async fn execute(&self, ctx: &ToolContext, args: &Arguments) -> Result<ToolResult, ToolError> {
        let checked = &ctx.environment_as::<AuthorizedFile>()?.0;
        let approved = checked.canonical();
        let filter = ctx
            .read_filter()
            .ok_or_else(|| ToolError::permission_denied("LSP requires a read policy."))?;
        let named = self.root.join(&args.path);
        let denied =
            || ToolError::permission_denied("LSP requires an authorized local workspace file.");
        let mut manager = self.manager.lock().await;
        // The path policy allowed `approved` when the call was authorized, so
        // it needs no check before it is read. The file can still change
        // before then, so both paths are resolved again once it is read.
        if !approved.starts_with(&self.root) {
            return Err(denied());
        }
        let (seen, file) = (Arc::clone(&self.seen), checked.clone());
        if let Some(exclusion) = off_runtime(move || seen.exclusion(&file)).await? {
            let (shown, access) = (args.path.display().to_string(), AgentAccess::Read);
            return Err(self
                .seen
                .visibility
                .refusal(&shown, exclusion, access, false));
        }
        if !manager.handles(approved).map_err(unavailable)? {
            return Err(ToolError::failed(
                "No managed language server handles this file.",
            ));
        }
        let text = source_text(source::read(approved).await)?;
        for path in [&named, approved] {
            if !source::leads_to(path, approved).map_err(unreadable)? {
                return Err(denied());
            }
        }
        let scope = Scope {
            root: self.root.clone(),
            file: approved.to_path_buf(),
            seen: Arc::clone(&self.seen),
            filter,
        };
        let uri = manager
            .synchronize(approved, text.clone())
            .await
            .map_err(unavailable)?;
        let opened = OpenBuffer {
            manager: &mut manager,
            path: approved,
        };
        let client = opened.manager.client(approved).await.map_err(unavailable)?;
        let result = query::run(client, args, &scope, uri, &text).await?;
        let body = result.to_string();
        if body.len() > RESULT_BYTES {
            return Err(too_many());
        }
        Ok(ToolResult::text(format!(
            "Untrusted language-server evidence. Positions are one-based UTF-16. Edits are previews only.\n{body}"
        )).with_structured(result))
    }
}

// The pool can outlive this operation. Closing on drop prevents stale buffers
// from surviving an interrupt, a timeout, or an early protocol error.
struct OpenBuffer<'a> {
    manager: &'a mut Manager,
    path: &'a Path,
}
impl Drop for OpenBuffer<'_> {
    fn drop(&mut self) {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "drop cannot report a failure, and `synchronize` replaces the text of a buffer that stayed open"
        )]
        let _ = self.manager.close(self.path);
    }
}

/// Runs work that reads the local disk off the async runtime.
async fn off_runtime<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, ToolError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|panicked| ToolError::failed_with_cause("The query failed.", panicked))
}

/// What the model reads when nothing is at the path of the source file.
const MISSING: &str = "The source file does not exist. Check the path.";

// The model learns which of the cases it met.
fn source_text(read: Result<Source, SourceError>) -> Result<String, ToolError> {
    match read {
        Ok(Source::Text(text)) => Ok(text),
        Ok(Source::Missing) => Err(ToolError::failed(MISSING)),
        Ok(Source::Unsupported) => Err(ToolError::failed(format!(
            "Expected a UTF-8 source file of at most {}.",
            source::LIMIT
        ))),
        Err(error) => Err(unreadable(error)),
    }
}

// The operating system's reason is for the host, so it stays in the source.
fn unreadable(error: SourceError) -> ToolError {
    ToolError::failed_with_cause("The source file could not be read.", error)
}

// The model sees a fixed text, because the error can name host paths and
// quote the server. The source keeps the error for the host.
fn unavailable(error: impl Into<ManagerError>) -> ToolError {
    ToolError::failed_with_cause(
        "The language server was unavailable or did not support this request.",
        error.into(),
    )
}

// A server that never answers normally meets this deadline before the
// client's, which is as long and starts later.
fn timed_out() -> ToolError {
    ToolError::timeout_with_cause(
        DEADLINE,
        ManagerError::from(ClientError::Timeout("a symbol query")),
    )
}

fn too_many() -> ToolError {
    ToolError::failed("The complete result would be too large. Narrow the query.")
}

#[async_trait]
impl Tool for SymbolTool {
    fn name(&self) -> &'static str {
        BuiltinTool::Lsp.name()
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn input_schema(&self) -> Value {
        json!({
            "type":"object",
            "properties":{
                "operation":{"type":"string","enum":["definition","references","hover","document_symbols","workspace_symbols","incoming_calls","outgoing_calls","rename","code_actions","formatting"]},
                "path":{"type":"string","minLength":1},
                "symbol":{"type":"string","minLength":1},
                "occurrence":{"type":"integer","minimum":1},
                "new_name":{"type":"string","minLength":1}
            },
            "required":["operation","path"],
            "additionalProperties":false
        })
    }

    fn meta(&self) -> ToolMeta {
        ToolMeta::read_only().with_files(FileAccess::Symbols)
    }

    fn missing_path_text(&self, _given: &str, _displayed: &str) -> Option<String> {
        Some(MISSING.to_owned())
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        ctx.check_cancelled()?;
        let args = Arguments::parse(args)?;
        tokio::select! {
            biased;
            () = ctx.cancellation().cancelled() => Err(ToolError::Cancelled),
            result = tokio::time::timeout(DEADLINE, self.execute(ctx, &args)) => {
                #[expect(
                    clippy::map_err_ignore,
                    reason = "a timeout's error says only that it passed, which the tool's error says with its length"
                )]
                let answered = result.map_err(|_| timed_out())?;
                answered
            }
        }
    }
}

// Two attributes, not cfg(all(test, unix)): clippy recognizes test code only
// by a plain `cfg(test)`.
#[cfg(test)]
#[cfg(unix)]
mod tests {
    use std::{fs, os::unix::fs::symlink};

    use verona_tools::context::{EnvironmentHandle, test_operation_id};

    use super::*;
    use crate::registry::RegistryError;

    // `source.rs` tests that `read` returns these errors, and
    // `tests/symbols.rs` runs the tool on a file it may not open.
    #[test]
    fn every_failed_read_keeps_its_cause_and_shows_a_fixed_text() {
        for kind in [SourceError::Metadata, SourceError::Open, SourceError::Read] {
            let cause = kind(std::io::Error::other("private detail"));
            let expected = cause.to_string();
            let error = source_text(Err(cause)).unwrap_err();
            let source = std::error::Error::source(&error)
                .and_then(|source| source.downcast_ref::<SourceError>())
                .expect("the failed read");
            assert_eq!(source.to_string(), expected);
            assert_eq!(
                error.into_result(),
                ToolResult::error("The source file could not be read.")
            );
        }
    }

    #[derive(Debug)]
    struct EveryPath;
    impl ReadPathFilter for EveryPath {
        fn allows(&self, _: &Path) -> bool {
            true
        }
    }

    #[tokio::test]
    async fn a_query_error_keeps_the_failed_restart_of_a_server_that_had_the_file_open() {
        const TEXT: &str = "🚩 def greet():\n";
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let file = root.join("source.sym");
        fs::write(&file, TEXT).unwrap();
        let program = root.join("server");
        symlink("/bin/sh", &program).unwrap();
        // The server exits as soon as the file is open.
        let definitions = serde_json::from_value(json!({"fixture":{
            "command": program,
            "args": [
                "-c",
                r#"exec "$0" "$1" --exit=textDocument/didOpen"#,
                verona_testkit::checkout::python(),
                verona_testkit::package_path!("tests/symbols.py"),
            ],
            "languages": {"example": ["sym"]},
        }}))
        .unwrap();
        let tool = SymbolTool::new(Registry::new(definitions).unwrap(), &root).unwrap();
        // With the file already open, the query first reaches the server when
        // it looks the server up again.
        {
            let mut manager = tool.manager.lock().await;
            manager.open(&file, TEXT.into()).await.unwrap();
            fs::remove_file(&program).unwrap();
            tokio::time::timeout(Duration::from_secs(10), async {
                while manager.client(&file).await.is_ok() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the server exits");
        }

        let checked = PathPolicy::new(&root)
            .unwrap()
            .check(&file, Access::Read)
            .unwrap();
        let ctx = ToolContext::new(test_operation_id(1))
            .with_environment(EnvironmentHandle::new(AuthorizedFile::new(checked)))
            .with_read_filter(Arc::new(EveryPath));
        let error = tool
            .call(
                &ctx,
                json!({"operation":"document_symbols","path":"source.sym"}),
            )
            .await
            .unwrap_err();
        let source = std::error::Error::source(&error).and_then(|source| source.downcast_ref());
        assert!(
            matches!(
                source,
                Some(ManagerError::Registry(RegistryError::Missing(path))) if *path == program
            ),
            "{error:?}"
        );
        assert_eq!(
            error.into_result(),
            ToolResult::error(
                "The language server was unavailable or did not support this request."
            )
        );
    }
}
