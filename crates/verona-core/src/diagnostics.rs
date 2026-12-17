//! Post-edit diagnostics delivery and the session-scoped explicit report tool (#212).

use async_trait::async_trait;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};
use verona_lsp::{
    diagnostics::{Baseline, CollectionError, EditDiagnostics, Mode, Report},
    manager::ManagerError,
    registry::Registry,
};
use verona_model::id::SessionId;
use verona_tools::{
    context::{EnvironmentHandle, ToolContext},
    meta::ToolMeta,
    result::{ToolError, ToolResult},
    tool::Tool,
};

/// Name of the tool which delivers the most recent edit report for one file.
pub const TOOL: &str = "lsp_diagnostics";

/// Workspace-local LSP processes, with on-request reports isolated by session.
#[derive(Debug)]
pub struct DiagnosticFeedback {
    mode: Mode,
    root: PathBuf,
    monitor: tokio::sync::Mutex<EditDiagnostics>,
    timeout: std::time::Duration,
    reports: Mutex<BTreeMap<(SessionId, PathBuf), Report>>,
}

impl DiagnosticFeedback {
    /// Enable the host's configured diagnostic mode for a local working tree.
    /// With the default disabled mode no server is launched.
    ///
    /// # Errors
    /// Reports an unavailable workspace directory.
    pub fn configured(registry: Registry, cwd: &Path) -> Result<Option<Arc<Self>>, ManagerError> {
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

    pub(crate) async fn before(&self, path: PathBuf) -> Option<Baseline> {
        let collected = tokio::time::timeout(self.timeout, async {
            self.monitor.lock().await.before(path.clone()).await
        })
        .await
        .unwrap_or(Err(CollectionError::Timeout(self.timeout)));
        self.settle(&path, "before", collected)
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
                self.settle(&path, "after", collected)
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
        edit: &'static str,
        collected: Result<Option<T>, CollectionError>,
    ) -> Option<T> {
        collected.unwrap_or_else(|error| {
            let path = path.strip_prefix(&self.root).unwrap_or(path);
            tracing::warn!(
                path = %path.display(),
                edit,
                error = %Chain(&error),
                "could not collect language-server diagnostics"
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

/// An error followed by each of its sources, joined by `": "`. Log fields
/// keep the whole chain this way in both the text and the JSON format.
struct Chain<'a>(&'a dyn std::error::Error);

impl std::fmt::Display for Chain<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)?;
        let mut source = self.0.source();
        while let Some(error) = source {
            write!(f, ": {error}")?;
            source = error.source();
        }
        Ok(())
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
mod tests {
    use super::*;
    use std::{num::NonZeroUsize, sync::PoisonError, time::Duration};
    use verona_lsp::diagnostics::Settings;
    use verona_model::id::{IdGen, SequentialIdGen};
    use verona_telemetry::{LogConfig, init::LogFormat};

    #[derive(Clone, Default)]
    struct Lines(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Lines {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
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
        let feedback = DiagnosticFeedback::configured(registry.with_diagnostics(settings), &root)
            .expect("configured")
            .expect("active");
        let lines = Lines::default();
        let sink = lines.clone();
        let dispatch = LogConfig {
            filter: Some("verona_core::diagnostics=warn".into()),
            stderr: Some(LogFormat::Json),
            ..LogConfig::default()
        }
        .build_with_writer(move || sink.clone(), None)
        .expect("log dispatcher");
        let _logging = tracing::dispatcher::set_default(&dispatch);

        std::fs::create_dir(root.join("src")).expect("source directory");
        let existing = root.join("src/main.diag");
        std::fs::write(&existing, "unique_file_body\n").expect("existing file");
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

        let text = String::from_utf8(lines.0.lock().expect("log lines").clone()).expect("UTF-8");
        let events: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("JSON log line"))
            .collect();
        assert_eq!(events.len(), 2, "{text}");
        for (event, (file, edit)) in events
            .iter()
            .zip([("main.diag", "before"), ("created.diag", "after")])
        {
            let fields = &event["fields"];
            assert_eq!(event["level"], "WARN");
            assert_eq!(
                fields["message"],
                "could not collect language-server diagnostics"
            );
            assert_eq!(
                fields["path"],
                Path::new("src").join(file).display().to_string()
            );
            assert_eq!(fields["edit"], edit);
            assert_eq!(
                fields["error"],
                format!(
                    "could not synchronize the document with its language server: \
                     language server executable not found: {MISSING}"
                )
            );
        }
        assert!(!text.contains("unique_file_body"), "{text}");
        assert!(!text.contains(&*root.to_string_lossy()), "{text}");
    }

    #[tokio::test]
    async fn locking_is_bounded_and_a_cancelled_collection_cannot_restore_old_findings() {
        let definitions = serde_json::from_value(
            json!({"test":{"command":"unused","languages":{"fixture":["diag"]}}}),
        )
        .expect("server definition");
        let registry = Registry::new(definitions)
            .expect("valid registry")
            .with_diagnostics(Settings {
                mode: Mode::OnRequest,
                timeout_ms: NonZeroUsize::new(30).expect("nonzero"),
                ..Settings::default()
            });
        let cwd = std::env::current_dir().expect("workspace");
        let feedback = DiagnosticFeedback::configured(registry, &cwd)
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
    }
}
