//! Explicit consent, cancellation and operation isolation over a real peer (#247).

use super::*;
use async_trait::async_trait;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Notify;
use verona_model::id::OperationId;
use verona_tools::context::EnvironmentHandle;
use verona_tools_session::ask_user::{Answer, AnswerSource, Question, QuestionHost};

async fn server(dir: &Path, mode: &str) -> Arc<McpSource> {
    let lifecycle = if mode == "legacy" {
        Lifecycle::Initialize
    } else {
        Lifecycle::Discover
    };
    Arc::new(
        McpSource::connect(stdio_fixture(dir, "elicitation.py", mode), lifecycle, LIMIT)
            .await
            .expect("MCP fixture"),
    )
}

fn requests(dir: &Path) -> Vec<Value> {
    std::fs::read_to_string(dir.join("elicitation.jsonl"))
        .expect("call trace")
        .lines()
        .map(|s| serde_json::from_str(s).expect("request"))
        .collect()
}

#[derive(Debug, Default)]
struct Host {
    calls: AtomicUsize,
    waiting: Notify,
    resume: Notify,
    // Each call's operation and the name the test gave it. The name selects
    // the host's behavior and is its free-text answer.
    names: Mutex<Vec<(OperationId, &'static str)>>,
}

impl Host {
    fn context(self: &Arc<Self>, name: &'static str) -> ToolContext {
        let mut names = self.names.lock().expect("operation names");
        let operation = test_operation_id(u64::try_from(names.len()).expect("a few operations"));
        names.push((operation, name));
        let host: Arc<dyn QuestionHost> = Arc::<Host>::clone(self);
        ToolContext::new(operation).with_environment(EnvironmentHandle::new(host))
    }

    fn name(&self, operation: OperationId) -> &'static str {
        let names = self.names.lock().expect("operation names");
        names
            .iter()
            .find(|(id, _)| *id == operation)
            .expect("a question from a call this host started")
            .1
    }
}

#[async_trait]
impl QuestionHost for Host {
    async fn ask(
        &self,
        operation: OperationId,
        question: &Question,
    ) -> Result<(Answer, AnswerSource), ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let name = self.name(operation);
        if name == "wait" {
            self.waiting.notify_one();
            self.resume.notified().await;
        }
        if name == "default" {
            return Ok((Answer::Option { number: 3 }, AnswerSource::TimeoutDefault));
        }
        let answer = if name == "refuse" {
            Answer::Option {
                number: if question.question.contains("city") {
                    1
                } else {
                    2
                },
            }
        } else {
            Answer::Text {
                text: name.to_owned(),
            }
        };
        Ok((answer, AnswerSource::Client))
    }
}

#[tokio::test]
async fn decline_and_cancel_have_no_content_and_share_one_retry() {
    let dir = tempfile::tempdir().expect("fixture");
    let host = Arc::new(Host::default());
    let source = server(dir.path(), "batch").await;
    let call = source
        .call("confirm", &host.context("refuse"), json!({}))
        .await
        .expect("response");
    assert_eq!(call.joined_text(), "form finished");
    let sent = requests(dir.path());
    assert_eq!(sent.len(), 2);
    assert_eq!(
        sent[1]["params"]["inputResponses"],
        json!({
            "first":{"action":"decline"}, "second":{"action":"cancel"}
        })
    );
    source.shutdown().await;
}

#[tokio::test]
async fn unsupported_batches_invalid_or_default_answers_and_loops_stop_locally() {
    for (mode, id, expected_forms, attempts) in [
        ("legacy", "client", 0, 1),
        ("url", "client", 0, 1),
        ("roots", "client", 0, 1),
        ("many", "client", 0, 1),
        ("modern", "x", 1, 1),
        ("modern", "default", 1, 1),
        ("loop", "client", 0, 9),
    ] {
        let dir = tempfile::tempdir().expect("fixture");
        let host = Arc::new(Host::default());
        let source = server(dir.path(), mode).await;
        let result = source.call("confirm", &host.context(id), json!({})).await;
        assert!(result.is_err(), "{mode} produced {result:?}");
        assert_eq!(host.calls.load(Ordering::SeqCst), expected_forms, "{mode}");
        assert_eq!(requests(dir.path()).len(), attempts, "{mode}");
        source.shutdown().await;
    }
}

#[tokio::test]
async fn concurrent_calls_with_the_same_input_id_cannot_swap_answers_or_state() {
    let dir = tempfile::tempdir().expect("fixture");
    let source = server(dir.path(), "parallel").await;
    let host = Arc::new(Host::default());
    let call = |name: &'static str| {
        let ctx = host.context(name);
        let source = Arc::clone(&source);
        async move {
            source
                .call("confirm", &ctx, json!({"name":name}))
                .await
                .expect("isolated call")
        }
    };
    let waiting = call("wait");
    tokio::pin!(waiting);
    tokio::select! {
        ()=host.waiting.notified()=>{},
        _=&mut waiting=>panic!("finished before answer"),
        ()=tokio::time::sleep(LIMIT)=>panic!("no pending form"),
    }
    assert_eq!(
        timeout(LIMIT, call("Tokyo"))
            .await
            .expect("concurrent request")
            .joined_text(),
        "form finished"
    );
    host.resume.notify_one();
    assert_eq!(
        timeout(LIMIT, waiting)
            .await
            .expect("original request")
            .joined_text(),
        "form finished"
    );
    assert_eq!(requests(dir.path()).len(), 4);
    source.shutdown().await;
}

#[tokio::test]
async fn replacing_the_connection_during_a_form_does_not_redirect_its_answers() {
    let dir = tempfile::tempdir().expect("fixture");
    let host = Arc::new(Host::default());
    let source = server(dir.path(), "modern").await;
    let ctx = host.context("wait");
    let call = source.call("confirm", &ctx, json!({}));
    tokio::pin!(call);
    tokio::select! {
        ()=host.waiting.notified()=>{},
        _=&mut call=>panic!("finished while waiting"),
        ()=tokio::time::sleep(LIMIT)=>panic!("no pending form"),
    }
    source.restart().await.expect("replacement peer");
    host.resume.notify_one();
    assert!(timeout(LIMIT, call).await.expect("old call stops").is_err());
    assert_eq!(requests(dir.path()).len(), 1);
    source.shutdown().await;
}

#[tokio::test]
async fn cancelling_an_interactive_wire_request_notifies_the_original_peer() {
    let dir = tempfile::tempdir().expect("fixture");
    let host = Arc::new(Host::default());
    let source = server(dir.path(), "hold").await;
    let cancel = CancellationToken::new();
    let ctx = host.context("hold").with_cancellation(cancel.clone());
    let call = source.call("confirm", &ctx, json!({}));
    let stop = async {
        let request = wait_file(&dir.path().join("elicitation.jsonl")).await;
        cancel.cancel();
        let call: Value = serde_json::from_str(&request).expect("request");
        assert_eq!(
            wait_file(&dir.path().join("cancelled")).await,
            call["id"].to_string()
        );
    };
    let (result, ()) = tokio::join!(call, stop);
    assert!(matches!(result, Err(ToolError::Cancelled)));
    source.shutdown().await;
}
