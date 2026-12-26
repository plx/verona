//! The write tool, and the guarded file access it shares with the edit tools.
//!
//! Owned by #81: Edit, multi-edit, and write tools.
//!
//! [`WriteTool`] writes a whole file, creating it or replacing its contents.
//! The edit tools in [`crate::edit`] change part of a file. All three follow
//! the same rules:
//!
//! - **Read before write.** Each tool holds the session's
//!   [`FileStateTracker`], the one the read tool records into. A tool refuses
//!   to change a file the agent has not read, or one whose contents changed
//!   after the agent last read or wrote it. Replacing a whole file also needs
//!   a read of the whole file; an exact-match edit only needs some read,
//!   since its `old_string` proves what it replaces. After a successful write
//!   the tool records it, so the agent can keep changing the file without
//!   reading it again. An edit after a partial read is recorded as partial,
//!   so it does not stand in for a full read before a whole-file write.
//! - **Same file, same key.** The tracker is keyed by the path
//!   [`Environment::resolve`] returns: absolute and lexically normalized,
//!   whatever spelling the model used.
//! - **Encoding and line endings are kept.** A file is decoded with
//!   [`text::decode`] and written back in the same encoding, with the same
//!   byte order mark and line-ending style. Text the model sends with `\n`
//!   line endings is converted to the file's style. A new file is written as
//!   UTF-8, exactly as given.
//! - **What the model may not see is off limits.** A tool refuses to create,
//!   change or delete a path that is hidden at any hop of its symbolic-link
//!   resolution, with [`PathVisibility::refuse`]. No permission rule or
//!   approval lifts the refusal (#745).
//! - **Writes are atomic.** Every write goes through
//!   [`Environment::write_atomic`], so a reader sees the old contents or the
//!   new, never a mix.
//! - **The client sees a diff.** Each result carries a unified diff of the
//!   change as its [`ClientRendering`]. The model sees only a short summary.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use similar::TextDiff;
use verona_exec::env::{EnvError, Environment, FileKind, ResolvedPath, Roots};
use verona_tools::context::ToolContext;
use verona_tools::meta::{FileAccess, ToolMeta};
use verona_tools::result::{ClientRendering, FileDiff, ToolError, ToolResult};
use verona_tools::tool::Tool;
use verona_types::{BuiltinTool, ByteSize};

use crate::detect::FileLimits;
use crate::state::{FileSnapshot, FileStateTracker, ReadRange, StaleFile, WriteCheck};
use crate::text::{self, normalize_line_endings};
use crate::visibility::{AgentAccess, PathVisibility};

/// How long [`unified_diff`] may spend finding a minimal diff before it
/// settles for a larger one.
const DIFF_TIMEOUT: Duration = Duration::from_secs(1);

/// The lines of context around each change in a rendered diff.
const DIFF_CONTEXT: usize = 3;

const WRITE_DESCRIPTION: &str = "\
Writes a whole file, creating it or replacing everything in it.

- To change part of an existing file, use edit or multi_edit instead. They \
send only the changed text and cannot lose the rest of the file.
- To replace an existing file, you must have read all of it with read, and it \
must not have changed since. The call is refused otherwise.
- Missing parent directories are created.
- An existing file keeps its encoding, byte order mark and line-ending style. \
Write content with \\n line endings; they are converted to the file's style. \
A new file is written as UTF-8, exactly as given.";

/// Writes a whole file, creating it or replacing its contents.
///
/// The tool is named `write`. It takes a `path`, relative to the
/// environment's primary root or absolute within its roots, and the new
/// `content`. Replacing an existing file requires that the agent read the
/// whole file and that it has not changed since; see the
/// [module documentation](self) for the other rules.
///
/// The tool needs an `Arc<dyn Environment>` in its [`ToolContext`].
#[derive(Debug)]
pub struct WriteTool {
    files: Arc<FileStateTracker>,
    limits: FileLimits,
    visibility: PathVisibility,
    description: String,
}

impl WriteTool {
    /// A write tool that checks and records writes in `files`, the tracker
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
        self.description = describe(WRITE_DESCRIPTION, &visibility, "created or replaced");
        self.visibility = visibility;
        self
    }

    /// Uses these size limits. An existing file over
    /// [`FileLimits::max_text_bytes`] cannot be replaced, since the agent
    /// cannot have read it whole.
    #[must_use]
    pub const fn with_limits(mut self, limits: FileLimits) -> Self {
        self.limits = limits;
        self
    }
}

/// The write tool's arguments.
#[derive(Debug, Deserialize)]
struct WriteArgs {
    path: String,
    content: String,
}

