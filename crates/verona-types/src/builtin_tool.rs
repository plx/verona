//! Names of the built-in tools that Verona registers (#765).
//!
//! # Rules
//!
//! Use [`BuiltinTool::name`] at the registry, wire and storage boundaries.
//! A name alone cannot prove registration, origin or permission to act.
//! Qualified extension and MCP names never parse as built-ins.

use std::str::FromStr;

/// One tool shipped by Verona. A session can enable a subset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BuiltinTool {
    /// Apply a contextual patch.
    ApplyPatch,
    /// Retrieve an archived page.
    ArchiveLoad,
    /// Search the session archive.
    ArchiveSearch,
    /// Ask the user a question.
    AskUser,
    /// Dispatch a deferred tool.
    CallTool,
    /// Send a message to a child task.
    ChildSend,
    /// Start a child task.
    ChildSpawn,
    /// Wait for a child task.
    ChildWait,
    /// Make an exact text replacement.
    Edit,
    /// Find paths by pattern.
    Glob,
    /// Search file contents.
    Grep,
    /// List a directory.
    List,
    /// Activate a skill.
    LoadSkill,
    /// Query a language server.
    Lsp,
    /// Retrieve edit diagnostics.
    LspDiagnostics,
    /// Make several exact replacements.
    MultiEdit,
    /// Read a file.
    Read,
    /// Read a page of spilled output.
    ReadSpill,
    /// Run a script.
    RunScript,
    /// Open a scope.
    ScopeEnter,
    /// Record a scoped artifact or capability.
    ScopeExport,
    /// Finish the current attempt.
    ScopeFinish,
    /// Replace a region with its result.
    ScopeFold,
    /// Record a note.
    ScopeNote,
    /// Raise a signal.
    ScopeRaise,
    /// Retry a goal.
    ScopeRetry,
    /// Return to an earlier cut.
    ScopeRewind,
    /// Read or revise the current goal.
    ScopeSucceed,
    /// Look up script functions.
    ScriptTools,
    /// Run a shell command.
    Shell,
    /// Request review of a plan.
    SubmitPlan,
    /// Find and load deferred tools.
    ToolSearch,
    /// Read or update the plan.
    UpdatePlan,
    /// View an image.
    ViewImage,
    /// Fetch a web page.
    WebFetch,
    /// Search the web.
    WebSearch,
    /// Write a file.
    Write,
}

impl BuiltinTool {
    /// All built-ins in name order.
    pub const ALL: [Self; 37] = [
        Self::ApplyPatch,
        Self::ArchiveLoad,
        Self::ArchiveSearch,
        Self::AskUser,
        Self::CallTool,
        Self::ChildSend,
        Self::ChildSpawn,
        Self::ChildWait,
        Self::Edit,
        Self::Glob,
        Self::Grep,
        Self::List,
        Self::LoadSkill,
        Self::Lsp,
        Self::LspDiagnostics,
        Self::MultiEdit,
        Self::Read,
        Self::ReadSpill,
        Self::RunScript,
        Self::ScopeEnter,
        Self::ScopeExport,
        Self::ScopeFinish,
        Self::ScopeFold,
        Self::ScopeNote,
        Self::ScopeRaise,
        Self::ScopeRetry,
        Self::ScopeRewind,
        Self::ScopeSucceed,
        Self::ScriptTools,
        Self::Shell,
        Self::SubmitPlan,
        Self::ToolSearch,
        Self::UpdatePlan,
        Self::ViewImage,
        Self::WebFetch,
        Self::WebSearch,
        Self::Write,
    ];

    /// The exact name used in requests and recorded sessions.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::ApplyPatch => "apply_patch",
            Self::ArchiveLoad => "archive_load",
            Self::ArchiveSearch => "archive_search",
            Self::AskUser => "ask_user",
            Self::CallTool => "call_tool",
            Self::ChildSend => "child_send",
            Self::ChildSpawn => "child_spawn",
            Self::ChildWait => "child_wait",
            Self::Edit => "edit",
            Self::Glob => "glob",
            Self::Grep => "grep",
            Self::List => "list",
            Self::LoadSkill => "load_skill",
            Self::Lsp => "lsp",
            Self::LspDiagnostics => "lsp_diagnostics",
            Self::MultiEdit => "multi_edit",
            Self::Read => "read",
            Self::ReadSpill => "read_spill",
            Self::RunScript => "run_script",
            Self::ScopeEnter => "scope_enter",
            Self::ScopeExport => "scope_export",
            Self::ScopeFinish => "scope_finish",
            Self::ScopeFold => "scope_fold",
            Self::ScopeNote => "scope_note",
            Self::ScopeRaise => "scope_raise",
            Self::ScopeRetry => "scope_retry",
            Self::ScopeRewind => "scope_rewind",
            Self::ScopeSucceed => "scope_succeed",
            Self::ScriptTools => "script_tools",
            Self::Shell => "shell",
            Self::SubmitPlan => "submit_plan",
            Self::ToolSearch => "tool_search",
            Self::UpdatePlan => "update_plan",
            Self::ViewImage => "view_image",
            Self::WebFetch => "web_fetch",
            Self::WebSearch => "web_search",
            Self::Write => "write",
        }
    }

    /// Recognize only an exact, unqualified built-in name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|tool| tool.name() == name)
    }
}

/// A name that does not identify a Verona built-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("unknown built-in tool")]
pub struct UnknownBuiltinTool;

impl FromStr for BuiltinTool {
    type Err = UnknownBuiltinTool;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::from_name(name).ok_or(UnknownBuiltinTool)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_unique_ordered_and_round_trip() {
        let names = BuiltinTool::ALL.map(BuiltinTool::name);
        assert!(names.windows(2).all(|pair| pair[0] < pair[1]));
        // Preserve the spellings already stored in session histories.
        assert_eq!(
            names.join(" "),
            "apply_patch archive_load archive_search ask_user call_tool child_send child_spawn \
             child_wait edit glob grep list load_skill lsp lsp_diagnostics multi_edit read \
             read_spill run_script scope_enter scope_export scope_finish scope_fold scope_note \
             scope_raise scope_retry scope_rewind scope_succeed script_tools shell submit_plan \
             tool_search update_plan view_image web_fetch web_search write"
        );
        for tool in BuiltinTool::ALL {
            assert_eq!(tool.name().parse(), Ok(tool));
        }
    }

    #[test]
    fn names_are_exact_and_unqualified() {
        for name in ["", "Read", "read ", "extension__read", "mcp__server__read"] {
            assert_eq!(name.parse::<BuiltinTool>(), Err(UnknownBuiltinTool));
        }
    }
}
