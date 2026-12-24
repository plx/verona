//! Observe successful local file calls and journal external change notices (#174).

use super::{
    Access, AgentLoop, Arc, CheckedPath, Effect, LoopError, Matcher, Path, PathBuf, PathPolicy,
    PermissionMode, Refusal, ScheduleError, SharedEnvironment, ToolCallBlock, ToolInfo,
    decide_paths, require_utf8, stricter,
};
use verona_permissions::provenance::Observations;
use verona_prompt::notices::Notice;
use verona_tools::registry::ToolOrigin;
use verona_tools_fs::watch::FileWatch;

/// What the `read` tool may read without asking anyone, for the harness to
/// read or report on a file by itself.
pub(super) struct UnaskedReads {
    paths: Arc<PathPolicy>,
    matcher: Matcher,
    /// The primary root, which rules on a relative path start from.
    root: PathBuf,
    mode: PermissionMode,
}

impl UnaskedReads {
    pub(super) fn new(
        agent: &AgentLoop,
        env: &SharedEnvironment,
        paths: Arc<PathPolicy>,
        observations: Observations,
    ) -> Result<Self, LoopError> {
        let bases = agent.rule_path_bases(Some(&paths));
        let matcher = Matcher::new(&agent.tool_rules()?, bases).map_err(ScheduleError::from)?;
        Ok(Self {
            paths,
            matcher: matcher.with_observations(observations),
            root: env.roots().primary().to_path_buf(),
            mode: agent.permission_mode()?,
        })
    }

    /// Checks `path`, an absolute path, against the path policy and the rules
    /// for `read`, which must allow it under each of its names.
    pub(super) fn check(&self, path: &Path) -> Result<CheckedPath, Refusal> {
        let read = ToolInfo::new("read").read_only().path_arg("path");
        let checked = self
            .paths
            .check(path, Access::Read)
            .map_err(|error| Refusal::path(&error))?;
        require_utf8("path", &checked)?;
        let arguments = |path: &Path| serde_json::json!({"path": path});
        let decide = |path| self.matcher.decide(&read, &arguments(path), self.mode);
        let given = stricter(
            decide(path.strip_prefix(&self.root).unwrap_or(path)),
            decide(path),
        );
        let canonical = arguments(checked.canonical());
        let decision = decide_paths(
            &self.matcher,
            &read,
            &canonical,
            Some(&checked),
            given,
            self.mode,
        );
        if decision.effect == Effect::Allow {
            Ok(checked)
        } else {
            Err(Refusal::permission(decision.explanation()))
        }
    }
}

impl AgentLoop {
    pub(super) fn observe_local_file(
        &mut self,
        call: &ToolCallBlock,
        result: &verona_tools::result::ToolResult,
    ) {
        let Some(tracker) = self.scheduler.file_tracker.as_ref() else {
            return;
        };
        if self
            .setup
            .tools
            .get(&call.name)
            .is_none_or(|t| t.origin() != &ToolOrigin::Builtin)
        {
            return;
        }
        let Some(env) = self
            .setup
            .environment
            .as_ref()
            .and_then(|e| e.downcast_ref::<SharedEnvironment>())
            .filter(|e| e.has_host_files())
        else {
            return;
        };
        if call.name == "apply_patch" {
            if let Some(watch) = self.file_watch.as_mut()
                && let Some(files) = result
                    .structured
                    .as_ref()
                    .and_then(|v| v["files"].as_array())
            {
                for file in files {
                    if let Some(path) = file["path"]
                        .as_str()
                        .and_then(|p| env.resolve(Path::new(p)).ok())
                    {
                        match file["action"].as_str() {
                            Some("wrote") => watch.observe(&path, false),
                            Some("removed") => watch.observe_removal(&path),
                            _ => (),
                        }
                    }
                }
            }
            return;
        }
        if result.is_error {
            return;
        }
        let read = match call.name.as_str() {
            "read" | "view_image" => true,
            "write" | "edit" | "multi_edit" if self.file_watch.is_some() => false,
            _ => return,
        };
        let Some(path) = call.arguments["path"]
            .as_str()
            .and_then(|p| env.resolve(Path::new(p)).ok())
        else {
            return;
        };
        self.file_watch
            .get_or_insert_with(|| FileWatch::new(tracker.clone()))
            .observe(&path, read);
    }

    pub(crate) async fn queue_file_changes(&mut self) -> Result<(), LoopError> {
        if self.file_watch.as_ref().is_none_or(FileWatch::is_empty) {
            return Ok(());
        }
        let Some(paths) = self.tool_paths().map_err(ScheduleError::from)? else {
            return Ok(());
        };
        let Some(env) = self
            .setup
            .environment
            .as_ref()
            .and_then(|e| e.downcast_ref::<SharedEnvironment>())
        else {
            return Ok(());
        };
        let reads = UnaskedReads::new(self, env, paths, Observations::Absent)?;
        let allowed = |path: &Path| Some(reads.check(path).ok()?.canonical().to_path_buf());
        let Some(watch) = self.file_watch.as_mut() else {
            return Ok(());
        };
        let changes = watch.changes(env.as_ref(), allowed).await;
        for (path, change) in changes {
            let notice = Notice::FileChanged {
                path: env.roots().display(&path),
                change,
            };
            let input =
                crate::inputs::Incoming::notice(notice).map_err(ScheduleError::FileNotice)?;
            self.session.queue_input(&input)?;
        }
        Ok(())
    }
}