#[async_trait]
impl Tool for WriteTool {
    fn name(&self) -> &'static str {
        BuiltinTool::Write.name()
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
                    "description": "The file to write: a path relative to the workspace root, or an absolute path inside the workspace."
                },
                "content": {
                    "type": "string",
                    "description": "The complete new contents of the file."
                }
            },
            "required": ["path", "content"],
            "additionalProperties": false
        })
    }

    fn output_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "The file, relative to the workspace root when it is inside it."},
                "created": {"type": "boolean", "description": "Whether the file did not exist before."},
                "changed": {"type": "boolean", "description": "Whether anything was written. False when the file already had this content."},
                "bytes": {"type": "integer", "description": "The size of the file on disk afterwards."},
                "lines": {"type": "integer", "description": "The number of lines in the content."}
            },
            "required": ["path", "created", "changed", "bytes", "lines"]
        }))
    }

    fn meta(&self) -> ToolMeta {
        ToolMeta::conservative()
            .with_files(FileAccess::Edit)
            .with_open_world(false)
            .with_idempotent(true)
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        let args: WriteArgs = parse_args(args)?;
        let env = environment(ctx)?.as_ref();
        let target = Target::resolve(env, &args.path, &self.visibility).await?;
        let existing = load(env, &target, self.limits).await?;

        match self.files.check_write(
            &target.path,
            &target.display,
            existing.as_ref().map(|file| &file.snapshot),
        ) {
            Ok(WriteCheck::NewFile) => {}
            Ok(WriteCheck::Unchanged(record)) if record.range.is_full() => {}
            Ok(WriteCheck::Unchanged(_)) => {
                return Err(ToolError::failed(format!(
                    "Only part of {} has been read, so replacing all of it could lose text you have not seen. Read the whole file first, or use edit to change part of it.",
                    target.display
                )));
            }
            Err(error @ StaleFile::Deleted { .. }) => {
                // Forget the old file, so that a second call creates a new
                // one. The first call tells the model the file went away.
                self.files.forget(&target.path);
                return Err(ToolError::failed(format!(
                    "{error} Call write again if you still mean to create it."
                )));
            }
            Err(error) => return Err(ToolError::failed(error.to_string())),
        }

        let new_text = normalize_line_endings(&args.content);
        let (bytes, old_text) = match &existing {
            None => (args.content.as_bytes().to_vec(), None),
            Some(file) => match text::decode(&file.bytes) {
                Ok(decoded) => {
                    // A file with no line breaks has no style to keep, so the
                    // content's own line endings stand.
                    let encoded = if decoded.line_endings.total() == 0 {
                        decoded.format.encode_verbatim(&args.content)
                    } else {
                        decoded.format.encode(&args.content)
                    };
                    let bytes = encoded.map_err(|error| encode_error(&target, &error))?;
                    (bytes, Some(decoded.normalized().into_owned()))
                }
                // The agent read the whole file, yet it does not decode as
                // text: replace it with the content as UTF-8.
                Err(_) => (args.content.as_bytes().to_vec(), Some(String::new())),
            },
        };

        let created = existing.is_none();
        let lines = count_lines(&new_text);
        let structured = |changed: bool| {
            json!({
                "path": target.display,
                "created": created,
                "changed": changed,
                "bytes": bytes.len(),
                "lines": lines,
            })
        };
        if existing.as_ref().is_some_and(|file| file.bytes == bytes) {
            return Ok(ToolResult::text(format!(
                "{} already has this content, so nothing was written.",
                target.display
            ))
            .with_structured(structured(false)));
        }

        ctx.check_cancelled()?;
        commit(env, &self.files, &target, &bytes, ReadRange::Full).await?;

        let summary = if created {
            format!("Created {} ({}).", target.display, plural(lines, "line"))
        } else {
            format!(
                "Replaced the contents of {} ({}).",
                target.display,
                plural(lines, "line")
            )
        };
        let diff = diff_of_write(&target, old_text, new_text.into_owned()).await?;
        Ok(ToolResult::text(summary)
            .with_structured(structured(true))
            .with_rendering(ClientRendering::Diff {
                files: vec![FileDiff::new(&target.display, diff)],
            }))
    }
}

/// Renders the change from `old` to `new` as a unified diff with three lines
/// of context, for a client to show.
///
/// `path` labels both sides. `old` is `None` for a file that did not exist,
/// which labels the old side `/dev/null`. Both texts should use `\n` line
/// endings, as [`text::Decoded::normalized`] gives them. Identical texts give
/// an empty string.
///
/// ```
/// use verona_tools_fs::write::unified_diff;
///
/// let diff = unified_diff("notes.txt", Some("one\ntwo\n"), "one\n2\n");
/// assert_eq!(diff, "--- notes.txt\n+++ notes.txt\n@@ -1,2 +1,2 @@\n one\n-two\n+2\n");
///
/// let created = unified_diff("new.txt", None, "hello\n");
/// assert_eq!(created, "--- /dev/null\n+++ new.txt\n@@ -0,0 +1 @@\n+hello\n");
/// ```
#[must_use]
pub fn unified_diff(path: &str, old: Option<&str>, new: &str) -> String {
    let diff = TextDiff::configure()
        .timeout(DIFF_TIMEOUT)
        .diff_lines(old.unwrap_or(""), new);
    diff.unified_diff()
        .context_radius(DIFF_CONTEXT)
        .header(old.map_or("/dev/null", |_| path), path)
        .to_string()
}

