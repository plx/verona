//! Model-specific editing on both provider wires and in the session's frozen input (#202).

use super::{
    Fixture, Mock, MockServer, ResponseTemplate, Value, json, method, path, response,
    responses_reply,
};

fn assert_edit_choice(body: &Value, style: &str) {
    let tools = body["tools"].as_array().unwrap();
    let has = |name: &str| tools.iter().any(|t| t["name"] == name);
    assert_eq!(has("apply_patch"), style == "patch");
    assert_eq!(has("edit"), style == "exact-replace");
    assert_eq!(has("multi_edit"), style == "exact-replace");
    assert!(has("write"));
}

fn assert_frozen_choice(fixture: &Fixture, style: &str, count: usize) {
    use std::sync::Arc;
    use verona_config::{paths::StorageLayout, personal::ProjectIdentity};
    use verona_model::{id::Seq, invocation::InvocationInput};
    use verona_store::{
        catalog::ModelIndexer,
        journal::Journal,
        layout::ProjectStore,
        objects::{Digest, ObjectStore},
    };
    let layout = StorageLayout::under_home(fixture.0.join("home"));
    let project = layout.project_data(&ProjectIdentity::resolve(&fixture.0).unwrap());
    let store = ProjectStore::open(project.dir(), Arc::new(ModelIndexer)).unwrap();
    let journal = store
        .read_events(&store.session_ids().unwrap()[0], Seq::ZERO)
        .unwrap();
    let inputs = journal
        .into_iter()
        .filter(|event| event.kind.as_str() == "invocation.prepared");
    let mut seen = 0;
    for event in inputs {
        let input: InvocationInput = serde_json::from_value(event.data).unwrap();
        let object = store
            .objects()
            .get(&Digest::from_bytes(*input.model_config_ref.digest()))
            .unwrap();
        let config: Value = serde_json::from_slice(&object.bytes).unwrap();
        assert_eq!(config["edit_style"], style);
        seen += 1;
    }
    assert_eq!(seen, count);
}

#[tokio::test]
async fn responses_patches_obey_file_protection_and_record_the_selected_tool() {
    for target in ["created.txt", ".git/config"] {
        let server = MockServer::start().await;
        let fixture = Fixture::new();
        let patch = format!(
            "*** Begin Patch\n*** Add File: first.txt\n+first\n*** Add File: {target}\n+second\n*** End Patch"
        );
        let call = responses_reply(
            &json!({"type":"function_call","id":"fc_test","call_id":"patch-test","name":"apply_patch","arguments":json!({"patch":patch}).to_string(),"status":"completed"}),
        );
        let finish = responses_reply(
            &json!({"type":"message","id":"msg_test","role":"assistant","status":"completed","content":[{"type":"output_text","text":"Finished.","annotations":[]}]}),
        );
        Mock::given(method("POST"))
            .and(path("/v1/responses"))
            .respond_with(move |req: &wiremock::Request| {
                let body: Value = req.body_json().unwrap();
                if body["input"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|i| i["type"] == "function_call_output")
                {
                    finish.clone()
                } else {
                    call.clone()
                }
            })
            .expect(2)
            .mount(&server)
            .await;
        let result = fixture
            .command("http://127.0.0.1:1")
            .env_remove("ANTHROPIC_API_KEY")
            .env("OPENAI_API_KEY", "fixture-only")
            .env("OPENAI_BASE_URL", format!("{}/v1", server.uri()))
            .args([
                "--model",
                "gpt-6.2-astra",
                "--permission-mode",
                "accept-edits",
                "Apply the patch.",
            ])
            .output()
            .await
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let requests = server.received_requests().await.unwrap();
        for req in &requests {
            assert_edit_choice(&req.body_json().unwrap(), "patch");
        }
        let last: Value = requests[1].body_json().unwrap();
        let output = &last["input"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["type"] == "function_call_output")
            .unwrap()["output"];
        if target == "created.txt" {
            assert_eq!(std::fs::read(fixture.0.join(target)).unwrap(), b"second\n");
            assert_eq!(
                std::fs::read(fixture.0.join("first.txt")).unwrap(),
                b"first\n"
            );
            assert!(output.to_string().contains("wrote created.txt"), "{output}");
        } else {
            assert!(!fixture.0.join("first.txt").exists());
            assert!(!fixture.0.join(target).exists());
            assert!(output.to_string().contains("Permission denied"), "{output}");
        }
        assert_frozen_choice(&fixture, "patch", 2);
    }
}

#[tokio::test]
async fn anthropic_uses_exact_editing_and_accepts_a_family_override() {
    for (override_family, style) in [(false, "exact-replace"), (true, "patch")] {
        let server = MockServer::start().await;
        let fixture = Fixture::new();
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
            .expect(1)
            .mount(&server)
            .await;
        let mut cmd = fixture.command(&server.uri());
        if override_family {
            cmd.args(["-c", "editing.families.claude=patch"]);
        }
        let result = cmd
            .args(["--model", "claude-opus-5-5", "Describe the editing tool."])
            .output()
            .await
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_edit_choice(
            &server.received_requests().await.unwrap()[0]
                .body_json()
                .unwrap(),
            style,
        );
        assert_frozen_choice(&fixture, style, 1);
    }
}
