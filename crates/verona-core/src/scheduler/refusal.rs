//! Word a refused tool call by what refused it (#912).
//!
//! The scheduler refuses a call before it runs for one of two kinds of
//! reason. A permission decision reads `Permission denied for <tool>:
//! <reason>`, as a tool's own [`ToolError::PermissionDenied`] result does.
//! Any other refusal reads `<tool> was not run: <reason>`, so the model does
//! not ask again or change mode for a call that no permission would let run.
//! The authorization and the result record keep the reason alone. For a path
//! they name it in full, and the model reads its display path (#1508).
//!
//! [`ToolError::PermissionDenied`]: verona_tools::result::ToolError::PermissionDenied

use std::path::{Path, PathBuf};

use verona_exec::env::{EnvError, Roots};
use verona_permissions::paths::{Access, PathPolicy, PathViolation};
use verona_types::NormalizedPath;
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
    /// What a reading tool says itself about a path with nothing there. It is
    /// only ever the words of a [`Refusal::Path`], whose record has the reason.
    NothingThere(String),
    /// A path that the path policy or the environment refused. The record names
    /// it in full, with where its links lead, and the model reads other words.
    Path {
        /// The reason to record.
        reason: String,
        /// The refusal as the model reads it.
        model: Box<Refusal>,
        /// See [`Refusal::tells_what_is_there`].
        tells_what_is_there: bool,
    },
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
            Self::Permission(reason)
            | Self::Other(reason)
            | Self::NothingThere(reason)
            | Self::Path { reason, .. } => reason,
        }
    }

    /// The tool result the model reads for a refused call to `tool`.
    pub(super) fn message(&self, tool: &str) -> String {
        match self {
            Self::Permission(reason) => format!("Permission denied for {tool}: {reason}"),
            Self::Other(reason) => format!("{tool} was not run: {reason}"),
            Self::NothingThere(words) => words.clone(),
            Self::Path { model, .. } => model.message(tool),
        }
    }

    /// The refusal of `asked`, which the path policy `paths` refused with
    /// `violation` for `access`. `asked` is as [`Environment::resolve`]
    /// returns it, and `roots` are those of the environment.
    ///
    /// A path outside every root, in a read-only root or matching a protected
    /// pattern is a permission decision. A path that cannot be resolved is not.
    ///
    /// The model reads the display path of what it asked for, and never where
    /// a link on the way leads. The violation can name that, but the model did
    /// not write it. For a protected link, it would also show that the link is
    /// there. So a name that is refused whatever is behind it decides the
    /// words: the first protected one on the way, or the path itself in a
    /// read-only root.
    ///
    /// [`Environment::resolve`]: verona_exec::env::Environment::resolve
    pub(super) fn path(
        violation: PathViolation,
        asked: &Path,
        access: Access,
        paths: &PathPolicy,
        roots: Option<&Roots>,
    ) -> Self {
        use PathViolation as V;
        let reason = ErrorChain::new(&violation).to_string();
        // Without an environment, a relative path starts from the workspace.
        let asked = NormalizedPath::new(paths.workspace().join(asked)).into_path_buf();
        let display = |path: &Path| {
            roots.map_or_else(|| path.display().to_string(), |roots| roots.display(path))
        };
        let shown = display(&asked);
        let path = PathBuf::from(&shown);
        let permission = |violation: &V| Self::Permission(ErrorChain::new(violation).to_string());
        let other = |violation: &V| Self::Other(ErrorChain::new(violation).to_string());
        let violation = paths.refused_by_name(&asked, access).unwrap_or(violation);
        let (model, tells_what_is_there) = match violation {
            V::OutsideWorkspace { path: refused } if refused != asked => (
                Self::Permission(format!(
                    "{shown} follows a symbolic link that leads outside the workspace"
                )),
                true,
            ),
            V::ReadOnlyRoot { path: refused, .. } if refused != asked => (
                Self::Permission(format!(
                    "{shown} follows a symbolic link that leads into a read-only root"
                )),
                true,
            ),
            V::Protected {
                path: refused,
                pattern,
                ..
            } if refused != asked => (
                Self::Permission(format!(
                    "{access} access to {shown} is refused: it follows a symbolic link to a \
                     path that matches protected pattern {pattern:?}"
                )),
                true,
            ),
            V::OutsideWorkspace { .. } => (permission(&V::OutsideWorkspace { path }), false),
            V::ReadOnlyRoot { root, .. } => {
                let root = display(&root).into();
                (permission(&V::ReadOnlyRoot { path, root }), false)
            }
            V::Protected { pattern, .. } => {
                let violation = V::Protected {
                    path,
                    access,
                    pattern,
                };
                (permission(&violation), false)
            }
            V::ParentOfMissing { .. } => (other(&V::ParentOfMissing { path }), true),
            V::Unresolvable { source, .. } => (other(&V::Unresolvable { path, source }), true),
            // The filter has other words for a loop that the model may see.
            // `AgentLoop::hidden_path` keeps them from replacing these.
            V::SymlinkLoop { .. } => (other(&V::SymlinkLoop { path }), true),
        };
        Self::Path {
            reason,
            model: Box::new(model),
            tells_what_is_there,
        }
    }

    /// A path the execution environment, which has `roots`, could not resolve
    /// or reach. A path outside its roots, as written or through a symbolic
    /// link, or one the backend refuses, is a permission decision. Resolving a
    /// path is lexical and does not follow links, so in practice the path
    /// policy ([`Refusal::path`]) refuses a link that leads outside before any
    /// file operation reaches it.
    pub(super) fn environment(error: EnvError, roots: &Roots) -> Self {
        let reason = ErrorChain::new(&error).to_string();
        let is_permission = match &error {
            EnvError::OutsideRoots { .. }
            | EnvError::EscapesRoots { .. }
            | EnvError::PermissionDenied { .. } => true,
            EnvError::InvalidPath { .. }
            | EnvError::NotFound { .. }
            | EnvError::IsADirectory { .. }
            | EnvError::NotADirectory { .. }
            | EnvError::Unsupported { .. }
            | EnvError::Io { .. }
            | EnvError::Backend(_)
            | EnvError::Process(_) => false,
        };
        let shown = error.describe(roots);
        let model = if is_permission {
            Self::Permission(shown)
        } else {
            Self::Other(shown)
        };
        Self::Path {
            reason,
            model: Box::new(model),
            tells_what_is_there: false,
        }
    }

    /// Whether the words for the model depend on what is at the path, such as
    /// where a link leads, and not on its name alone. Then they would show
    /// that a hidden file exists, so ask the filter for what the model may see
    /// first, and use its answer with [`worded_as`](Self::worded_as).
    pub(super) fn tells_what_is_there(&self) -> bool {
        matches!(
            self,
            Self::Path {
                tells_what_is_there: true,
                ..
            }
        )
    }

    /// This refusal, recorded as it is, which the model reads as `model`.
    pub(super) fn worded_as(self, model: Self) -> Self {
        Self::Path {
            reason: self.reason().to_owned(),
            tells_what_is_there: model.tells_what_is_there(),
            model: Box::new(model),
        }
    }

    /// This refusal, recorded as it is, which the model reads as `model`, the
    /// words for the same path with nothing there. The filter for what the
    /// model may see is still asked first, as it is for such a path.
    pub(super) fn with_nothing_there(self, model: Self) -> Self {
        Self::Path {
            reason: self.reason().to_owned(),
            tells_what_is_there: true,
            model: Box::new(model),
        }
    }

    /// A path in the argument `field` that is not UTF-8 at some hop of its
    /// resolution. The argument itself is UTF-8, so a link leads there.
    pub(super) fn not_utf8(field: &str) -> Self {
        let reason = format!("{field} does not resolve to a UTF-8 path");
        Self::Path {
            model: Box::new(Self::Other(reason.clone())),
            reason,
            tells_what_is_there: true,
        }
    }
}

