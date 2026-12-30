//! A failed symbol query logs one category and tells the model nothing more (#1184).

use verona_lsp::client::{ClientError, CloseReason};
use verona_lsp::manager::ManagerError;
use verona_lsp::registry::RegistryError;
use verona_lsp::source::SourceError;
use verona_permissions::paths::PathViolation;

use super::*;
use crate::diagnostics::tests::observe;

const TARGET: &str = "verona_core::scheduler::symbol_failure";
const TEXT: &str = "private server text";

fn observe_warnings() -> impl FnOnce(&[Value], &[&str]) {
    // Leave out the loop's own debug events.
    observe("verona_core=warn", TARGET, "WARN")
}

fn warning(failure: &str) -> Value {
    json!({
        "message": "the language server failed a symbol query",
        "failure": failure,
    })
}

#[test]
fn each_failure_logs_its_category_without_server_text_or_paths() {
    let undecodable = || serde_json::from_value::<u8>(json!(TEXT)).unwrap_err();
    let response = serde_json::from_value(json!({"code": -32601, "message": TEXT})).unwrap();
    let io_error = || std::io::Error::other(TEXT);
    let closed = |reason| ClientError::Closed(Some(Arc::new(reason)));
    let path = || PathBuf::from("/private/server");
    let cases: Vec<(ManagerError, &str)> = vec![
        (
            RegistryError::Missing(path()).into(),
            "server_executable_missing",
        ),
        (
            RegistryError::Invalid(TEXT.into()).into(),
            "server_unavailable",
        ),
        (ManagerError::Unmanaged(path()), "server_unavailable"),
        (
            PathViolation::SymlinkLoop { path: path() }.into(),
            "path_unresolved",
        ),
        (ManagerError::Uri(path()), "path_unsupported"),
        (ManagerError::Install(TEXT.into()), "server_unavailable"),
        (io_error().into(), "server_unavailable"),
        (ClientError::Io(io_error()).into(), "server_unavailable"),
        (ClientError::Busy.into(), "server_unavailable"),
        (ClientError::Closed(None).into(), "server_disconnected"),
        (
            closed(CloseReason::OutputClosed).into(),
            "server_disconnected",
        ),
        (
            closed(CloseReason::Write(io_error())).into(),
            "server_disconnected",
        ),
        (
            closed(CloseReason::Decode(undecodable())).into(),
            "server_protocol_error",
        ),
        (
            ClientError::Json(undecodable()).into(),
            "server_protocol_error",
        ),
        (
            ClientError::Diagnostics(Arc::new(undecodable())).into(),
            "server_protocol_error",
        ),
        (ClientError::Protocol(TEXT).into(), "server_protocol_error"),
        (ClientError::Timeout(TEXT).into(), "timeout"),
        (ClientError::Response(response).into(), "request_rejected"),
    ];
    let check = observe_warnings();
    let mut expected = Vec::new();
    for (cause, failure) in cases {
        symbol_failure::log(&ToolError::failed_with_cause("no answer", cause));
        expected.push(warning(failure));
    }
    // A silent server normally ends at the tool's own deadline.
    symbol_failure::log(&ToolError::timeout_with_cause(
        Duration::from_secs(30),
        ManagerError::from(ClientError::Timeout(TEXT)),
    ));
    expected.push(warning("timeout"));
    // Other tool errors are not the language server's.
    symbol_failure::log(&ToolError::failed("no answer"));
    symbol_failure::log(&ToolError::failed_with_cause("no answer", io_error()));
    symbol_failure::log(&ToolError::timeout(Duration::from_secs(30)));
    check(&expected, &[TEXT, "/private/server", "no answer"]);
}

#[test]
fn a_failed_read_of_the_source_file_logs_its_category_without_the_cause() {
    let io_error = || std::io::Error::other(TEXT);
    let check = observe_warnings();
    let mut expected = Vec::new();
    for (cause, failure) in [
        (SourceError::Metadata(io_error()), "file_metadata"),
        (SourceError::Open(io_error()), "file_read"),
        (SourceError::Read(io_error()), "file_read"),
    ] {
        symbol_failure::log(&ToolError::failed_with_cause("no answer", cause));
        expected.push(json!({
            "message": "could not read the source file of a symbol query",
            "failure": failure,
        }));
    }
    check(&expected, &[TEXT, "no answer"]);
}

// `/bin/sh` finds `python3` on the inherited `PATH` and starts the scripted
// server that the `verona-lsp` tests use.
#[cfg(unix)]
#[tokio::test]
async fn a_failed_query_is_logged_once_and_the_model_sees_the_fixed_text() {
    use verona_lsp::{registry::Registry, symbols::SymbolTool};
    const PEER: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../verona-lsp/tests/symbols.py"
    );
    for (server, failure) in [
        (
            r#"exec python3 "$1" --exit=textDocument/documentSymbol"#,
            "server_disconnected",
        ),
        (
            r#"exec python3 "$1" --reject=textDocument/documentSymbol"#,
            "request_rejected",
        ),
        ("exec sleep 60", "timeout"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join("source.sym"), "🚩 def greet():\n").unwrap();
        let definitions = serde_json::from_value(json!({"fixture":{
            "command": "/bin/sh",
            "args": ["-c", server, "sh", PEER],
            "languages": {"example": ["sym"]},
        }}))
        .unwrap();
        let tool = SymbolTool::new(Registry::new(definitions).unwrap(), &root).unwrap();
        let env: SharedEnvironment = Arc::new(LocalEnvironment::new(&root).unwrap());
        let query = json!({"operation":"document_symbols","path":"source.sym"});
        let mut agent = agent(
            two_turns(Turn::new().tool_call("query", "lsp", query), "query"),
            vec![Arc::new(tool)],
            Some(EnvironmentHandle::new(env)),
        );
        if failure == "timeout" {
            // Skip to the deadline while the server stays silent. In paused
            // time the tool's and the client's deadlines are the same instant,
            // and the client's is checked first.
            tokio::time::pause();
        }
        let check = observe_warnings();
        let outcome = agent.run().await.unwrap();
        check(
            &[warning(failure)],
            &[TEXT, "source.sym", "symbols.py", &root.to_string_lossy()],
        );
        let result = recorded(&agent, outcome.operations[0]);
        assert_eq!(result["is_error"], true, "{result}");
        assert_eq!(
            result["content"],
            json!([{
                "type": "text",
                "text": "The language server was unavailable or did not support this request.",
            }])
        );
        assert!(!result.to_string().contains(TEXT), "{result}");
        dir.close().unwrap();
    }
}
