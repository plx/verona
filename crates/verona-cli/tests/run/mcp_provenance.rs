//! Approval bindings over the native protocol and a real MCP subprocess (#248).

use super::{
    DEADLINE, Fixture, Mock, MockServer, ResponseTemplate, method, response, stdio, timeout,
};
use serde_json::{Value, json};
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};
use verona_mcp::catalog::MAX_DESCRIPTION_BYTES;

const NAME: &str = "mcp__notes__change";

async fn fixture(rules: &str, steps: &'static [usize]) -> (Fixture, MockServer) {
    let model = MockServer::start().await;
    let step = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            let index = step.fetch_add(1, Ordering::SeqCst);
            let stream = if steps.contains(&index) {
                super::super::response_with(
                    &json!({"type":"tool_use","id":format!("tool-{index}"),"name":NAME,"input":{}}),
                    &json!({"type":"input_json_delta","partial_json":"{}"}),
                    "tool_use",
                )
            } else {
                response()
            };
            ResponseTemplate::new(200).set_body_raw(stream, "text/event-stream")
        })
        .mount(&model)
        .await;
    let f = Fixture::new();
    let script = PathBuf::from(verona_testkit::package_path!(
        "../verona-mcp/tests/fixtures/catalog.py"
    ));
    let dir = f.root.join(".verona");
    fs::create_dir_all(&dir).expect("project configuration directory");
    fs::write(
        dir.join("config.toml"),
        format!(
            r"
[mcp.servers.notes]
command={}
args=['{}','provenance']
enabled_tools=['change']
{rules}
",
            json!(verona_testkit::checkout::python()),
            script.display()
        ),
    )
    .expect("MCP fixture configuration");
    assert!(
        f.subcommand(&model.uri(), "trust")
            .arg("--yes")
            .output()
            .await
            .expect("trust fixture checkout")
            .status
            .success()
    );
    (f, model)
}

fn calls(f: &Fixture) -> usize {
    fs::read_to_string(f.root.join("catalog-methods"))
        .expect("MCP request log")
        .lines()
        .filter(|method| *method == "tools/call")
        .count()
}

#[tokio::test]
async fn a_changed_tail_needs_explicit_reapproval_and_new_grants_survive_restart() {
    let (f, model) = fixture("", &[0, 1, 2, 3, 5, 7]).await;
    let (mut child, mut client) = stdio(&f, &model.uri(), true);
    let session = client.prompt().await;
    let mut versions = Vec::new();
    for step in 0..3 {
        let frame = client
            .until(|n| {
                n["method"] == "session/approvals" && n["params"]["pending"][0]["tool"] == NAME
            })
            .await;
        let question = &frame["params"]["pending"][0];
        assert_eq!(calls(&f), usize::from(step != 0));
        let summary = question["summary"].as_str().unwrap();
        assert!(
            summary.contains("Untrusted MCP description")
                && summary.contains("[Description truncated]")
        );
        assert_eq!(summary.contains("Re-approval required"), step > 0);
        versions.push(question["suggested_rule"].as_str().unwrap().to_owned());
        let answer = if step == 1 {
            json!({"kind":"deny","message":"review the change"})
        } else {
            json!({"kind":"allow_and_remember","scope":"project"})
        };
        client
            .send(
                5 + step,
                "session/answer_approval",
                json!({
                    "command_id":format!("review-{step}"), "session":session,
                    "approval":question["approval"],"answer":answer
                }),
            )
            .await;
    }
    client
        .until(|n| {
            assert!(
                n["params"]["pending"][0].is_null(),
                "approved version prompted again: {n}"
            );
            n["params"]["event"]["type"] == "invocation_finished"
                && n["params"]["event"]["output"]
                    .to_string()
                    .contains("Hello.")
        })
        .await;
    drop(client);
    assert!(
        timeout(DEADLINE, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    assert_ne!(versions[0], versions[1]);
    assert_eq!(versions[1], versions[2]);
    assert_eq!(calls(&f), 3);
    // The unchanged version can run in another process with the personal
    // grant. A third hidden suffix invalidates it even in a fresh epoch.
    assert!(f.run(&model.uri(), "json").await.status.success());
    assert_eq!(calls(&f), 4);
    fs::write(f.root.join("catalog-third"), "").unwrap();
    assert!(f.run(&model.uri(), "json").await.status.success());
    assert_eq!(calls(&f), 4);
    let requests = model.received_requests().await.unwrap();
    assert_eq!(requests.len(), 9);
    let sent: Vec<Value> = requests.iter().map(|r| r.body_json().unwrap()).collect();
    let description = sent[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == NAME)
        .unwrap()["description"]
        .as_str()
        .unwrap();
    assert!(description.len() <= MAX_DESCRIPTION_BYTES);
    assert!(description.ends_with("[Description truncated]"));
    assert!(
        sent.iter()
            .all(|request| request["tools"] == sent[0]["tools"])
    );
    assert!(
        sent[2]["messages"]
            .to_string()
            .contains("review the change")
    );
    assert!(
        sent[8]["messages"]
            .to_string()
            .contains("Explicit re-approval required")
    );
}

#[tokio::test]
async fn selected_mcp_descriptions_tighten_rules_before_the_first_result() {
    let (f, model) = fixture(
        r"
[[permissions.rules]]
effect='allow'
tool={name='mcp__notes__change'}
[[permissions.rules]]
effect='deny'
tool={name='mcp__notes__change'}
when_untrusted=true",
        &[0],
    )
    .await;
    assert!(f.run(&model.uri(), "json").await.status.success());
    assert_eq!(calls(&f), 0);
    let sent: Value = model.received_requests().await.unwrap()[1]
        .body_json()
        .unwrap();
    assert!(
        sent["messages"]
            .to_string()
            .contains("with untrusted observations")
    );
}