#[cfg(test)]
mod tests {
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

    /// A path in the environment's roots is recorded in full, and the model
    /// reads the display path. The tests in `tests/refused_paths.rs` cover the
    /// refusals of the path policy.
    #[test]
    fn the_environment_names_a_path_as_the_tools_show_it() {
        // An absolute path on every platform. Nothing looks at the disk.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("w");
        let roots = Roots::new(&root).unwrap();
        let path = || root.join("src/lib.rs");
        let (whole, outside) = (path().display().to_string(), root.with_file_name("x"));
        for (error, text, reason) in [
            (
                EnvError::EscapesRoots {
                    path: path(),
                    target: outside.clone(),
                },
                format!(
                    "Permission denied for read: `src/lib.rs` leads to `{}`, outside the \
                     environment's roots",
                    outside.display()
                ),
                format!(
                    "`{whole}` leads to `{}`, outside the environment's roots",
                    outside.display()
                ),
            ),
            (
                EnvError::PermissionDenied { path: path() },
                "Permission denied for read: permission denied for `src/lib.rs`".to_owned(),
                format!("permission denied for `{whole}`"),
            ),
            (
                EnvError::NotFound { path: path() },
                "read was not run: `src/lib.rs` does not exist".to_owned(),
                format!("`{whole}` does not exist"),
            ),
        ] {
            let refusal = Refusal::environment(error, &roots);
            assert_eq!(refusal.message("read"), text);
            assert_eq!(refusal.reason(), reason);
            assert!(!refusal.tells_what_is_there());
        }
    }
}
