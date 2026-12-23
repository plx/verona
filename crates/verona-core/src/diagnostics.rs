//! Post-edit diagnostics delivery and the session-scoped explicit report tool (#212).
//!
//! A file that the model may not see has no report: the scheduler asks the
//! filter that the file tools share ([`PathVisibility`], #869) before it reads
//! the file, and before it shows a report collected earlier.

use async_trait::async_trait;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};
use verona_exec::env::Roots;
use verona_log::{
    Loggable, RenderResult, Visible,
    policy::{Public, Rules},
};
use verona_lsp::{
    client::ClientError,
    diagnostics::{Baseline, CollectionError, EditDiagnostics, Mode, Report},
    manager::ManagerError,
    registry::{Registry, RegistryError},
};
use verona_model::id::SessionId;
use verona_permissions::paths::CheckedPath;
use verona_tools::{
    context::{EnvironmentHandle, ToolContext},
    meta::ToolMeta,
    result::{ToolError, ToolResult},
    tool::Tool,
};
use verona_tools_fs::visibility::PathVisibility;

/// Name of the tool which delivers the most recent edit report for one file.
pub const TOOL: &str = "lsp_diagnostics";

#[derive(Clone, Copy)]
enum EditPhase {
    Before,
    After,
}

impl Loggable for EditPhase {
    type Policy = Rules<Public>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        out.text(match self {
            Self::Before => "before",
            Self::After => "after",
        })
    }
}

// Keep the actionable cause even under strict privacy. Paths, commands and
// arbitrary server replies in the source chain never enter the event.
struct DiagnosticFailure<'a>(&'a CollectionError);

impl Loggable for DiagnosticFailure<'_> {
    type Policy = Rules<Public>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        use CollectionError::{Client, Metadata, Read, Synchronize, Timeout, Wait};
        out.text(match self.0 {
            Metadata(_) => "file_metadata",
            Read(_) => "file_read",
            Synchronize(ManagerError::Registry(RegistryError::Missing(_)))
            | Client(ManagerError::Registry(RegistryError::Missing(_))) => {
                "server_executable_missing"
            }
            Timeout(_)
            | Wait(ClientError::Timeout(_))
            | Synchronize(ManagerError::Client(ClientError::Timeout(_)))
            | Client(ManagerError::Client(ClientError::Timeout(_))) => "timeout",
            Synchronize(ManagerError::Client(ClientError::Closed(Some(reason))))
            | Client(ManagerError::Client(ClientError::Closed(Some(reason))))
            | Wait(ClientError::Closed(Some(reason)))
                if reason.broke_protocol() =>
            {
                "server_protocol_error"
            }
            Synchronize(_) => "synchronization",
            Client(_) => "server_unavailable",
            Wait(_) => "diagnostics_unsettled",
        })
    }
}

/// Workspace-local LSP processes, with on-request reports isolated by session.
#[derive(Debug)]
pub struct DiagnosticFeedback {
    mode: Mode,
    root: PathBuf,
    visibility: PathVisibility,
    monitor: tokio::sync::Mutex<EditDiagnostics>,
    timeout: std::time::Duration,
    reports: Mutex<BTreeMap<(SessionId, PathBuf), Report>>,
}

impl DiagnosticFeedback {
    /// Enable the registry's diagnostic mode for a local working tree.
    /// With the default disabled mode no server is launched. `visibility` is
    /// the filter that every tool of the session shares.
    ///
    /// # Errors
    /// Reports an unavailable workspace directory.
    pub fn configured(
        registry: Registry,
        cwd: &Path,
        visibility: PathVisibility,
    ) -> Result<Option<Arc<Self>>, ManagerError> {
        let mode = registry.diagnostics().mode;
        if mode == Mode::Off {
            return Ok(None);
        }
        let root = cwd.canonicalize()?;
        let timeout = registry.diagnostics().deadline();
        let monitor = EditDiagnostics::new(registry, [root.clone()])?;
        Ok(Some(Arc::new(Self {
            mode,
            root,
            visibility,
            timeout,
            monitor: tokio::sync::Mutex::new(monitor),
            reports: Mutex::default(),
        })))
    }

