//! An MCP server's URL stays out of what the CLI prints, logs, sends to the
//! model and stores (#1298).

use super::{super::secret_output::assert_storage_scrubbed, *};
use std::net::SocketAddr;

#[path = "../../../verona-mcp/tests/fixtures/http.rs"]
mod http;

const PRIVATE: &str = "/mcp/PATH-SENTINEL?token=QUERY-SENTINEL";

/// Declare the server in the user's configuration, outside the data that a
/// test searches.
fn declare(f: &Fixture, address: SocketAddr) {
    let config = f.root.join("home/config");
    std::fs::create_dir_all(&config).expect("configuration directory");
    std::fs::write(
        config.join("config.toml"),
        format!("[mcp.servers.docs]\nurl = 'http://{address}{PRIVATE}'\n"),
    )
    .expect("declare the server");
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[tokio::test]
async fn a_failed_start_names_the_server_and_its_port_and_doctor_shows_no_url() {
    let f = Fixture::new();
    let closed = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
    let address = closed.local_addr().expect("the bound address");
    drop(closed);
    declare(&f, address);
    let log = f.root.join("diagnostics.log");
    let output = f
        .command("http://127.0.0.1:9")
        .args(["--log-level", "trace", "--log-file"])
        .arg(&log)
        .arg("Say hello.")
        .output()
        .await
        .expect("run verona");
    assert!(!output.status.success());
    let shown = text(&output);
    for expected in [
        "starting MCP server docs",
        &format!("(http://{address}/)"),
        "Connection refused",
    ] {
        assert!(shown.contains(expected), "{expected}: {shown}");
    }
    let logs = std::fs::read_to_string(&log).expect("read the log");
    let doctor = f
        .subcommand("http://127.0.0.1:9", "doctor")
        .arg("--json")
        .output()
        .await
        .expect("run doctor");
    let doctor = text(&doctor);
    assert!(doctor.contains("server.docs"), "{doctor}");
    for text in [shown, logs, doctor] {
        assert!(!text.contains("SENTINEL"), "{text}");
    }
}

#[tokio::test]
async fn a_call_to_a_lost_server_keeps_its_url_from_the_model_the_journal_and_the_log() {
    // A 2025-era server. It drops the event stream and the tool call.
    let address = http::serve(|request| {
        let result = match request["method"].as_str() {
            Some("initialize") => json!({
                "protocolVersion":"2025-11-25", "capabilities":{"tools":{}},
                "serverInfo":{"name":"docs", "version":"1"}
            }),
            Some("notifications/initialized") => {
                return Some(http::response(
                    "202 Accepted",
                    "Cache-Control: no-store",
                    "",
                ));
            }
            Some("tools/list") => {
                json!({"tools":[{"name":"probe", "inputSchema":{"type":"object"}}]})
            }
            Some("server/discover") => {
                return Some(http::response(
                    "400 Bad Request",
                    "Cache-Control: no-store",
                    "",
                ));
            }
            _ => return None,
        };
        Some(http::result(request, &result, "Mcp-Session-Id: one\r\n"))
    })
    .await;
    let model = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(|request: &wiremock::Request| {
            let request: Value = request.body_json().expect("model request");
            let first = request["messages"].as_array().expect("messages").len() == 1;
            let reply = if first {
                response_with(
                    &json!({"type":"tool_use", "id":"call", "name":"mcp__docs__probe", "input":{}}),
                    &json!({"type":"input_json_delta", "partial_json":"{}"}),
                    "tool_use",
                )
            } else {
                response()
            };
            ResponseTemplate::new(200).set_body_raw(reply, "text/event-stream")
        })
        .expect(2)
        .mount(&model)
        .await;
    let f = Fixture::new();
    declare(&f, address);
    let log = f.root.join("diagnostics.log");
    let output = f
        .command(&model.uri())
        .args(["--log-level", "trace", "--log-file"])
        .arg(&log)
        .args(["--permission-mode", "bypass", "--output-format"])
        .args(["stream-json", "Call the probe."])
        .output()
        .await
        .expect("run verona");
    let shown = text(&output);
    assert!(output.status.success(), "{shown}");

    let requests = model.received_requests().await.expect("model requests");
    let sent: Value = requests[1].body_json().expect("second model request");
    let sent = sent["messages"].to_string();
    assert!(sent.contains(&format!("(http://{address}/)")), "{sent}");
    assert!(
        sent.contains("connection closed before message completed"),
        "{sent}"
    );
    let logs = std::fs::read_to_string(&log).expect("read the log");
    assert!(logs.contains("fail to get common stream"), "{logs}");
    for text in [shown, sent, logs] {
        assert!(!text.contains("SENTINEL"), "{text}");
    }
    assert_storage_scrubbed(&f.root.join("home/data"), b"SENTINEL");
}
