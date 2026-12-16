//! Post-edit diagnostics delivery and the session-scoped explicit report tool (#212).

use async_trait::async_trait;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};
use verona_lsp::{
    diagnostics::{Baseline, EditDiagnostics, Mode, Report},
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
        tokio::time::timeout(self.timeout, async {
            self.monitor.lock().await.before(path).await
        })
        .await
        .ok()
        .flatten()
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
            Some(baseline) => tokio::time::timeout(self.timeout, async {
                self.monitor.lock().await.after(baseline).await
            })
            .await
            .ok()
            .flatten(),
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
mod tests {
    use super::*;
    use std::{num::NonZeroUsize, time::Duration};
    use verona_lsp::diagnostics::Settings;
    use verona_model::id::{IdGen, SequentialIdGen};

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
