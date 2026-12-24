//! Log why a language server failed a symbol query (#1184), or why the
//! query's source file could not be read (#1248).
//!
//! The model sees a fixed text that does not say why. The `lsp` tool keeps the
//! failure as its error's source.

use std::error::Error;

use verona_log::{
    Loggable, RenderResult, Visible,
    policy::{Public, Rules},
};
use verona_lsp::{
    client::ClientError, manager::ManagerError, registry::RegistryError, source::SourceError,
};
use verona_tools::result::ToolError;

// Only these fixed words reach the log. The messages in the source chain can
// hold paths, commands and the server's own text.
struct SymbolFailure<'a>(&'a ManagerError);

impl Loggable for SymbolFailure<'_> {
    type Policy = Rules<Public>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        use ManagerError::{Client, Install, Io, Path, Registry, Unmanaged, Uri};
        out.text(match self.0 {
            Registry(RegistryError::Missing(_)) => "server_executable_missing",
            Client(ClientError::Timeout(_)) => "timeout",
            Client(ClientError::Response(_)) => "request_rejected",
            Client(ClientError::Closed(Some(reason))) if reason.broke_protocol() => {
                "server_protocol_error"
            }
            Client(
                ClientError::Protocol(_) | ClientError::Json(_) | ClientError::Diagnostics(_),
            ) => "server_protocol_error",
            Client(ClientError::Closed(_)) => "server_disconnected",
            Path(_) => "path_unresolved",
            Uri(_) => "path_unsupported",
            Client(ClientError::Io(_) | ClientError::Busy)
            | Registry(RegistryError::Config(_) | RegistryError::Invalid(_))
            | Unmanaged(_)
            | Io(_)
            | Install(_) => "server_unavailable",
        })
    }
}

// The same words as for a failed read around an edit.
struct ReadFailure<'a>(&'a SourceError);

impl Loggable for ReadFailure<'_> {
    type Policy = Rules<Public>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        out.text(match self.0 {
            SourceError::Metadata(_) => "file_metadata",
            SourceError::Open(_) | SourceError::Read(_) => "file_read",
        })
    }
}

/// Log the failure if a language server or a failed read of the source file
/// caused `error`. The model cannot repair either but the host can, so this
/// is a warning, as it is for the diagnostics collected around an edit.
pub(super) fn log(error: &ToolError) {
    let Some(source) = error.source() else {
        return;
    };
    if let Some(cause) = source.downcast_ref::<ManagerError>() {
        verona_log::warn!("the language server failed a symbol query";
            failure = SymbolFailure(cause)
        );
    } else if let Some(cause) = source.downcast_ref::<SourceError>() {
        verona_log::warn!("could not read the source file of a symbol query";
            failure = ReadFailure(cause)
        );
    }
}