    /// Whether to offer the read-only diagnostics tool to the model.
    #[must_use]
    pub fn on_request(&self) -> bool {
        self.mode == Mode::OnRequest
    }

    pub(crate) fn path(&self, args: &Value) -> Option<PathBuf> {
        let candidate = self.root.join(args.get("path")?.as_str()?);
        let (path, _) = verona_permissions::paths::resolve(&candidate).ok()?;
        path.starts_with(&self.root).then_some(path)
    }

    /// Whether the model may see the file at `checked`, under every name it
    /// has on the way.
    pub(crate) async fn shows(&self, roots: &Roots, checked: CheckedPath) -> bool {
        let (visibility, roots) = (self.visibility.clone(), roots.clone());
        // The filter reads ignore files.
        tokio::task::spawn_blocking(move || {
            let route = checked.route().iter().map(PathBuf::as_path);
            let hidden = visibility.exclusion_of(&roots, route.chain([checked.canonical()]));
            hidden.is_none()
        })
        .await
        // The check itself failed, which only a panic does, so do not read
        // the file.
        .unwrap_or(false)
    }

    pub(crate) async fn before(&self, path: PathBuf) -> Option<Baseline> {
        let collected = tokio::time::timeout(self.timeout, async {
            self.monitor.lock().await.before(path.clone()).await
        })
        .await
        .unwrap_or(Err(CollectionError::Timeout(self.timeout)));
        self.settle(&path, EditPhase::Before, collected)
    }

    pub(crate) fn invalidate(&self, session: SessionId, path: &Path) {
        if self.on_request() {
            self.reports
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&(session, path.to_owned()));
        }
    }

    pub(crate) async fn finished(
        &self,
        session: SessionId,
        path: PathBuf,
        baseline: Option<Baseline>,
    ) -> Option<Report> {
        let report = match baseline {
            Some(baseline) => {
                let collected = tokio::time::timeout(self.timeout, async {
                    self.monitor.lock().await.after(baseline).await
                })
                .await
                .unwrap_or(Err(CollectionError::Timeout(self.timeout)));
                self.settle(&path, EditPhase::After, collected)
            }
            None => None,
        };
        if self.on_request() {
            let mut reports = self.reports.lock().unwrap_or_else(PoisonError::into_inner);
            let key = (session, path);
            if let Some(report) = report {
                reports.insert(key, report);
            }
            return None;
        }
        report.filter(|r| !r.messages.is_empty())
    }

    /// Log a failed collection and continue as if no report were expected,
    /// so the model sees the same result as for a file no server handles.
    /// The model cannot repair the host's language server. The host can
    /// install it, fix its definition or raise `lsp.diagnostics.timeout_ms`.
    /// A working server does not fail, so failures are logged at `warn`,
    /// which the default log level shows.
    fn settle<T>(
        &self,
        path: &Path,
        edit: EditPhase,
        collected: Result<Option<T>, CollectionError>,
    ) -> Option<T> {
        collected.unwrap_or_else(|error| {
            let path = path.strip_prefix(&self.root).unwrap_or(path);
            verona_log::warn!("could not collect language-server diagnostics";
                path, edit, failure = DiagnosticFailure(&error)
            );
            None
        })
    }

    pub(crate) fn access(self: &Arc<Self>, session: SessionId, path: PathBuf) -> EnvironmentHandle {
        EnvironmentHandle::new(ScopedReports {
            feedback: self.clone(),
            session,
            path,
        })
    }
}

#[derive(Debug)]
struct ScopedReports {
    feedback: Arc<DiagnosticFeedback>,
    session: SessionId,
    path: PathBuf,
}

/// Read-only access to the last settled edit report for an authorized path.
#[derive(Debug)]
pub struct DiagnosticsTool;