/// Renders the change a tool has just written to `target` with
/// [`unified_diff`], on the blocking pool, since it can take
/// [`DIFF_TIMEOUT`].
///
/// The file has changed by now, so this does not stop when the call is
/// cancelled: the call still has to report the change. A panic resumes in the
/// caller.
pub(crate) async fn diff_of_write(
    target: &Target,
    old: Option<String>,
    new: String,
) -> Result<String, ToolError> {
    let path = target.display.clone();
    tokio::task::spawn_blocking(move || unified_diff(&path, old.as_deref(), &new))
        .await
        .map_err(|error| match error.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            Err(stopped) => ToolError::failed_with_cause(
                format!(
                    "{} was written, but Verona stopped before it could show the change.",
                    target.display
                ),
                stopped,
            ),
        })
}

/// A tool description: `base`, then a bullet about the paths that
/// `visibility` hides, which cannot be `refused`.
pub(crate) fn describe(base: &str, visibility: &PathVisibility, refused: &str) -> String {
    match visibility.note(refused) {
        Some(note) => format!("{base}\n- {note}"),
        None => base.to_owned(),
    }
}

/// Parses a tool's arguments.
pub(crate) fn parse_args<T: DeserializeOwned>(args: Value) -> Result<T, ToolError> {
    serde_json::from_value(args).map_err(|error| ToolError::invalid_arguments(error.to_string()))
}

/// The environment a file tool acts on.
pub(crate) fn environment(ctx: &ToolContext) -> Result<&Arc<dyn Environment>, ToolError> {
    ctx.environment_as::<Arc<dyn Environment>>()
}

/// A file a tool was asked to change.
#[derive(Debug)]
pub(crate) struct Target {
    /// The resolved path, which the environment and the tracker use.
    pub(crate) path: ResolvedPath,
    /// The path to show the model and the client, as
    /// [`Roots::display`](verona_exec::env::Roots::display) renders it.
    pub(crate) display: String,
}

impl Target {
    /// Resolves the path the model gave, and refuses it when `visibility`
    /// hides it.
    pub(crate) async fn resolve(
        env: &dyn Environment,
        path: &str,
        visibility: &PathVisibility,
    ) -> Result<Self, ToolError> {
        let resolved = env
            .resolve(Path::new(path))
            .map_err(|error| env_error(env.roots(), "resolve", path, error))?;
        let display = env.roots().display(&resolved);
        visibility
            .refuse(env, &resolved, false, &display, AgentAccess::Write)
            .await?;
        Ok(Self {
            path: resolved,
            display,
        })
    }
}

/// A file's contents as a tool found them.
#[derive(Debug)]
pub(crate) struct Existing {
    /// The whole contents.
    pub(crate) bytes: Vec<u8>,
    /// A snapshot of the contents, to check against the tracker.
    pub(crate) snapshot: FileSnapshot,
}

/// Reads the whole file at `target`, or returns `None` when nothing is
/// there.
pub(crate) async fn load(
    env: &dyn Environment,
    target: &Target,
    limits: FileLimits,
) -> Result<Option<Existing>, ToolError> {
    let metadata = match env.metadata(&target.path).await {
        Ok(metadata) => metadata,
        Err(error) if error.is_not_found() => return Ok(None),
        Err(error) => return Err(env_error(env.roots(), "read", &target.display, error)),
    };
    match metadata.kind {
        FileKind::File => {}
        FileKind::Dir => {
            return Err(ToolError::failed(format!(
                "{} is a directory, not a file.",
                target.display
            )));
        }
        FileKind::Symlink | FileKind::Other => {
            return Err(ToolError::failed(format!(
                "{} is not a regular file.",
                target.display
            )));
        }
    }
    limits.check(ByteSize::new(metadata.len)).map_err(|error| {
        ToolError::failed(format!("{} cannot be changed: {error}.", target.display))
    })?;
    let bytes = env
        .read(&target.path)
        .await
        .map_err(|error| env_error(env.roots(), "read", &target.display, error))?;
    let snapshot = FileSnapshot::new(&bytes, metadata.modified);
    Ok(Some(Existing { bytes, snapshot }))
}

/// Writes `bytes` to `target` atomically and records the write, so the
/// agent can change the file again without reading it.
///
/// `seen` is how much of the new contents the agent knows. After replacing
/// a whole file, or editing one it had read whole, that is
/// [`ReadRange::Full`]. An edit after a partial read leaves the agent's view
/// partial, so the record stays partial and a later whole-file write still
/// needs a full read.
pub(crate) async fn commit(
    env: &dyn Environment,
    files: &FileStateTracker,
    target: &Target,
    bytes: &[u8],
    seen: ReadRange,
) -> Result<(), ToolError> {
    env.write_atomic(&target.path, bytes)
        .await
        .map_err(|error| env_error(env.roots(), "write", &target.display, error))?;
    let modified = env
        .metadata(&target.path)
        .await
        // absent-ok: without a modification time the record still holds the
        // digest, which is what write checks compare.
        .ok()
        .and_then(|metadata| metadata.modified);
    let snapshot = FileSnapshot::new(bytes, modified);
    if seen.is_full() {
        files.record_write(&target.path, snapshot);
    } else {
        files.record_read(&target.path, snapshot, seen);
    }
    Ok(())
}

