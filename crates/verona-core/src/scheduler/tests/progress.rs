//! Progress, timeout bounds and cleanup through the normal loop (#226).

use super::*;
use futures::StreamExt;
use verona_protocol::event::{ClientEvent, Durable, Ephemeral};
use verona_tools::context::{Progress, ToolTimeouts};

#[derive(Default)]
struct Reporter(Mutex<Vec<ToolContext>>);

#[async_trait]
impl Tool for Reporter {
    fn name(&self) -> &'static str {
        "report"
    }
    fn description(&self) -> &'static str {
        "Report test progress."
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object","properties":{"timeout_ms":{"type":"integer"},"wait":{"type":"boolean"}}})
    }
    fn meta(&self) -> ToolMeta {
        ToolMeta::read_only()
    }
    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        self.0.lock().unwrap().push(ctx.clone());
        ctx.report_progress(Progress::new(1.0).with_message("checking test-token"));
        tokio::task::yield_now().await;
        ctx.report_progress(Progress::new(0.0));
        ctx.report_progress(Progress::new(2.0).with_message("🟢".repeat(500)));
        if args["wait"] == true {
            ctx.cancellation().cancelled().await;
            ctx.report_progress(Progress::new(3.0));
            ctx.check_cancelled()?;
        }
        Ok(ToolResult::text("done"))
    }
}

#[tokio::test]
async fn live_readers_see_the_same_order_and_replay_only_sees_durable_boundaries() {
    let reporter = Arc::new(Reporter::default());
    let turn = Turn::new()
        .tool_call("a", "report", json!({}))
        .tool_call("b", "report", json!({}));
    let mut agent = agent(
        two_turns(turn, "b"),
        vec![Arc::<Reporter>::clone(&reporter)],
        None,
    );
    agent
        .scheduler
        .secrets
        .add_credential(&Secret::new("test-token"));
    let after = agent.session.head();
    let mut quick = agent.subscribe();
    let mut live = agent.session.reader().subscribe(after).await.unwrap();
    let run = agent.run().await.unwrap();
    for context in reporter.0.lock().unwrap().iter() {
        context.report_progress(Progress::new(10.0));
    }
    let direct = std::iter::from_fn(|| quick.try_recv().ok())
        .filter_map(|row| match row {
            ClientEvent::Ephemeral(frame)
                if matches!(frame.event, Ephemeral::ToolCallProgress { .. }) =>
            {
                Some(frame.event)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(direct.len(), 4);
    let mut replay = crate::api::SessionReader::open(agent.session.env(), agent.session.id())
        .unwrap()
        .subscribe(after)
        .await
        .unwrap();
    for (is_live, reader) in [(true, &mut live), (false, &mut replay)] {
        let mut active = Vec::new();
        let mut previews = Vec::new();
        let mut finishes = 0;
        while finishes < 2 {
            let row = tokio::time::timeout(Duration::from_secs(3), reader.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            match row {
                ClientEvent::Durable(row) => match row.event {
                    Durable::ToolCallStarted { operation, .. } => active.push(operation),
                    Durable::ToolCallFinished { operation, .. } => {
                        assert!(active.contains(&operation));
                        active.retain(|id| *id != operation);
                        finishes += 1;
                    }
                    _ => {}
                },
                ClientEvent::Ephemeral(frame) => {
                    if let Ephemeral::ToolCallProgress { operation, .. } = frame.event {
                        assert!(active.contains(&operation));
                        previews.push(frame.event);
                    }
                }
                ClientEvent::Rejected(err) => panic!("unexpected rejection {err:?}"),
            }
        }
        if is_live {
            assert_eq!(previews, direct);
        } else {
            assert_eq!(previews, Vec::<Ephemeral>::new());
        }
    }
    for operation in run.operations {
        let progress = direct
            .iter()
            .filter_map(|event| match event {
                Ephemeral::ToolCallProgress {
                    operation: id,
                    progress,
                    message,
                    ..
                } if *id == operation => Some((*progress, message.as_deref())),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            progress,
            vec![(1.0, Some("checking [REDACTED]")), (2.0, None)]
        );
    }
}

#[tokio::test]
async fn default_and_capped_durations_cancel_only_the_selected_tool() {
    let reporter = Arc::new(Reporter::default());
    let trace = Arc::new(Timeline::default());
    let mut tools = probes(&trace);
    tools.push(Arc::<Reporter>::clone(&reporter));
    let turn = Turn::new()
        .tool_call("a", "report", json!({"wait":true}))
        .tool_call("b", "report", json!({"wait":true,"timeout_ms":100_000}))
        .tool_call("c", "probe", json!({}));
    let mut agent = agent(two_turns(turn, "c"), tools, None);
    agent.scheduler.tool_timeouts.insert(
        "report".into(),
        ToolTimeouts {
            default: Duration::from_millis(10),
            maximum: Duration::from_millis(25),
        },
    );
    let run = tokio::time::timeout(Duration::from_secs(3), agent.run())
        .await
        .unwrap()
        .unwrap();
    for (id, expected) in run.operations.iter().zip(["10ms", "25ms"]) {
        assert!(
            recorded(&agent, *id)["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains(expected)
        );
    }
    assert!(
        reporter
            .0
            .lock()
            .unwrap()
            .iter()
            .all(ToolContext::is_cancelled)
    );
    assert_eq!(
        agent
            .session
            .state()
            .operations
            .get(run.operations[2])
            .unwrap()
            .state,
        OperationState::Completed
    );
}

#[tokio::test]
async fn a_deadline_without_cleanup_confirmation_is_unknown() {
    let trace = Arc::new(Timeline::default());
    let turn = Turn::new().tool_call("task", "probe", json!({"label":"unresponsive"}));
    let mut agent = agent(two_turns(turn, "task"), probes(&trace), None);
    agent.scheduler.timeout = Duration::from_millis(20);
    let run = agent.run().await.unwrap();
    let id = run.operations[0];
    assert_eq!(
        agent.session.state().operations.get(id).unwrap().state,
        OperationState::Unknown
    );
    let mut replay = crate::api::SessionReader::open(agent.session.env(), agent.session.id())
        .unwrap()
        .subscribe(Seq::ZERO)
        .await
        .unwrap();
    while let Some(record) = replay.next().await {
        if let ClientEvent::Durable(row) = record.unwrap()
            && let Durable::ToolCallFinished {
                operation,
                status,
                result,
            } = row.event
        {
            assert_eq!(operation, id);
            assert_eq!(status, verona_protocol::event::ToolCallStatus::Unknown);
            assert!(
                json!(result)["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("unknown")
            );
            return;
        }
    }
    panic!("missing tool outcome in replay");
}
