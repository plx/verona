//! Log why a language server failed a symbol query (#1184).
//!
//! The model sees a fixed text that does not say why. The `lsp` tool keeps the
//! failure as its error's source.

use std::error::Error;

use verona_log::{
    Loggable, RenderResult, Visible,
    policy::{Public, Rules},
};
use verona_lsp::{client::ClientError, manager::ManagerError, registry::RegistryError};
use verona_tools::result::ToolError;

// Only these fixed words reach the log. The messages in the source chain can
// hold paths, commands and the server's own text.
struct SymbolFailure<'a>(&'a ManagerError);

impl Loggable for SymbolFailure<'_> {
    type Policy = Rules<Public>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        use ManagerError::{Client, Install, Io, Registry, Unmanaged};
        out.text(match self.0 {
            Registry(RegistryError::Missing(_)) => "server_executable_missing",
            Client(ClientError::Timeout(_)) => "timeout",
            Client(ClientError::Response(_)) => "request_rejected",
            Client(ClientError::Closed(Some(reason))) if reason.broke_protocol() => {
                "server_protocol_error"
            }
            Client(ClientError::Protocol(_) | ClientError::Json(_)) => "server_protocol_error",
            Client(ClientError::Closed(_)) => "server_disconnected",
            Client(ClientError::Io(_) | ClientError::Busy)
            | Registry(RegistryError::Config(_) | RegistryError::Invalid(_))
            | Unmanaged(_)
            | Io(_)
            | Install(_) => "server_unavailable",
        })
    }
}

/// Log the failure if a language server caused `error`. The model cannot
/// repair the server but the host can, so this is a warning, as it is for
/// the diagnostics collected after an edit.
pub(super) fn log(error: &ToolError) {
    if let Some(cause) = error.source().and_then(|source| source.downcast_ref()) {
        verona_log::warn!("the language server failed a symbol query";
            failure = SymbolFailure(cause)
        );
    }
}
