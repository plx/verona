//! Retry a real denied write through the live approval protocol (#240).

use std::{
    fs,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use serde_json::{Value, json};
use verona_config::{paths::StorageLayout, personal::ProjectIdentity};
use verona_model::{control::Grant, id::Seq, refs::ActorRef};
use verona_store::{
    catalog::ModelIndexer,
    journal::Journal,
    layout::ProjectStore,
    objects::{Digest, ObjectStore},
};

use super::{
    DEADLINE, Fixture, Mock, MockServer, ResponseTemplate, method, response, start_client, timeout,
};

fn fixture() -> Fixture {
    let f = Fixture::new();
    for name in ["project", "approved", "unrelated", "home/config"] {
        fs::create_dir_all(f.root.join(name)).expect("create fixture directory");
    }
    let worker = std::env::var("VERONA_TEST_NONO").expect("isolated worker");
    let config = format!(
        "[sandbox]\nenabled=true\nworker={}\nretry_write_root={}\n\
         [[permissions.rules]]\neffect='allow'\ntool={{ name='shell' }}\n",
        json!(worker),
        json!(f.root.join("approved"))
    );
    fs::write(f.root.join("home/config/config.toml"), config).expect("write host configuration");
    f
}

async fn provider(count: usize) -> MockServer {
    let server = MockServer::start().await;
    let index = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            let step = index.fetch_add(1, Ordering::SeqCst);
            let sse = if step < count {
                // The first attempt leaves a partial effect. Retrying can
                // touch the reviewed sibling, never the unrelated one.
                let line = "printf x >> steps; printf done > ../approved/result || exit 1; \
                            if (printf bad > ../unrelated/unwanted); then exit 9; fi; printf success";
                let args = json!({"command":line});
                super::super::response_with(
                    &json!({"type":"tool_use","name":"shell","id":format!("write-{step}"),"input":{}}),
                    &json!({"type":"input_json_delta","partial_json":args.to_string()}),
                    "tool_use"
                )
            } else { response() };
            ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream")
        })
        .expect(u64::try_from(count + 1).expect("count requests"))
        .mount(&server).await;
    server
}

pub(super) fn journal(f: &Fixture, approved: bool) {
    let project =
        ProjectIdentity::resolve(f.root.join("project")).expect("resolve fixture project");
    let data = StorageLayout::under_home(f.root.join("home"))
        .project_data(&project)
        .expect("project data");
    let store = ProjectStore::open(data.dir(), Arc::new(ModelIndexer)).expect("open project store");
    let rows = store
        .read_events(&store.session_ids().expect("list sessions")[0], Seq::ZERO)
        .expect("read recorded session");
    let matching = |kind: &str| {
        rows.iter()
            .filter(|r| r.kind.as_str() == kind)
            .collect::<Vec<_>>()
    };
    let grants = matching("control.grant_given");
    if !approved {
        assert_eq!(grants.len(), 0, "{grants:?}");
        return;
    }
    assert_eq!(grants.len(), 1);
    let grant: Grant =
        serde_json::from_value(grants[0].data.clone()).expect("decode recorded grant");
    assert_eq!(grant.granted_by, ActorRef::User);
    let object = store
        .objects()
        .get(&Digest::from_bytes(*grant.permits_ref.digest()))
        .expect("read write grant");
    let permit: Value = serde_json::from_slice(&object.bytes).expect("decode retry permit");
    assert_eq!(
        permit["sandbox_write"]["root"],
        json!(
            f.root
                .join("approved")
                .canonicalize()
                .expect("canonicalize test directory")
        )
    );
    let failed = matching("operation.failed");
    assert_eq!(failed.len(), 2);
    assert_eq!(failed[0].data["operation_id"], permit["original"]);
    let completed = matching("operation.completed");
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].data["operation_id"], permit["retry"]);
    assert_ne!(permit["original"], permit["retry"]);
    let ended = matching("control.grant_revoked");
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0].data["grant_id"], json!(grant.id));
    assert!(
        failed[0].seq < grants[0].seq
            && grants[0].seq < completed[0].seq
            && completed[0].seq < ended[0].seq
            && ended[0].seq < failed[1].seq
    );
}