#[async_trait]
impl Tool for DiagnosticsTool {
    fn name(&self) -> &'static str {
        TOOL
    }
    fn description(&self) -> &'static str {
        "Read the new language-server diagnostics from the last edit to a file in this session."
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"],"additionalProperties":false})
    }
    fn meta(&self) -> ToolMeta {
        ToolMeta::read_only()
    }
    async fn call(&self, ctx: &ToolContext, _: Value) -> Result<ToolResult, ToolError> {
        ctx.check_cancelled()?;
        let access = ctx.environment_as::<ScopedReports>()?;
        let reports = access
            .feedback
            .reports
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let text = reports
            .get(&(access.session, access.path.clone()))
            .map_or_else(
                || "No settled edit report for this file in this session.".into(),
                |r| {
                    if r.messages.is_empty() {
                        "No new diagnostics from the last edit.".into()
                    } else {
                        r.text()
                    }
                },
            );
        Ok(ToolResult::text(text))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::time::Duration;
    use verona_lsp::{client::CloseReason, diagnostics::Settings};
    use verona_model::id::{IdGen, SequentialIdGen};
    use verona_telemetry::{LogConfig, init::FileSink};
    use verona_types::{Millis, error::ErrorChain};

    /// Every event of this crate, whatever its target.
    pub(crate) const ALL_EVENTS: &str = "verona_core=debug";

    // Keep the scoped dispatcher on this thread through the last observation.
    // Neither sink has a scrubber that could conceal an unsafe field.
    pub(crate) fn observe(
        filter: &str,
        target: &'static str,
        level: &'static str,
    ) -> impl FnOnce(&[Value], &[&str]) {
        let dir = tempfile::tempdir().expect("log directory");
        let path = dir.path().join("events.jsonl");
        let messages = dir.path().join("messages.log");
        let sink = std::fs::File::create(&messages).expect("log sink");
        let dispatch = LogConfig {
            filter: Some(filter.into()),
            file: Some(FileSink::json(&path)),
            ..LogConfig::default()
        }
        .build_with_writer(sink, None)
        .expect("log dispatcher");
        let logging = tracing::dispatcher::set_default(&dispatch);
        move |expected, forbidden| {
            drop(logging);
            let human = std::fs::read_to_string(messages).expect("human logs");
            let json = std::fs::read_to_string(path).expect("JSON logs");
            drop(dir);
            for text in [&human, &json] {
                assert_eq!(text.lines().count(), expected.len(), "{text}");
                for value in forbidden {
                    assert!(!text.contains(*value), "{text}");
                }
            }
            for ((line, row), fields) in human.lines().zip(json.lines()).zip(expected) {
                let event: Value = serde_json::from_str(row).expect("JSON event");
                assert_eq!(event["target"], target);
                assert_eq!(event["level"], level);
                assert_eq!(&event["fields"], fields);
                assert!(line.contains(level) && line.contains(target), "{line}");
                for (name, value) in fields.as_object().unwrap() {
                    assert!(
                        name == "message" || line.contains(&format!("{name}=")),
                        "{line}"
                    );
                    assert!(line.contains(value.as_str().unwrap()), "{line}");
                }
            }
        }
    }

    fn warning(edit: &str, failure: &str) -> Value {
        json!({
            "message": "could not collect language-server diagnostics",
            "path": verona_types::secret::REDACTED,
            "edit": edit,
            "failure": failure,
        })
    }

    #[tokio::test]
    async fn a_failed_collection_is_logged_once_with_its_cause_and_no_file_contents() {
        const MISSING: &str = "verona-test-missing-language-server";
        let dir = tempfile::tempdir().expect("workspace");
        let root = dir.path().canonicalize().expect("resolve workspace");
        let definitions = serde_json::from_value(
            json!({"test":{"command":MISSING,"languages":{"fixture":["diag"]}}}),
        )
        .expect("server definition");
        let registry = Registry::new(definitions).expect("valid registry");
        let settings = Settings {
            mode: Mode::Auto,
            ..registry.diagnostics()
        };
        let feedback = DiagnosticFeedback::configured(
            registry.with_diagnostics(settings),
            &root,
            PathVisibility::default(),
        )
        .expect("configured")
        .expect("active");
        std::fs::create_dir(root.join("src")).expect("source directory");
        let existing = root.join("src/main.diag");
        std::fs::write(&existing, "unique_file_body\n").expect("existing file");
        // The ordinary LSP error still carries the executable and source.
        let error = feedback
            .monitor
            .lock()
            .await
            .before(existing.clone())
            .await
            .unwrap_err();
        assert_eq!(
            ErrorChain::new(&error).to_string(),
            format!(
                "could not synchronize the document with its language server: \
                     language server executable not found: {MISSING}"
            ),
        );
        let check = observe(ALL_EVENTS, "verona_core::diagnostics", "WARN");
        assert!(feedback.before(existing).await.is_none());
        let created = root.join("src/created.diag");
        let baseline = feedback.before(created.clone()).await;
        assert!(
            baseline.is_some(),
            "a new file starts with an empty baseline"
        );
        std::fs::write(&created, "unique_file_body\n").expect("created file");
        let session = SequentialIdGen::new().next_id();
        assert!(
            feedback
                .finished(session, created, baseline)
                .await
                .is_none()
        );

        check(
            &[
                warning("before", "server_executable_missing"),
                warning("after", "server_executable_missing"),
            ],
            &[
                MISSING,
                "unique_file_body",
                "main.diag",
                "created.diag",
                "could not synchronize",
                "language server executable not found",
                &root.to_string_lossy(),
            ],
        );
    }

    #[test]
    fn synchronization_keeps_the_source_but_logs_only_the_failure_kind() {
        let error = CollectionError::Synchronize(ManagerError::Client(ClientError::Protocol(
            "private protocol detail",
        )));
        let chain = ErrorChain::new(&error).to_string();
        assert!(chain.contains("could not synchronize"));
        assert!(chain.contains("private protocol detail"));
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::new(BTreeMap::new())
            .unwrap()
            .with_diagnostics(Settings {
                mode: Mode::Auto,
                ..Settings::default()
            });
        let feedback =
            DiagnosticFeedback::configured(registry, dir.path(), PathVisibility::default())
                .unwrap()
                .unwrap();
        let check = observe(ALL_EVENTS, "verona_core::diagnostics", "WARN");
        assert!(
            feedback
                .settle::<Report>(
                    &dir.path().join("private.diag"),
                    EditPhase::After,
                    Err(error)
                )
                .is_none()
        );
        check(
            &[warning("after", "synchronization")],
            &[
                "private protocol detail",
                "private.diag",
                "could not synchronize",
            ],
        );
    }

    fn auto_feedback(registry: Registry, root: &Path) -> Arc<DiagnosticFeedback> {
        let settings = Settings {
            mode: Mode::Auto,
            ..registry.diagnostics()
        };
        DiagnosticFeedback::configured(
            registry.with_diagnostics(settings),
            root,
            PathVisibility::default(),
        )
        .expect("configured")
        .expect("active")
    }

    #[test]
    fn a_closed_connection_logs_a_protocol_error_apart_from_other_endings() {
        const TEXT: &str = "private server text";
        fn undecodable() -> CloseReason {
            CloseReason::Decode(serde_json::from_value::<u8>(json!(TEXT)).unwrap_err())
        }
        let closed = |reason| ClientError::Closed(Some(Arc::new(reason)));
        let io_error = || std::io::Error::other(TEXT);
        let synchronize = |error| CollectionError::Synchronize(ManagerError::Client(error));
        let client = |error| CollectionError::Client(ManagerError::Client(error));
        let cases = [
            (synchronize(closed(undecodable())), "server_protocol_error"),
            (client(closed(undecodable())), "server_protocol_error"),
            (
                CollectionError::Wait(closed(undecodable())),
                "server_protocol_error",
            ),
            (
                CollectionError::Wait(closed(CloseReason::Protocol(TEXT))),
                "server_protocol_error",
            ),
            (
                synchronize(closed(CloseReason::OutputClosed)),
                "synchronization",
            ),
            (
                client(closed(CloseReason::Read(io_error()))),
                "server_unavailable",
            ),
            (
                CollectionError::Wait(closed(CloseReason::Write(io_error()))),
                "diagnostics_unsettled",
            ),
            (client(ClientError::Closed(None)), "server_unavailable"),
            // These protocol errors did not close the connection.
            (synchronize(ClientError::Protocol(TEXT)), "synchronization"),
            (
                CollectionError::Wait(ClientError::Protocol(TEXT)),
                "diagnostics_unsettled",
            ),
        ];
        let dir = tempfile::tempdir().expect("workspace");
        let registry = Registry::new(BTreeMap::new()).expect("valid registry");
        let feedback = auto_feedback(registry, dir.path());
        let path = dir.path().join("private.diag");
        let check = observe(ALL_EVENTS, "verona_core::diagnostics", "WARN");
        let mut expected = Vec::new();
        for (error, failure) in cases {
            assert!(
                feedback
                    .settle::<Report>(&path, EditPhase::After, Err(error))
                    .is_none()
            );
            expected.push(warning("after", failure));
        }
        check(
            &expected,
            &[TEXT, "private.diag", "disconnected", "could not decode"],
        );
    }

    // `/bin/sh` stands in for a program that is not a language server.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_program_that_prints_ordinary_text_is_logged_as_a_protocol_error() {
        let dir = tempfile::tempdir().expect("workspace");
        let root = dir.path().canonicalize().expect("resolve workspace");
        let definitions = serde_json::from_value(json!({"test":{
            "command":"/bin/sh",
            "args":["-c", "echo private server text; exec sleep 60"],
            "languages":{"fixture":["diag"]},
        }}))
        .expect("server definition");
        let registry = Registry::new(definitions).expect("valid registry");
        let feedback = auto_feedback(registry, &root);
        let path = root.join("private.diag");
        std::fs::write(&path, "unique_file_body\n").expect("source file");
        let check = observe(ALL_EVENTS, "verona_core::diagnostics", "WARN");
        assert!(feedback.before(path).await.is_none());
        check(
            &[warning("before", "server_protocol_error")],
            &[
                "private",
                "/bin/sh",
                "unique_file_body",
                "invalid or oversized",
                &root.to_string_lossy(),
            ],
        );
    }

    // The paused clock stands still while the first collection looks for the
    // file on the blocking pool, so a slow runner cannot use up its 30 ms
    // (#963). With the monitor locked nothing else runs, and the clock jumps
    // to the deadline of each later collection.
    #[tokio::test(start_paused = true)]
    async fn locking_is_bounded_and_a_cancelled_collection_cannot_restore_old_findings() {
        let definitions = serde_json::from_value(
            json!({"test":{"command":"unused","languages":{"fixture":["diag"]}}}),
        )
        .expect("server definition");
        let registry = Registry::new(definitions)
            .expect("valid registry")
            .with_diagnostics(Settings {
                mode: Mode::OnRequest,
                timeout_ms: Millis::new(30).expect("in range"),
                ..Settings::default()
            });
        let cwd = std::env::current_dir().expect("workspace");
        let feedback = DiagnosticFeedback::configured(registry, &cwd, PathVisibility::default())
            .expect("configured")
            .expect("active");
        let path = cwd.join("nonexistent-diagnostics-test/nested/new.diag");
        let baseline = feedback
            .before(path.clone())
            .await
            .expect("new file starts empty");
        let session = SequentialIdGen::new().next_id();
        feedback.reports.lock().expect("reports").insert(
            (session, path.clone()),
            Report {
                path: path.clone(),
                messages: vec!["old edit".into()],
                omitted: 0,
            },
        );
        let check = observe(ALL_EVENTS, "verona_core::diagnostics", "WARN");
        let _busy = feedback.monitor.lock().await;
        let guard = Duration::from_secs(2);
        assert!(
            tokio::time::timeout(guard, feedback.before(path.clone()))
                .await
                .expect("bounded baseline")
                .is_none()
        );
        feedback.invalidate(session, &path);
        let pending = feedback.finished(session, path.clone(), Some(baseline));
        assert!(feedback.reports.lock().expect("reports").is_empty());
        assert!(
            tokio::time::timeout(guard, pending)
                .await
                .expect("bounded post-edit collection")
                .is_none()
        );
        assert!(feedback.reports.lock().expect("reports").is_empty());
        check(
            &[warning("before", "timeout"), warning("after", "timeout")],
            &["new.diag", "exceeded its deadline", "old edit"],
        );
    }
}