/// The error for text the file's encoding cannot hold.
pub(crate) fn encode_error(target: &Target, error: &text::EncodeError) -> ToolError {
    ToolError::failed(text::encode_refusal(&target.display, error))
}

/// Lowers an environment error to a tool error. `action` is what the tool
/// was doing, such as `read`, and `path` names the file for the model. A path
/// in `error` is shown as `roots` display it.
pub(crate) fn env_error(roots: &Roots, action: &str, path: &str, error: EnvError) -> ToolError {
    match error {
        EnvError::OutsideRoots { path } => {
            let path = roots.display(&path);
            ToolError::permission_denied(format!("{path} is outside the workspace."))
        }
        EnvError::EscapesRoots { path, target } => ToolError::permission_denied(format!(
            "{} leads to {}, outside the workspace.",
            roots.display(&path),
            roots.display(&target)
        )),
        EnvError::InvalidPath { reason, .. } => {
            ToolError::invalid_arguments(format!("`path` is not usable: {reason}."))
        }
        EnvError::IsADirectory { .. } => {
            ToolError::failed(format!("{path} is a directory, not a file."))
        }
        EnvError::NotADirectory { .. } => ToolError::failed(format!(
            "Could not {action} {path}: part of the path is a file, not a directory."
        )),
        EnvError::PermissionDenied { .. } => ToolError::failed(format!(
            "Could not {action} {path}: permission denied. The file may be read-only."
        )),
        other @ (EnvError::NotFound { .. }
        | EnvError::Unsupported { .. }
        | EnvError::Io { .. }
        | EnvError::Backend(_)
        | EnvError::Process(_)) => ToolError::failed(format!(
            "Could not {action} {path}: {}.",
            other.describe(roots)
        )),
    }
}

/// The number of lines in `text`, which uses `\n` line endings. A final
/// line without a line ending counts.
pub(crate) fn count_lines(text: &str) -> usize {
    let breaks = text.matches('\n').count();
    if text.is_empty() || text.ends_with('\n') {
        breaks
    } else {
        breaks + 1
    }
}