#[tokio::test]
#[ignore = "requires the isolated verona-nono worker"]
async fn an_approved_retry_has_a_distinct_operation_and_a_single_use_grant() {
    let f = fixture();
    let model = provider(2).await;
    let mut command = f.subcommand(&model.uri(), "serve");
    command.current_dir(f.root.join("project")).args([
        "--stdio",
        "-c",
        "permissions.default_mode=bypass",
    ]);
    let (mut child, mut client) = start_client(&mut command);
    let session = client.prompt().await;
    let mut ids = Vec::new();
    for i in 0..2 {
        let frame = client
            .until(|n| n["params"]["pending"][0].is_object())
            .await;
        let review = &frame["params"]["pending"][0];
        assert_eq!(review["tool"], "shell");
        let summary = review["summary"].as_str().unwrap();
        assert!(
            summary.contains("partial changes")
                && summary.contains("printf done")
                && summary.contains(
                    f.root
                        .join("approved")
                        .canonicalize()
                        .unwrap()
                        .to_str()
                        .unwrap()
                ),
            "{summary}"
        );
        assert!(review["suggested_rule"].is_null());
        ids.push(review["approval"].clone());
        let answer = if i == 0 {
            assert_eq!(fs::read(f.root.join("project/steps")).unwrap(), b"x");
            assert!(!f.root.join("approved/result").exists());
            json!({"kind":"allow_once"})
        } else {
            assert_eq!(fs::read(f.root.join("approved/result")).unwrap(), b"done");
            json!({"kind":"deny","message":"only the first retry"})
        };
        client
            .send(
                5 + i,
                "session/answer_approval",
                json!({
                    "session":session, "command_id":format!("review-{i}"),
                    "approval":review["approval"], "answer":answer,
                }),
            )
            .await;
    }
    assert_ne!(ids[0], ids[1]);
    client
        .until(|n| {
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
    assert_eq!(fs::read(f.root.join("project/steps")).unwrap(), b"xxx");
    assert!(!f.root.join("unrelated/unwanted").exists());
    let sent = model.received_requests().await.unwrap();
    for (i, request) in sent.iter().skip(1).enumerate() {
        let body: Value = request.body_json().unwrap();
        let last = body["messages"].as_array().unwrap().last().unwrap();
        let blocks = last["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0]["tool_use_id"], format!("write-{i}"));
        assert_eq!(blocks[0]["is_error"].as_bool().unwrap_or(false), i == 1);
    }
    journal(&f, true);
}

#[tokio::test]
#[ignore = "requires the isolated verona-nono worker"]
async fn changing_the_directory_or_controls_while_the_question_is_open_invalidates_consent() {
    for replace_directory in [true, false] {
        let f = fixture();
        let model = provider(1).await;
        let mut command = f.subcommand(&model.uri(), "serve");
        command.current_dir(f.root.join("project")).arg("--stdio");
        let (mut child, mut client) = start_client(&mut command);
        let session = client.prompt().await;
        let frame = client
            .until(|n| n["params"]["pending"][0].is_object())
            .await;
        let id = &frame["params"]["pending"][0]["approval"];
        if replace_directory {
            fs::rename(f.root.join("approved"), f.root.join("moved")).unwrap();
            fs::create_dir(f.root.join("approved")).unwrap();
        } else {
            for (seq, mode) in [(5, "plan"), (6, "default")] {
                client
                    .send(
                        seq,
                        "session/set_control",
                        json!({
                            "session":session,"command_id":format!("mode-{seq}"),
                            "control":{"kind":"permission_mode","mode":mode}
                        }),
                    )
                    .await;
                client.until(|frame| frame["id"] == seq).await;
            }
        }
        client.send(7, "session/answer_approval",json!({
        "session":session,"command_id":"review","approval":id,"answer":{"kind":"allow_once"}
    })).await;
        client
            .until(|n| {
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
        assert_eq!(fs::read(f.root.join("project/steps")).unwrap(), b"x");
        assert!(!f.root.join("approved/result").exists());
        assert!(!f.root.join("moved/result").exists());
        journal(&f, false);
    }
}

#[tokio::test]
#[ignore = "requires the isolated verona-nono worker"]
async fn headless_bypass_and_an_allow_rule_cannot_expand_the_worker() {
    let f = fixture();
    let model = provider(1).await;
    let out = f
        .command(&model.uri())
        .current_dir(f.root.join("project"))
        .args([
            "--permission-mode",
            "bypass",
            "Use the shell.",
            "-o",
            "json",
        ])
        .output()
        .await
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(fs::read(f.root.join("project/steps")).unwrap(), b"x");
    assert!(!f.root.join("approved/result").exists());
    journal(&f, false);
}

#[test]
#[ignore = "requires the isolated verona-nono worker"]
fn the_worker_checks_directory_identity_again_after_approval() {
    use verona_exec::local::LocalEnvironment;
    use verona_permissions::approval::{ApprovalDecision, ApprovalOutcome, ApprovalSource};
    use verona_tools::context::test_operation_id;
    use verona_types::PermissionMode;
    let f = fixture();
    let workspace = f.root.join("project");
    let outside = f.root.join("approved");
    let settings = verona_sandbox::Settings {
        enabled: true,
        worker: Some(std::env::var_os("VERONA_TEST_NONO").unwrap().into()),
        retry_write_root: Some(outside.clone()),
        ..verona_sandbox::Settings::default()
    };
    let sandbox = settings.configured(&workspace).unwrap().unwrap();
    let env = Arc::new(LocalEnvironment::new(&workspace).unwrap());
    let ordinary = sandbox.bind(env, PermissionMode::Default);
    let retry = test_operation_id(1);
    let approved = ApprovalOutcome {
        id: retry.to_string().into(),
        source: ApprovalSource::Approver,
        decision: ApprovalDecision::AllowOnce,
        remembered: None,
    };
    let binding = sandbox
        .approved_retry(&ordinary, PermissionMode::Default, retry, &approved)
        .unwrap();
    fs::rename(&outside, f.root.join("moved")).unwrap();
    fs::create_dir(&outside).unwrap();
    let result = std::process::Command::new(binding.shell.program)
        .env_clear()
        .current_dir(workspace)
        .args(binding.shell.args)
        .arg("touch attempted ../approved/unwanted")
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(125));
    assert!(!f.root.join("project/attempted").exists());
    assert!(!outside.join("unwanted").exists());
}
