//! Word a refused tool call by what refused it (#912).
//!
//! The scheduler refuses a call before it runs for one of two kinds of
//! reason. A permission decision reads `Permission denied for <tool>:
//! <reason>`, as a tool's own [`ToolError::PermissionDenied`] result does.
//! Any other refusal reads `<tool> was not run: <reason>`, so the model does
//! not ask again or change mode for a call that no permission would let run.
//! The authorization and the result record keep the reason alone.
//!
//! [`ToolError::PermissionDenied`]: verona_tools::result::ToolError::PermissionDenied

use verona_exec::env::EnvError;
use verona_permissions::paths::PathViolation;
use verona_types::error::ErrorChain;

/// Why the scheduler refused a tool call, and which kind of reason it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Refusal {
    /// A permission decision: a permission rule, the permission mode, an
    /// approval that was denied or no longer holds, the session controls,
    /// the path policy, or the filter for what the model may see.
    Permission(String),
    /// Any other reason, which no permission changes: an unknown,
    /// unavailable or unloaded tool, arguments that do not match the
    /// schema, a hook's refusal, or the order of the calls in a response.
    Other(String),
}

impl Refusal {
    /// A refusal by a permission decision.
    pub(super) fn permission(reason: impl Into<String>) -> Self {
        Self::Permission(reason.into())
    }

    /// A refusal for a reason other than a permission decision.
    pub(super) fn other(reason: impl Into<String>) -> Self {
        Self::Other(reason.into())
    }

    /// The reason alone, as the authorization and the result record it.
    pub(super) fn reason(&self) -> &str {
        match self {
            Self::Permission(reason) | Self::Other(reason) => reason,
        }
    }

    /// The tool result the model reads for a refused call to `tool`.
    pub(super) fn message(&self, tool: &str) -> String {
        match self {
            Self::Permission(reason) => format!("Permission denied for {tool}: {reason}"),
            Self::Other(reason) => format!("{tool} was not run: {reason}"),
        }
    }

    /// A path the path policy refused. A path outside every root, in a
    /// read-only root or matching a protected pattern is a permission
    /// decision. A path that cannot be resolved is not.
    pub(super) fn path(violation: &PathViolation) -> Self {
        let reason = ErrorChain::new(violation).to_string();
        match violation {
            PathViolation::OutsideWorkspace { .. }
            | PathViolation::ReadOnlyRoot { .. }
            | PathViolation::Protected { .. } => Self::Permission(reason),
            PathViolation::ParentOfMissing { .. }
            | PathViolation::SymlinkLoop { .. }
            | PathViolation::Unresolvable { .. } => Self::Other(reason),
        }
    }

    /// A path the execution environment could not resolve or reach. A path
    /// outside its roots, as written or through a symbolic link, or one the
    /// backend refuses, is a permission decision. Resolving a path is lexical
    /// and does not follow links, so in practice the path policy
    /// ([`Refusal::path`]) refuses a link that leads outside before any file
    /// operation reaches it.
    pub(super) fn environment(error: &EnvError) -> Self {
        let reason = ErrorChain::new(error).to_string();
        match error {
            EnvError::OutsideRoots { .. }
            | EnvError::EscapesRoots { .. }
            | EnvError::PermissionDenied { .. } => Self::Permission(reason),
            EnvError::InvalidPath { .. }
            | EnvError::NotFound { .. }
            | EnvError::IsADirectory { .. }
            | EnvError::NotADirectory { .. }
            | EnvError::Unsupported { .. }
            | EnvError::Io { .. }
            | EnvError::Backend(_)
            | EnvError::Process(_) => Self::Other(reason),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use verona_permissions::paths::Access;

    use super::*;

    #[test]
    fn each_kind_names_the_tool_and_keeps_the_reason() {
        let denied = Refusal::permission("approval denied");
        assert_eq!(denied.reason(), "approval denied");
        assert_eq!(
            denied.message("shell"),
            "Permission denied for shell: approval denied"
        );
        let refused = Refusal::other("unknown tool frobnicate");
        assert_eq!(refused.reason(), "unknown tool frobnicate");
        assert_eq!(
            refused.message("frobnicate"),
            "frobnicate was not run: unknown tool frobnicate"
        );
    }

    #[test]
    fn path_policy_decisions_are_permission_and_resolution_failures_are_not() {
        let path = PathBuf::from("/w/.git/config");
        let protected = PathViolation::Protected {
            path: path.clone(),
            access: Access::Write,
            pattern: ".git/**".into(),
        };
        assert!(matches!(
            Refusal::path(&protected),
            Refusal::Permission(reason) if reason == protected.to_string()
        ));
        assert!(matches!(
            Refusal::path(&PathViolation::OutsideWorkspace { path: path.clone() }),
            Refusal::Permission(_)
        ));
        assert!(matches!(
            Refusal::path(&PathViolation::SymlinkLoop { path: path.clone() }),
            Refusal::Other(_)
        ));
        assert!(matches!(
            Refusal::environment(&EnvError::OutsideRoots { path: path.clone() }),
            Refusal::Permission(_)
        ));
        let escapes = EnvError::EscapesRoots {
            path: path.clone(),
            target: PathBuf::from("/elsewhere/config"),
        };
        assert!(matches!(
            Refusal::environment(&escapes),
            Refusal::Permission(reason) if reason == escapes.to_string()
        ));
        assert!(matches!(
            Refusal::environment(&EnvError::InvalidPath {
                path,
                reason: "the path is empty".into(),
            }),
            Refusal::Other(_)
        ));
    }
}
