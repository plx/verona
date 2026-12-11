//! Observe successful local file calls and journal external change notices (#174).

use super::{
    AgentLoop, Effect, LoopError, Matcher, Path, ScheduleError, SharedEnvironment, ToolCallBlock,
    ToolInfo, check_argument_path,
};
use verona_exec::env::EnvironmentKind;
use verona_prompt::notices::{FileChange, Notice};
use verona_tools::registry::ToolOrigin;
use verona_tools_fs::watch::{FileChange as Observed, FileWatch};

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
            .filter(|e| e.kind() == EnvironmentKind::Local)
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
        let matcher = Matcher::new(&self.tool_rules()?, self.rule_path_bases(Some(&paths)))
            .map_err(ScheduleError::from)?;
        let read = ToolInfo::new("read").read_only().path_arg("path");
        let mode = self.permission_mode()?;
        let allowed = |path: &Path| {
            let rel = path.strip_prefix(env.roots().primary()).unwrap_or(path);
            let original = serde_json::json!({"path":rel});
            let absolute = serde_json::json!({"path":path});
            let mut canonical = absolute.clone();
            check_argument_path(&read, &mut canonical, &paths, Some(env)).ok()?;
            if [&original, &absolute, &canonical]
                .iter()
                .all(|args| matcher.decide(&read, args, mode).effect == Effect::Allow)
            {
                canonical["path"].as_str().map(std::path::PathBuf::from)
            } else {
                None
            }
        };
        let changes = self
            .file_watch
            .as_mut()
            .expect("active watcher")
            .changes(env.as_ref(), allowed)
            .await;
        for (path, change) in changes {
            let notice = Notice::FileChanged {
                path: path
                    .strip_prefix(env.roots().primary())
                    .unwrap_or(&path)
                    .display()
                    .to_string(),
                change: match change {
                    Observed::Modified => FileChange::Modified,
                    Observed::Removed => FileChange::Removed,
                    Observed::Created => FileChange::Created,
                },
            };
            let input =
                crate::inputs::Incoming::notice(notice).map_err(ScheduleError::FileNotice)?;
            self.session.queue_input(&input)?;
        }
        Ok(())
    }
}
