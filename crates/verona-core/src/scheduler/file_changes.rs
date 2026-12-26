//! Observe successful local file calls and journal external change notices (#174).

use super::reads::UnaskedReads;
use super::{AgentLoop, LoopError, Path, ScheduleError, SharedEnvironment, ToolCallBlock};
use verona_permissions::provenance::Observations;
use verona_prompt::notices::Notice;
use verona_tools::registry::{RegisteredTool, ToolOrigin};
use verona_tools_fs::watch::FileWatch;
use verona_types::BuiltinTool;

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(super) enum Watch {
    Read,
    Write,
    Patch,
}

pub(super) fn watch(tool: Option<&RegisteredTool>) -> Option<Watch> {
    let tool = tool.filter(|t| t.origin() == &ToolOrigin::Builtin)?;
    match BuiltinTool::from_name(tool.name())? {
        BuiltinTool::Read | BuiltinTool::ViewImage => Some(Watch::Read),
        BuiltinTool::Write | BuiltinTool::Edit | BuiltinTool::MultiEdit => Some(Watch::Write),
        BuiltinTool::ApplyPatch => Some(Watch::Patch),
        _ => None,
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
        let Some(action) = watch(self.setup.tools.get(&call.name)) else {
            return;
        };
        let Some(env) = self
            .setup
            .environment
            .as_ref()
            .and_then(|e| e.downcast_ref::<SharedEnvironment>())
            .filter(|e| e.has_host_files())
        else {
            return;
        };
        if action == Watch::Patch {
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
        let read = action == Watch::Read;
        if !read && self.file_watch.is_none() {
            return;
        }
        let Some(path) = call.arguments["path"]
            .as_str()
            .and_then(|p| env.resolve(Path::new(p)).ok())
        else {
            return;
        };
        self.file_watch
            .get_or_insert_with(|| FileWatch::new(std::sync::Arc::clone(tracker)))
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
        let rules = self.tool_rules()?;
        let home = self.scheduler.home.as_deref();
        let reads = UnaskedReads::new(&rules, home, paths, None, Observations::Absent)
            .map_err(ScheduleError::from)?;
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
