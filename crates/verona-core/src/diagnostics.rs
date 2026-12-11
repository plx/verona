//! Post-edit diagnostics delivery and the session-scoped explicit report tool (#212).

use async_trait::async_trait;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use verona_lsp::{
    diagnostics::{Baseline, EditDiagnostics, Mode, Report},
    manager::Error,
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
    reports: Mutex<BTreeMap<(SessionId, PathBuf), Report>>,
}

impl DiagnosticFeedback {
    /// Enable the host's configured diagnostic mode for a local working tree.
    /// With the default disabled mode no server is launched.
    ///
    /// # Errors
    /// Reports an unavailable workspace directory.
    pub fn configured(registry: Registry, cwd: &Path) -> Result<Option<Arc<Self>>, Error> {
        let mode = registry.diagnostics.mode;
        if mode == Mode::Off {
            return Ok(None);
        }
        let root = cwd.canonicalize()?;
        let monitor = EditDiagnostics::new(registry, [root.clone()])?;
        Ok(Some(Arc::new(Self {
            mode,
            root,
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
        let path = candidate.canonicalize().ok().or_else(|| {
            Some(
                candidate
                    .parent()?
                    .canonicalize()
                    .ok()?
                    .join(candidate.file_name()?),
            )
        })?;
        path.starts_with(&self.root).then_some(path)
    }

    pub(crate) async fn before(&self, path: PathBuf) -> Option<Baseline> {
        self.monitor.lock().await.before(path).await
    }

    pub(crate) async fn finished(
        &self,
        session: SessionId,
        path: PathBuf,
        baseline: Option<Baseline>,
    ) -> Option<Report> {
        let report = match baseline {
            Some(baseline) => self.monitor.lock().await.after(baseline).await,
            None => None,
        };
        if self.on_request() {
            let mut reports = self.reports.lock().expect("diagnostic reports lock");
            let key = (session, path);
            reports.remove(&key);
            if let Some(report) = report {
                reports.insert(key, report);
            }
            return None;
        }
        report.filter(|r| !r.messages.is_empty())
    }

    pub(crate) fn access(self: &Arc<Self>, session: SessionId) -> EnvironmentHandle {
        EnvironmentHandle::new(ScopedReports {
            feedback: self.clone(),
            session,
        })
    }
}

#[derive(Debug)]
struct ScopedReports {
    feedback: Arc<DiagnosticFeedback>,
    session: SessionId,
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
    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        ctx.check_cancelled()?;
        let access = ctx.environment_as::<ScopedReports>()?;
        let path = access.feedback.path(&args).ok_or_else(|| {
            ToolError::invalid_arguments("expected a path under the working directory")
        })?;
        let reports = access
            .feedback
            .reports
            .lock()
            .expect("diagnostic reports lock");
        let text = reports.get(&(access.session, path)).map_or_else(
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
