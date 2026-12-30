//! Shared path components for project and user layouts (#1044).
//!
//! # Rules
//!
//! Callers choose the roots, search order, case comparison and file checks.

/// A checkout's Git directory or a linked worktree's Git file.
pub const GIT_MARKER: &str = ".git";

/// The Claude directory under a project or a user's home.
pub const CLAUDE_DIR: &str = ".claude";

/// The MCP manifest at the project root.
pub const PROJECT_MCP_MANIFEST: &str = ".mcp.json";
