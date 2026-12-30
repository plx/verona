//! Stdio integration with an independent peer and a real language server (#148).

#![cfg(test)]

mod common;
mod spelling;

use std::io::ErrorKind;
use std::sync::Arc;
use std::time::Duration;

use common::Probe;
use lsp_types::{DocumentSymbolParams, Uri, WorkspaceFolder, request::DocumentSymbolRequest};
use serde_json::{Value, json};
use spelling::{NAME, SPELLINGS};
use verona_credentials::environment::SecretEnvironment;
use verona_exec::process::long_lived_command;
use verona_lsp::client::{Client, ClientError, ClientOptions, CloseReason};
use verona_types::error::ErrorChain;

/// The test process's `PATH`, which the host would pass to the registry.
#[expect(
    clippy::disallowed_methods,
    reason = "the test passes its own PATH to the registry, as the host passes its snapshot's"
)]
fn host_path() -> Vec<std::path::PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).collect()
}

async fn fixture() -> Client {
    launch(&[]).await.expect("launch the scripted stdio peer")
}

async fn launch(args: &[&str]) -> Result<Client, ClientError> {
    let command = long_lived_command(
        verona_testkit::checkout::python(),
        |command| {
            command
                .arg(verona_testkit::package_path!("tests/server.py"))
                .args(args);
        },
        &SecretEnvironment::default(),
    );
    Client::spawn(
        command,
        ClientOptions {
            folders: vec![WorkspaceFolder {
                uri: "file:///workspace".parse().expect("workspace URI"),
                name: "workspace".into(),
            }],
            settings: json!({"editor":{"theme":"dark"}}),
            timeout: Duration::from_secs(2),
        },
    )
    .await
}

fn close_reason<T: std::fmt::Debug>(result: Result<T, ClientError>) -> Arc<CloseReason> {
    match result {
        Err(ClientError::Closed(Some(reason))) => reason,
        other => panic!("expected a closed connection and its reason, got {other:?}"),
    }
}

/// Make the server end the connection while two requests wait. Both requests
/// and every later call must report one reason, which is returned.
async fn end_connection(client: &mut Client, probe: &str) -> Arc<CloseReason> {
    let uri: Uri = "file:///workspace/open".parse().unwrap();
    client.open(&uri, "plaintext", "text".into()).unwrap();
    // Opening the document makes the server send a request. After this round
    // trip the client's reply is queued ahead of the probe, so no write can
    // fail before the server ends the connection.
    client.request::<Probe>(json!("snapshot")).await.unwrap();
    let (held, ended) = tokio::join!(
        client.request::<Probe>(json!("hold")),
        client.request::<Probe>(json!(probe))
    );
    let reason = close_reason(held);
    let other: Uri = "file:///workspace/other".parse().unwrap();
    for later in [
        close_reason(ended),
        close_reason(client.request::<Probe>(json!("snapshot")).await),
        close_reason(client.wait_for_idle(Duration::ZERO).await),
        close_reason(client.wait_for_diagnostics(&uri, Duration::ZERO).await),
        close_reason(client.notify::<lsp_types::notification::Exit>(())),
        close_reason(client.open(&other, "plaintext", String::new())),
        close_reason(client.replace(&uri, "next".into())),
        close_reason(client.close(&uri)),
    ] {
        assert!(Arc::ptr_eq(&later, &reason), "{later:?} is not {reason:?}");
    }
    assert!(client.disconnected());
    reason
}