/// `1 line`, `2 lines`.
pub(crate) fn plural(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("1 {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

/// Fixtures shared by the edit and write tool tests and the tracker tests.
#[cfg(test)]
pub(crate) mod testing {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use serde_json::Value;
    use tokio_util::sync::CancellationToken;
    use verona_exec::env::{Environment, ResolvedPath, Roots};
    use verona_exec::local::LocalEnvironment;
    use verona_tools::context::{EnvironmentHandle, ToolContext, test_operation_id};
    use verona_tools::result::ToolResult;
    use verona_tools::tool::Tool;

    use crate::state::{FileSnapshot, FileStateTracker, ReadRange};

    /// Resolves `path` against the root `/work`, without a file system.
    pub(crate) fn resolved(path: &str) -> ResolvedPath {
        // Windows needs a drive in an absolute path.
        let root = std::path::absolute("/work").unwrap();
        Roots::new(root).unwrap().resolve(Path::new(path)).unwrap()
    }

    /// Runs `test` on a runtime with one thread for blocking work.
    pub(crate) fn with_one_blocking_thread(test: impl Future<Output = ()>) {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap()
            .block_on(test);
    }

    /// A temporary workspace with a local environment, a tracker, and a
    /// context for calling tools. The directory is removed on drop.
    pub(crate) struct Workspace {
        root: tempfile::TempDir,
        pub(crate) env: Arc<dyn Environment>,
        pub(crate) files: Arc<FileStateTracker>,
        pub(crate) ctx: ToolContext,
    }

    impl Workspace {
        pub(crate) fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let env: Arc<dyn Environment> = Arc::new(LocalEnvironment::new(root.path()).unwrap());
            let ctx = ToolContext::new(test_operation_id(1))
                .with_environment(EnvironmentHandle::new(Arc::clone(&env)));
            Self {
                root,
                env,
                files: Arc::new(FileStateTracker::new()),
                ctx,
            }
        }

        /// The real path of a file in the workspace.
        pub(crate) fn path(&self, name: &str) -> PathBuf {
            self.root.path().join(name)
        }

        /// The workspace's primary root as the environment reports it.
        pub(crate) fn root(&self) -> &Path {
            self.env.roots().primary()
        }

        /// Writes a file directly, as the user or another process would.
        pub(crate) fn put(&self, name: &str, bytes: impl AsRef<[u8]>) {
            let path = self.path(name);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(path, bytes).unwrap();
        }

        /// Reads a file directly.
        pub(crate) fn get(&self, name: &str) -> Vec<u8> {
            std::fs::read(self.path(name)).unwrap()
        }

        /// Records a read of `range` of a file, as the read tool does.
        pub(crate) async fn read_range(&self, name: &str, range: ReadRange) {
            let path = self.env.resolve(Path::new(name)).unwrap();
            let bytes = self.env.read(&path).await.unwrap();
            let modified = self.env.metadata(&path).await.unwrap().modified;
            self.files
                .record_read(&path, FileSnapshot::new(&bytes, modified), range);
        }

        /// Records a read of a whole file.
        pub(crate) async fn read(&self, name: &str) {
            self.read_range(name, ReadRange::Full).await;
        }

        /// Calls a tool that writes the file `name`, and cancels the call
        /// while it waits for its diff, the only wait after it records the
        /// write. Fails if the tool makes the diff on the calling thread.
        ///
        /// Call it under [`with_one_blocking_thread`]. It holds that thread
        /// during each poll of the call, so a job that a poll starts there
        /// cannot end before the call waits for it.
        pub(crate) async fn cancel_during_diff(
            &self,
            tool: &dyn Tool,
            name: &str,
            args: Value,
        ) -> ToolResult {
            let path = self.env.resolve(Path::new(name)).unwrap();
            let before = self.files.get(&path);
            let token = CancellationToken::new();
            let ctx = self.ctx.clone().with_cancellation(token.clone());
            let mut call = tool.call(&ctx, args);
            let mut hold = None;
            let result = std::future::poll_fn(|cx| {
                let poll = call.as_mut().poll(cx);
                if poll.is_pending() {
                    if self.files.get(&path) != before {
                        token.cancel();
                    }
                    // The thread runs its jobs in order. Take it again behind
                    // the job that the call waits for, then let that job run
                    // by dropping the last hold.
                    let (release, released) = std::sync::mpsc::channel::<()>();
                    tokio::task::spawn_blocking(move || released.recv());
                    hold = Some(release);
                }
                poll
            })
            .await;
            drop(hold);
            assert!(token.is_cancelled(), "the diff held the calling thread");
            result.unwrap()
        }

        /// Makes the workspace a Git checkout whose `.gitignore` excludes
        /// `debug.log` and whose agent ignore file excludes `secrets/`, with
        /// a file in each, both recorded as read. On Unix it also adds
        /// `alias`, a link to `secrets/key.txt`, `door`, a link to
        /// `secrets`, and `chain`, a link to `secrets/out`, which links back
        /// out to `debug.log`.
        pub(crate) async fn put_ignore_files(&self) {
            std::fs::create_dir_all(self.path(".git")).unwrap();
            self.put(".gitignore", "*.log\n");
            self.put(".veronaignore", "secrets/\n");
            self.put("secrets/key.txt", "hunter2\n");
            self.put("debug.log", "started\n");
            self.read("secrets/key.txt").await;
            self.read("debug.log").await;
            #[cfg(unix)]
            {
                use std::os::unix::fs::symlink;
                symlink("secrets/key.txt", self.path("alias")).unwrap();
                symlink("secrets", self.path("door")).unwrap();
                symlink("../debug.log", self.path("secrets/out")).unwrap();
                symlink("secrets/out", self.path("chain")).unwrap();
                self.read("alias").await;
                self.read("chain").await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    use serde_json::json;
    use tokio_util::sync::CancellationToken;
    use verona_tools::context::test_operation_id;
    use verona_tools::meta::ConcurrencyClass;
    use verona_types::LineNumber;

    use super::testing::{Workspace, resolved, with_one_blocking_thread};
    use super::*;

    fn tool(ws: &Workspace) -> WriteTool {
        WriteTool::new(Arc::clone(&ws.files))
    }

    async fn write(ws: &Workspace, path: &str, content: &str) -> Result<ToolResult, ToolError> {
        tool(ws)
            .call(&ws.ctx, json!({"path": path, "content": content}))
            .await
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
    async fn creates_a_new_file_and_its_parents() {
        let ws = Workspace::new();
        let result = write(&ws, "src/new/mod.rs", "pub fn one() {}\n// end\n")
            .await
            .unwrap();
        assert!(!result.is_error);
        assert_eq!(result.joined_text(), "Created src/new/mod.rs (2 lines).");
        assert_eq!(ws.get("src/new/mod.rs"), b"pub fn one() {}\n// end\n");
        assert_eq!(
            result.structured,
            Some(json!({
                "path": "src/new/mod.rs",
                "created": true,
                "changed": true,
                "bytes": 23,
                "lines": 2,
            }))
        );
        assert_eq!(
            diff_of(&result),
            "--- /dev/null\n+++ src/new/mod.rs\n@@ -0,0 +1,2 @@\n+pub fn one() {}\n+// end\n"
        );
    }

    #[tokio::test]
    async fn a_new_file_is_written_verbatim() {
        let ws = Workspace::new();
        write(&ws, "win.txt", "a\r\nb\r\n").await.unwrap();
        assert_eq!(ws.get("win.txt"), b"a\r\nb\r\n");
    }

    #[tokio::test]
    async fn the_agent_can_rewrite_its_own_file_without_reading_it() {
        let ws = Workspace::new();
        write(&ws, "a.txt", "one\n").await.unwrap();
        let result = write(&ws, "a.txt", "two\n").await.unwrap();
        assert_eq!(
            result.joined_text(),
            "Replaced the contents of a.txt (1 line)."
        );
        assert_eq!(ws.get("a.txt"), b"two\n");
        assert_eq!(
            diff_of(&result),
            "--- a.txt\n+++ a.txt\n@@ -1 +1 @@\n-one\n+two\n"
        );
    }

    #[test]
    fn a_write_cancelled_during_its_diff_still_reports_the_change() {
        with_one_blocking_thread(async {
            let ws = Workspace::new();
            ws.put("a.txt", "one\ntwo\n");
            ws.read("a.txt").await;
            let args = json!({"path": "a.txt", "content": "one\n2\n"});
            let result = ws.cancel_during_diff(&tool(&ws), "a.txt", args).await;
            assert_eq!(
                result.joined_text(),
                "Replaced the contents of a.txt (2 lines)."
            );
            assert_eq!(ws.get("a.txt"), b"one\n2\n");
            assert_eq!(
                diff_of(&result),
                "--- a.txt\n+++ a.txt\n@@ -1,2 +1,2 @@\n one\n-two\n+2\n"
            );
        });
    }

    #[test]
    fn a_diff_that_a_stopped_runtime_drops_says_the_file_was_written() {
        let target = Target {
            path: resolved("/work/a.txt"),
            display: "a.txt".into(),
        };
        // The runtime stops at the end of this statement. After that it drops
        // blocking work at once, so one poll is enough.
        let stopped = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .handle()
            .clone();
        let _entered = stopped.enter();
        let diff = pin!(diff_of_write(&target, None, "one\n".into()));
        let ended = diff.poll(&mut Context::from_waker(Waker::noop()));
        let Poll::Ready(Err(error)) = ended else {
            panic!("{ended:?}");
        };
        assert_eq!(
            error.to_string(),
            "a.txt was written, but Verona stopped before it could show the change."
        );
        assert!(std::error::Error::source(&error).is_some());
    }

    #[tokio::test]
    async fn an_unread_file_is_not_replaced() {
        let ws = Workspace::new();
        ws.put("a.txt", "mine\n");
        let error = write(&ws, "a.txt", "yours\n").await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "a.txt has not been read yet. Read it before changing it."
        );
        assert_eq!(ws.get("a.txt"), b"mine\n");
    }

    #[tokio::test]
    async fn a_partly_read_file_is_not_replaced() {
        let ws = Workspace::new();
        ws.put("a.txt", "1\n2\n3\n");
        ws.read_range(
            "a.txt",
            ReadRange::Lines {
                first: LineNumber::FIRST,
                count: 2,
            },
        )
        .await;
        let error = write(&ws, "a.txt", "new\n").await.unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("Only part of a.txt has been read"),
            "{error}"
        );
        assert_eq!(ws.get("a.txt"), b"1\n2\n3\n");

        ws.read("a.txt").await;
        write(&ws, "a.txt", "new\n").await.unwrap();
        assert_eq!(ws.get("a.txt"), b"new\n");
    }

    #[tokio::test]
    async fn a_stale_file_is_not_replaced() {
        let ws = Workspace::new();
        ws.put("a.txt", "old\n");
        ws.read("a.txt").await;
        ws.put("a.txt", "changed by the user\n");
        let error = write(&ws, "a.txt", "new\n").await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "a.txt has changed since it was last read, by the user or another process. Read it again before changing it."
        );
        assert_eq!(ws.get("a.txt"), b"changed by the user\n");
    }

    #[tokio::test]
    async fn a_deleted_file_is_recreated_on_the_second_try() {
        let ws = Workspace::new();
        ws.put("a.txt", "old\n");
        ws.read("a.txt").await;
        std::fs::remove_file(ws.path("a.txt")).unwrap();

        let error = write(&ws, "a.txt", "new\n").await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("was deleted after it was last read"),
            "{error}"
        );
        assert!(!ws.path("a.txt").exists());

        let result = write(&ws, "a.txt", "new\n").await.unwrap();
        assert_eq!(result.joined_text(), "Created a.txt (1 line).");
        assert_eq!(ws.get("a.txt"), b"new\n");
    }

    #[tokio::test]
    async fn crlf_and_bom_are_kept() {
        let ws = Workspace::new();
        ws.put("data.csv", b"\xEF\xBB\xBFname,value\r\nx,1\r\n");
        ws.read("data.csv").await;
        let result = write(&ws, "data.csv", "name,value\nx,1\ny,2\n")
            .await
            .unwrap();
        assert_eq!(
            ws.get("data.csv"),
            b"\xEF\xBB\xBFname,value\r\nx,1\r\ny,2\r\n"
        );
        // The diff ignores line endings and the byte order mark.
        assert_eq!(
            diff_of(&result),
            "--- data.csv\n+++ data.csv\n@@ -1,2 +1,3 @@\n name,value\n x,1\n+y,2\n"
        );
    }

    #[tokio::test]
    async fn utf16_is_kept() {
        let ws = Workspace::new();
        let utf16le =
            |text: &str| -> Vec<u8> { text.encode_utf16().flat_map(u16::to_le_bytes).collect() };
        let mut original = b"\xFF\xFE".to_vec();
        original.extend(utf16le("[a]\r\nx=1\r\n"));
        ws.put("settings.ini", &original);
        ws.read("settings.ini").await;
        write(&ws, "settings.ini", "[a]\nx=2 ü\n").await.unwrap();
        let mut expected = b"\xFF\xFE".to_vec();
        expected.extend(utf16le("[a]\r\nx=2 ü\r\n"));
        assert_eq!(ws.get("settings.ini"), expected);
    }

    #[tokio::test]
    async fn a_file_without_line_breaks_takes_the_contents_line_endings() {
        let ws = Workspace::new();
        ws.put("one-line.txt", "no newline");
        ws.read("one-line.txt").await;
        write(&ws, "one-line.txt", "a\r\nb\r\n").await.unwrap();
        assert_eq!(ws.get("one-line.txt"), b"a\r\nb\r\n");
    }

    #[tokio::test]
    async fn text_the_encoding_cannot_hold_is_refused() {
        let ws = Workspace::new();
        let (latin1, _, _) =
            encoding_rs::WINDOWS_1252.encode("Déjà vu: the café served crème brûlée.\n");
        ws.put("menu.txt", &latin1);
        ws.read("menu.txt").await;
        let error = write(&ws, "menu.txt", "日本\n").await.unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("menu.txt was not changed: the text contains '日', which windows-1252 cannot represent."),
            "{error}"
        );
        assert_eq!(ws.get("menu.txt"), latin1.as_ref());

        write(&ws, "menu.txt", "Crème fraîche.\n").await.unwrap();
        assert_eq!(ws.get("menu.txt"), b"Cr\xE8me fra\xEEche.\n");
    }

    #[tokio::test]
    async fn identical_content_is_not_written() {
        let ws = Workspace::new();
        ws.put("a.txt", "same\r\n");
        ws.read("a.txt").await;
        let result = write(&ws, "a.txt", "same\n").await.unwrap();
        assert_eq!(
            result.joined_text(),
            "a.txt already has this content, so nothing was written."
        );
        assert_eq!(result.structured.unwrap()["changed"], json!(false));
        assert_eq!(result.rendering, None);
    }

    #[tokio::test]
    async fn directories_and_outside_paths_are_refused() {
        let ws = Workspace::new();
        std::fs::create_dir_all(ws.path("dir")).unwrap();
        let error = write(&ws, "dir", "x").await.unwrap_err();
        assert_eq!(error.to_string(), "dir is a directory, not a file.");

        let error = write(&ws, "../escape.txt", "x").await.unwrap_err();
        assert!(
            matches!(error, ToolError::PermissionDenied { .. }),
            "{error}"
        );
        assert!(error.to_string().ends_with("is outside the workspace."));

        ws.put("file.txt", "x");
        let error = write(&ws, "file.txt/child.txt", "x").await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "Could not read file.txt/child.txt: part of the path is a file, not a directory."
        );

        let error = write(&ws, "", "x").await.unwrap_err();
        assert!(
            matches!(error, ToolError::InvalidArguments { .. }),
            "{error}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_link_out_of_the_workspace_is_refused_by_its_display_path() {
        let ws = Workspace::new();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().canonicalize().unwrap().join("x.txt");
        std::os::unix::fs::symlink(&target, ws.path("out.txt")).unwrap();
        let error = write(&ws, "out.txt", "x").await.unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "Permission denied: out.txt leads to {}, outside the workspace.",
                target.display()
            )
        );
        assert!(!target.exists());
    }

    #[test]
    fn an_environment_error_names_the_file_by_its_display_path() {
        let ws = Workspace::new();
        let env = environment(&ws.ctx).unwrap();
        let path = env.roots().primary().join("src").join("a.txt");
        let source = std::io::Error::other("the disk is full");
        let error = EnvError::from_io("write", &path, source);
        assert_eq!(
            env_error(env.roots(), "write", "src/a.txt", error).to_string(),
            "Could not write src/a.txt: write `src/a.txt` failed: the disk is full."
        );
    }

    #[tokio::test]
    async fn agent_ignored_paths_are_neither_created_nor_replaced() {
        let ws = Workspace::new();
        ws.put_ignore_files().await;
        let mut refused = vec![
            "secrets/key.txt",
            "secrets/new.txt",
            "src/../secrets/new.txt",
        ];
        #[cfg(unix)]
        {
            // A link to an excluded file, a path through a link to an
            // excluded directory, a dangling link into one, and a chain of
            // links through one that leads back out.
            std::os::unix::fs::symlink("secrets/ghost.txt", ws.path("ghost")).unwrap();
            refused.extend(["alias", "door/key.txt", "door/new.txt", "ghost", "chain"]);
        }
        for path in refused {
            let error = write(&ws, path, "leaked\n").await.unwrap_err();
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
        assert_eq!(ws.get("secrets/key.txt"), b"hunter2\n");
        assert_eq!(ws.get("debug.log"), b"started\n");
        for created in ["secrets/new.txt", "secrets/ghost.txt"] {
            assert!(!ws.path(created).exists(), "{created}");
        }

        // A `.gitignore` rule does not stop a write.
        write(&ws, "debug.log", "replaced\n").await.unwrap();
        assert_eq!(ws.get("debug.log"), b"replaced\n");
        write(&ws, "other.log", "new\n").await.unwrap();
        assert_eq!(ws.get("other.log"), b"new\n");

        // Nor does a chain of links through allowed paths only.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("other.log", ws.path("log-link")).unwrap();
            std::os::unix::fs::symlink("log-link", ws.path("log-chain")).unwrap();
            ws.read("log-chain").await;
            write(&ws, "log-chain", "linked\n").await.unwrap();
            assert_eq!(ws.get("other.log"), b"linked\n");
        }
    }

    #[test]
    fn the_description_names_the_agent_ignore_file() {
        let files = Arc::new(FileStateTracker::new());
        let description = WriteTool::new(Arc::clone(&files)).description().to_owned();
        assert!(description.starts_with(WRITE_DESCRIPTION));
        assert!(description.ends_with(
            "\n- Paths that a .veronaignore file excludes cannot be created or replaced, \
             whatever the permission rules or approvals say. Do not reach them another way, \
             such as with a shell command; ask the user to change .veronaignore if you need one."
        ));
        let off = WriteTool::new(files).with_visibility(PathVisibility::everything());
        assert_eq!(off.description(), WRITE_DESCRIPTION);
    }

    #[tokio::test]
    async fn absolute_paths_inside_the_workspace_work() {
        let ws = Workspace::new();
        let absolute = ws.root().join("abs.txt");
        let result = write(&ws, absolute.to_str().unwrap(), "x\n").await.unwrap();
        assert_eq!(result.joined_text(), "Created abs.txt (1 line).");
    }

    #[tokio::test]
    async fn bad_arguments_are_reported() {
        let ws = Workspace::new();
        let error = tool(&ws)
            .call(&ws.ctx, json!({"path": "a.txt"}))
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Invalid arguments: missing field `content`"
        );
    }

    #[tokio::test]
    async fn a_cancelled_call_writes_nothing() {
        let ws = Workspace::new();
        let token = CancellationToken::new();
        let ctx = ws.ctx.clone().with_cancellation(token.clone());
        token.cancel();
        let error = tool(&ws)
            .call(&ctx, json!({"path": "a.txt", "content": "x"}))
            .await
            .unwrap_err();
        assert_eq!(error, ToolError::Cancelled);
        assert!(!ws.path("a.txt").exists());
    }

    #[tokio::test]
    async fn a_missing_environment_is_reported() {
        let ws = Workspace::new();
        let error = tool(&ws)
            .call(
                &ToolContext::new(test_operation_id(1)),
                json!({"path": "a.txt", "content": "x"}),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, ToolError::Failed { .. }), "{error}");
    }

    #[test]
    fn definition_describes_the_tool() {
        let tool = WriteTool::new(Arc::new(FileStateTracker::new()));
        let definition = tool.definition();
        assert_eq!(definition.name.as_str(), "write");
        assert_eq!(
            definition.input_schema["required"],
            json!(["path", "content"])
        );
        assert!(definition.output_schema.is_some());
        let meta = definition.meta;
        assert!(!meta.read_only && meta.is_destructive());
        assert!(meta.idempotent && !meta.open_world);
        assert_eq!(meta.concurrency, ConcurrencyClass::Write);
    }

    #[test]
    fn lines_are_counted_like_an_editor_does() {
        assert_eq!(count_lines(""), 0);
        assert_eq!(count_lines("a"), 1);
        assert_eq!(count_lines("a\n"), 1);
        assert_eq!(count_lines("a\nb"), 2);
        assert_eq!(count_lines("\n\n"), 2);
    }

    #[test]
    fn diff_of_identical_texts_is_empty() {
        assert_eq!(unified_diff("a", Some("x\n"), "x\n"), "");
    }
}