#[tokio::test]
async fn handshake_sync_indexing_and_server_requests() {
    let mut client = fixture().await;
    let uri: Uri = "file:///workspace/text".parse().unwrap();
    let snapshot = client.request::<Probe>(json!("snapshot")).await.unwrap();
    let responses = &snapshot["responses"];
    assert_eq!(responses["settings"]["result"], json!(["dark", null]));
    assert_eq!(
        responses["folders"]["result"][0]["uri"],
        "file:///workspace"
    );
    assert_eq!(responses["unknown"]["error"]["code"], -32601);

    client
        .open(&uri, "plaintext", "one\r\ntwo\r🍵".into())
        .unwrap();
    assert!(client.open(&uri, "plaintext", String::new()).is_err());
    client.request::<Probe>(json!("snapshot")).await.unwrap();
    let quiet = Duration::from_millis(5);
    assert!(
        tokio::time::timeout(Duration::from_millis(30), client.wait_for_idle(quiet))
            .await
            .is_err()
    );
    client.request::<Probe>(json!("finish")).await.unwrap();
    assert_eq!(
        client
            .wait_for_diagnostics(&uri, quiet)
            .await
            .unwrap()
            .version,
        Some(1)
    );
    client.replace(&uri, "next".into()).unwrap();
    assert_eq!(
        client
            .wait_for_diagnostics(&uri, quiet)
            .await
            .unwrap()
            .version,
        Some(2)
    );
    let snapshot = client.request::<Probe>(json!("snapshot")).await.unwrap();
    let event = snapshot["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|event| event[0] == "textDocument/didChange")
        .unwrap();
    assert_eq!(
        event[1]["contentChanges"][0],
        json!({"range":{"start":{"line":0,"character":0},"end":{"line":2,"character":2}},"text":"next"})
    );
    client.close(&uri).unwrap();
    assert!(client.diagnostics(&uri).is_none());
    assert!(client.replace(&uri, "unopened".into()).is_err());
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn incremental_ranges_end_at_the_previous_utf16_eof() {
    let mut client = fixture().await;
    let uri: Uri = "file:///workspace/positions".parse().unwrap();
    let text = "🚩 def greet\r\nbody\rheading\n🍵 target";
    client.open(&uri, "plaintext", text.into()).unwrap();
    for (next, line, character) in [
        ("end\n", 3, 9),
        ("end\r", 1, 0),
        ("end\r\n", 1, 0),
        ("", 1, 0),
        ("done", 0, 0),
    ] {
        client.replace(&uri, next.into()).unwrap();
        let snapshot = client.request::<Probe>(json!("snapshot")).await.unwrap();
        let last = snapshot["events"].as_array().unwrap().last().unwrap();
        assert_eq!(last[0], "textDocument/didChange");
        assert_eq!(
            last[1]["contentChanges"][0],
            json!({"range":{"start":{"line":0,"character":0},"end":{"line":line,"character":character}},"text":next})
        );
    }
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn request_ids_survive_out_of_order_replies_cancellation_timeout_and_disconnect() {
    let client = fixture().await;
    let (first, second) = tokio::join!(
        client.request::<Probe>(json!([1])),
        client.request::<Probe>(json!([2]))
    );
    assert_eq!(first.unwrap(), json!([1]));
    assert_eq!(second.unwrap(), json!([2]));
    assert!(
        tokio::time::timeout(
            Duration::from_millis(25),
            client.request::<Probe>(json!("hold"))
        )
        .await
        .is_err()
    );
    assert!(matches!(
        client.request::<Probe>(json!("hold")).await,
        Err(ClientError::Timeout("test/probe"))
    ));
    let snapshot = client.request::<Probe>(json!("snapshot")).await.unwrap();
    let cancelled = snapshot["cancelled"].as_array().unwrap();
    assert_eq!(cancelled.len(), 2);
    assert_ne!(cancelled[0], cancelled[1]);
    assert!(matches!(
        client.request::<Probe>(json!("disconnect")).await,
        Err(ClientError::Closed(_))
    ));
    assert!(matches!(
        client.wait_for_idle(Duration::ZERO).await,
        Err(ClientError::Closed(_))
    ));
}

#[tokio::test]
async fn a_server_that_exits_during_a_request_closed_its_output() {
    let reason = end_connection(&mut fixture().await, "disconnect").await;
    assert!(matches!(*reason, CloseReason::OutputClosed), "{reason:?}");
    assert!(!reason.broke_protocol());
    assert_eq!(
        ErrorChain::new(&ClientError::Closed(Some(reason))).to_string(),
        "language server disconnected: the server closed its output"
    );
}

#[tokio::test]
async fn a_server_that_exits_during_startup_closed_its_output() {
    let reason = close_reason(launch(&["--exit-on-initialize"]).await);
    assert!(matches!(*reason, CloseReason::OutputClosed), "{reason:?}");
}

#[tokio::test]
async fn a_bad_header_is_a_protocol_failure() {
    let reason = end_connection(&mut fixture().await, "bad header").await;
    assert!(matches!(*reason, CloseReason::Protocol(_)), "{reason:?}");
    assert!(reason.broke_protocol());
    assert_eq!(
        ErrorChain::new(&ClientError::Closed(Some(reason))).to_string(),
        "language server disconnected: malformed LSP header"
    );
}

/// Nobody can tell which request it was for.
#[tokio::test]
async fn a_reply_without_a_usable_id_is_a_protocol_failure() {
    let reason = end_connection(&mut fixture().await, "bad id").await;
    assert!(
        matches!(*reason, CloseReason::Protocol("invalid response id")),
        "{reason:?}"
    );
}

#[tokio::test]
async fn a_message_that_is_not_json_keeps_the_decoding_error() {
    let reason = end_connection(&mut fixture().await, "not json").await;
    assert!(matches!(*reason, CloseReason::Decode(_)), "{reason:?}");
    assert!(reason.broke_protocol());
    let chain = ErrorChain::new(&ClientError::Closed(Some(reason))).to_string();
    assert!(
        chain.starts_with(
            "language server disconnected: could not decode a message from the server: \
             EOF while parsing"
        ),
        "{chain}"
    );
}

/// Diagnostics for `uri` at `version` that do not decode, since they must be a
/// list.
fn undecodable(uri: &str, version: i32) -> Value {
    json!({"method":"textDocument/publishDiagnostics",
        "params":{"uri":uri,"version":version,"diagnostics":"none"}})
}

/// The connection and every other request go on (#1448).
#[tokio::test]
async fn a_message_that_does_not_decode_loses_only_that_message() {
    let client = fixture().await;
    for lost in [
        undecodable("file:///workspace/other", 1),
        // Encoding does not make a URI of this.
        json!({"method":"textDocument/publishDiagnostics","params":{"uri":"1:a","diagnostics":[]}}),
        json!({"method":"$/progress","params":{"token":[],"value":{"kind":"begin"}}}),
        json!({"method":1}),
        // The server may wait for this answer, so it gets one.
        json!({"id":"lost","method":1}),
    ] {
        let answer = client.request::<Probe>(lost.clone()).await;
        assert!(answer.is_ok(), "{lost}: {answer:?}");
    }
    let snapshot = client.request::<Probe>(json!("snapshot")).await.unwrap();
    assert_eq!(snapshot["responses"]["lost"]["error"]["code"], -32600);

    // A reply that is wrong fails its request with the cause.
    let (held, (failed, empty)) = tokio::join!(client.request::<Probe>(json!([1])), async {
        let failed = client.request::<Probe>(json!("bad error")).await;
        let empty = client.request::<Probe>(json!("no payload")).await;
        client.request::<Probe>(json!([2])).await.unwrap();
        (failed, empty)
    });
    assert_eq!(held.unwrap(), json!([1]));
    assert!(matches!(failed, Err(ClientError::Json(_))), "{failed:?}");
    assert!(
        matches!(
            empty,
            Err(ClientError::Protocol("invalid response payload"))
        ),
        "{empty:?}"
    );
    client.wait_for_idle(Duration::ZERO).await.unwrap();
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_wait_for_diagnostics_that_do_not_decode_fails_with_the_cause() {
    let mut client = fixture().await;
    let uri: Uri = "file:///workspace/a%20b".parse().unwrap();
    client.open(&uri, "plaintext", "first".into()).unwrap();
    client.request::<Probe>(json!("finish")).await.unwrap();
    client.replace(&uri, "second".into()).unwrap();
    let wait = async |client: &Client| client.wait_for_diagnostics(&uri, Duration::ZERO).await;

    // These say nothing of the current text of this document.
    for other in [
        undecodable("file:///workspace/other", 2),
        undecodable(uri.as_str(), 1),
        json!({"method":"textDocument/publishDiagnostics","params":{"uri":"1:a","diagnostics":[]}}),
    ] {
        client.request::<Probe>(other).await.unwrap();
        assert_eq!(wait(&client).await.unwrap().version, Some(2));
    }

    let lost = undecodable("file:///workspace/a b", 2);
    client.request::<Probe>(lost).await.unwrap();
    let error = wait(&client).await.unwrap_err();
    assert!(matches!(error, ClientError::Diagnostics(_)), "{error:?}");
    let chain = ErrorChain::new(&error).to_string();
    assert!(
        chain.starts_with(
            "could not decode the diagnostics that the server published: invalid type: string"
        ),
        "{chain}"
    );
    assert!(client.diagnostics(&uri).is_none());

    // The next publication takes its place.
    client.replace(&uri, "third".into()).unwrap();
    assert_eq!(wait(&client).await.unwrap().version, Some(3));

    // The document is known, even if the version is what does not decode.
    let lost = json!({"method":"textDocument/publishDiagnostics",
        "params":{"uri":uri,"version":"3","diagnostics":[]}});
    client.request::<Probe>(lost).await.unwrap();
    let error = wait(&client).await.unwrap_err();
    assert!(matches!(error, ClientError::Diagnostics(_)), "{error:?}");
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_server_that_stops_reading_is_a_failed_write() {
    let client = fixture().await;
    client.request::<Probe>(json!("close input")).await.unwrap();
    let reason = close_reason(client.request::<Probe>(json!("hold")).await);
    assert!(
        matches!(&*reason, CloseReason::Write(error) if error.kind() == ErrorKind::BrokenPipe),
        "{reason:?}"
    );
    assert!(!reason.broke_protocol());
    let later = close_reason(client.wait_for_idle(Duration::ZERO).await);
    assert!(Arc::ptr_eq(&later, &reason));
}

#[tokio::test]
#[ignore = "requires clangd on PATH; CI runs this test explicitly"]
async fn clangd_reports_diagnostics_and_symbols_after_a_real_edit() {
    let command = long_lived_command(
        "clangd",
        |command| {
            command.args(["--background-index=false", "--log=error"]);
        },
        &SecretEnvironment::default(),
    );
    let mut client = Client::spawn(command, ClientOptions::default())
        .await
        .unwrap();
    let uri: Uri = "file:///tmp/verona-clangd-fixture.c".parse().unwrap();
    let quiet = Duration::from_millis(40);
    client
        .open(
            &uri,
            "c",
            "int answer(void) { return absent_name; }\n".into(),
        )
        .unwrap();
    let problems = client.wait_for_diagnostics(&uri, quiet).await.unwrap();
    assert!(
        problems
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("absent_name"))
    );
    client
        .replace(&uri, "int correct_answer(void) { return 42; }\n".into())
        .unwrap();
    let problems = client.wait_for_diagnostics(&uri, quiet).await.unwrap();
    assert_eq!(problems.diagnostics, []);
    let params: DocumentSymbolParams =
        serde_json::from_value(json!({"textDocument":{"uri":uri}})).unwrap();
    let symbols = client
        .request::<DocumentSymbolRequest>(params)
        .await
        .unwrap();
    assert!(
        json!(symbols)
            .as_array()
            .unwrap()
            .iter()
            .any(|symbol| symbol["name"] == "correct_answer")
    );
    client.close(&uri).unwrap();
    client.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn immediate_unversioned_diagnostics_survive_document_updates() {
    let mut client = fixture().await;
    let uri: Uri = "file:///workspace/unversioned".parse().unwrap();
    client.open(&uri, "plaintext", "first".into()).unwrap();
    client.request::<Probe>(json!("finish")).await.unwrap();
    for n in 0..20 {
        assert_eq!(
            client
                .wait_for_diagnostics(&uri, Duration::ZERO)
                .await
                .unwrap()
                .version,
            None
        );
        client.replace(&uri, n.to_string()).unwrap();
    }
    client
        .wait_for_diagnostics(&uri, Duration::ZERO)
        .await
        .unwrap();
    #[expect(
        clippy::let_underscore_must_use,
        reason = "only what the client says after the disconnection matters"
    )]
    let _ = client.request::<Probe>(json!("disconnect")).await;
    assert!(client.replace(&uri, "unsent".into()).is_err());
    assert!(client.diagnostics(&uri).is_some());
}

/// The server may encode more or fewer characters than the client did (#1433,
/// #1448).
#[tokio::test]
async fn a_publication_belongs_to_the_document_in_every_spelling() {
    let sent: Uri = "file:///workspace/(a)%5Bb%5D%7Cc%20%C3%B8%5E%7B%7D%25"
        .parse()
        .unwrap();
    let other: Uri = "file:///workspace/%28a%29%5bb%5d%7cc%20%c3%b8%5e%7b%7d%25"
        .parse()
        .unwrap();
    for spelling in SPELLINGS {
        let mut client = launch(spelling).await.unwrap();
        client.open(&sent, "text", "first".into()).unwrap();
        let again = client.open(&other, "text", "first".into());
        assert!(matches!(again, Err(ClientError::Protocol(_))), "{again:?}");
        client.request::<Probe>(json!("finish")).await.unwrap();
        // The server then also publishes for the version before this one.
        client.replace(&sent, "second".into()).unwrap();
        client.request::<Probe>(json!("snapshot")).await.unwrap();
        for uri in [&sent, &other] {
            let published = client.wait_for_diagnostics(uri, Duration::ZERO).await;
            assert_eq!(published.unwrap().version, Some(2), "{spelling:?}");
        }
        client.close(&sent).unwrap();
        assert!(client.diagnostics(&sent).is_none(), "{spelling:?}");
        client.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn reopening_drops_cached_and_late_diagnostics_from_the_old_text() {
    let mut client = fixture().await;
    let uri: Uri = "file:///workspace/reopen".parse().unwrap();
    client.open(&uri, "plaintext", "first".into()).unwrap();
    client.request::<Probe>(json!("finish")).await.unwrap();
    client.close(&uri).unwrap();
    client.request::<Probe>(json!("snapshot")).await.unwrap();
    assert_eq!(client.diagnostics(&uri).unwrap().version, Some(1));

    client.open(&uri, "plaintext", "changed".into()).unwrap();
    assert!(client.diagnostics(&uri).is_none());
    client.request::<Probe>(json!("snapshot")).await.unwrap();
    assert!(client.diagnostics(&uri).is_none());
    client.replace(&uri, "another edit".into()).unwrap();
    assert_eq!(
        client
            .wait_for_diagnostics(&uri, Duration::ZERO)
            .await
            .unwrap()
            .version,
        Some(3)
    );
    client.shutdown().await.unwrap();
}

/// Ask clangd for the references to a function in a new C file at `path`,
/// below a temporary root, and check the lines.
async fn clangd_finds_references(path: &std::path::Path) {
    use std::{fs, path::Path};
    use verona_lsp::{
        registry::Registry,
        symbols::{AuthorizedFile, SymbolTool},
    };
    use verona_permissions::paths::{Access, PathPolicy};
    use verona_tools::{
        context::{EnvironmentHandle, ReadPathFilter, ToolContext, test_operation_id},
        tool::Tool,
    };

    #[derive(Debug)]
    struct Local;
    impl ReadPathFilter for Local {
        fn allows(&self, _: &Path) -> bool {
            true
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let file = root.join(path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(
        &file,
        "int greet(void) { return 42; }\nint main(void) { return greet(); }\n",
    )
    .unwrap();
    let config = verona_config::load::Loader::new().load().unwrap();
    let registry = Registry::from_config(&config)
        .unwrap()
        .with_search_path(host_path());
    let tool = SymbolTool::new(registry, &root).unwrap();
    let context = ToolContext::new(test_operation_id(1))
        .with_environment(EnvironmentHandle::new(AuthorizedFile::new(
            PathPolicy::new(&root)
                .unwrap()
                .check(&file, Access::Read)
                .unwrap(),
        )))
        .with_read_filter(Arc::new(Local));
    let result = tool
        .call(
            &context,
            json!({"operation":"references","symbol":"greet","path":path}),
        )
        .await
        .unwrap();
    let body = result.structured.unwrap();
    let mut lines: Vec<_> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["range"]["start"]["line"].as_u64().unwrap())
        .collect();
    lines.sort_unstable();
    assert_eq!(lines, [1, 2], "{body}");
    drop(tool);
    dir.close().unwrap();
}

#[tokio::test]
#[ignore = "requires clangd on PATH"]
async fn real_clangd_finds_references_from_a_name_and_a_path() {
    clangd_finds_references("example.c".as_ref()).await;
}

#[tokio::test]
#[ignore = "requires clangd on PATH"]
async fn real_clangd_reports_only_the_new_type_error_after_an_edit() {
    clangd_reports_the_new_type_error("edit.c".as_ref()).await;
}

/// A URI may not hold `[`, `]` or `|` (#1433), and clangd also encodes the
/// parentheses, which Verona leaves.
#[tokio::test]
#[ignore = "requires clangd on PATH"]
async fn real_clangd_answers_for_a_path_with_brackets_a_bar_and_parentheses() {
    let path = std::path::Path::new(NAME).join(format!("{NAME}.c"));
    clangd_finds_references(&path).await;
    clangd_reports_the_new_type_error(&path).await;
}

/// Edit a C file at `path`, below a temporary root, and check what clangd
/// reports as new.
async fn clangd_reports_the_new_type_error(path: &std::path::Path) {
    use std::fs;
    use verona_lsp::{diagnostics::EditDiagnostics, registry::Registry};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let file = root.join(path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, "int value(void) { return 1; }\n").unwrap();
    let config = verona_config::load::Loader::new()
        .flag("lsp.diagnostics.mode=auto")
        // Hosted runners can spend several seconds building clangd's first preamble.
        .flag("lsp.diagnostics.timeout_ms=30000")
        .flag("lsp.diagnostics.quiet_ms=30")
        .load()
        .unwrap();
    let registry = Registry::from_config(&config)
        .unwrap()
        .with_search_path(host_path());
    let mut feedback = EditDiagnostics::new(registry, [root.clone()]).unwrap();
    let before = feedback
        .before(file.clone())
        .await
        .expect("collect before edit")
        .expect("clean publication before edit");
    fs::write(&file, "int value(void) { return missing_name; }\n").unwrap();
    let got = feedback
        .after(before)
        .await
        .expect("collect after edit")
        .expect("publish diagnostics after edit");
    assert_eq!(got.messages.len(), 1);
    assert!(got.messages[0].contains("missing_name"), "{got:?}");
    let old = feedback
        .before(file.clone())
        .await
        .expect("collect before edit")
        .expect("baseline with existing issue");
    fs::write(&file, "\nint value(void) { return missing_name; }\n").unwrap();
    assert_eq!(
        feedback.after(old).await.unwrap().unwrap().messages,
        Vec::<String>::new()
    );
    drop(feedback);
    dir.close().unwrap();
}
