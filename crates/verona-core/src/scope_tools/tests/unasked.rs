//! Nobody is asked about a scope tool call that no answer lets through (#1453).

use super::handles::call;
use super::*;
use std::sync::Mutex;
use verona_model::proposal::{Decision, Verdict};
use verona_permissions::approval::{
    ApprovalConfig, ApprovalDecision, ApprovalFlow, ApprovalOutcome, ApprovalRequest,
    ApprovalSource, Approver, ApproverUnavailable,
};

const SECOND_CHANGE: &str = "This response requested another scope transition on the same context. Propose this change after seeing its outcome.";

/// A person who allows each question, and remembers which tool it was about.
#[derive(Debug, Default)]
struct Person(Mutex<Vec<String>>);

impl Person {
    /// The tools of the questions since the last call.
    fn asked(&self) -> Vec<String> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}

#[async_trait]
impl Approver for Person {
    async fn approve(
        &self,
        request: &ApprovalRequest,
    ) -> Result<ApprovalDecision, ApproverUnavailable> {
        self.0.lock().unwrap().push(request.tool.clone());
        Ok(ApprovalDecision::AllowOnce)
    }
}

/// Which questions a person gets about a scope tool call.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Questions {
    /// Whether to make the change. A rule allows the tool.
    Change,
    /// Whether the tool may run, and then whether to make the change.
    ToolAndChange,
}

fn set_mode(agent: &mut AgentLoop, decision: DecisionKind, mode: ApprovalMode) {
    let s = agent.session_mut();
    let change = Payload::ControlChanged(ControlChange::ApprovalMode { decision, mode });
    s.commit(vec![EventDraft::new(s.next_id(), ActorRef::User, change)])
        .unwrap();
}

fn manual(questions: Questions) -> (AgentLoop, Arc<ScriptedProvider>, Arc<Person>) {
    let config = LoopConfig::new(ModelConfig::new("scripted"))
        .with_max_iterations(std::num::NonZeroUsize::MIN);
    let (mut agent, p) = configured(Script::new(), ApprovalMode::Manual, config);
    set_mode(
        &mut agent,
        DecisionKind::SignalResolution,
        ApprovalMode::Manual,
    );
    let rule = match questions {
        Questions::Change => Rule::allow,
        Questions::ToolAndChange => Rule::ask,
    };
    for command in COMMANDS {
        let rule = rule(ToolSelector::name(command.name()));
        agent.scheduler.rules.push(Layer::Session, rule);
    }
    let person = Arc::new(Person::default());
    agent.scheduler.approvals =
        ApprovalFlow::interactive(ApprovalConfig::default(), Arc::<Person>::clone(&person));
    (agent, p, person)
}

async fn enter(agent: &mut AgentLoop, p: &ScriptedProvider, goal: &str) -> String {
    let (accepted, text) = call(agent, p, "scope_enter", json!({"goal":goal})).await;
    assert!(accepted, "{text}");
    let opened = text.strip_prefix("Opened ").unwrap();
    opened.split_once('.').unwrap().0.to_owned()
}

/// The verdict of the last proposal. Ids grow, so it has the largest one.
fn last_verdict(s: &Session) -> &Verdict {
    let proposals = s.state().context.proposals();
    let last = proposals.max_by_key(|record| record.proposal.id).unwrap();
    last.verdict.as_ref().unwrap()
}

/// Calls that no answer lets through, with what the model reads about each.
/// `open` is the innermost scope, inside `outer`.
fn refused_calls(outer: &str, closed: &str, open: &str) -> [(Command, Value, String); 14] {
    let schema = "The tool arguments do not match the tool's input schema:\n- arguments";
    let handles = format!("Open attempts, outermost first: {outer}, {open}.");
    let cut = "Unknown or stale cut c0.4. Ask for the offered cuts again.";
    let raise =
        |receiver| json!({"kind":"stale", "finding":"Old input", "requested_receiver":receiver});
    [
        (
            Command::Enter,
            json!({"goal":7}),
            format!("{schema}.goal: expected string, got integer 7"),
        ),
        (
            Command::Enter,
            json!({"goal":"Read", "outcome_contract":{"type":"imaginary"}}),
            r#"Invalid outcome contract: invalid tool schema: "imaginary" is not valid under any of the schemas listed in the 'anyOf' keyword"#.into(),
        ),
        (
            Command::Enter,
            json!({"goal":"Read", "skill":"review"}),
            "Scoped skill activation is unavailable in this session.".into(),
        ),
        (
            Command::Finish,
            json!({"headline":"Two\nlines"}),
            "The headline must be one nonblank line.".into(),
        ),
        (
            Command::Succeed,
            json!({"goal":"Check the totals"}),
            "The goal and success criteria are unchanged. Continue working or use scope_retry for a new attempt.".into(),
        ),
        (
            Command::Succeed,
            json!({"attempt":closed}),
            format!("Attempt {closed} is closed. {handles}"),
        ),
        (
            Command::Retry,
            json!({"attempt":"a99"}),
            format!("Unknown attempt handle a99. {handles}"),
        ),
        (
            Command::Retry,
            json!({"attempt":closed, "placement":"resume"}),
            "`Retry` cuts to the resume point of the top attempt only".into(),
        ),
        (
            Command::Raise,
            raise("a99"),
            format!("Unknown attempt handle a99. {handles}"),
        ),
        (
            Command::Raise,
            raise(closed),
            "The requested signal receiver must be an open ancestor of the raising attempt.".into(),
        ),
        (Command::Rewind, json!({"cut":"c0.4"}), cut.into()),
        (Command::Fold, json!({"cut":"c0.4", "goal":"Fold it"}), cut.into()),
        (
            Command::Note,
            json!({"text":7}),
            format!("{schema}.text: expected string, got integer 7"),
        ),
        (
            Command::Export,
            json!({"kind":"file"}),
            format!("{schema}: missing required property \"descriptor\""),
        ),
    ]
}

#[tokio::test]
async fn nobody_is_asked_about_a_scope_call_that_is_refused_for_its_arguments() {
    for questions in [Questions::Change, Questions::ToolAndChange] {
        let (mut agent, p, person) = manual(questions);
        let outer = enter(&mut agent, &p, "Check the report").await;
        let closed = enter(&mut agent, &p, "Count the rows").await;
        let done = json!({"narrative":"Ten rows."});
        assert!(call(&mut agent, &p, "scope_finish", done).await.0);
        let open = enter(&mut agent, &p, "Check the totals").await;
        person.asked();
        let stack = agent.session().state().context.stack().unwrap();
        let mut proposals = agent.session().state().context.proposals().count();

        for (command, args, refusal) in refused_calls(&outer, &closed, &open) {
            let name = format!("{questions:?} {command:?} {args}");
            p.push(Turn::new().tool_call(name.as_str(), command.name(), args.clone()));
            let run = agent.run().await.unwrap();
            let result = recorded(&agent, run.operations[0]);
            assert_eq!(result["is_error"], true, "{name}");
            assert_eq!(result["content"][0]["text"], refusal, "{name}");
            assert_eq!(person.asked(), [""; 0], "{name}");
            // Clients see a call with a denial as denied, and else as failed.
            let denial = match questions {
                Questions::Change => Value::Null,
                Questions::ToolAndChange => refusal.as_str().into(),
            };
            assert_eq!(result["denial"], denial, "{name}");
            let s = agent.session();
            assert_eq!(s.state().context.stack().unwrap(), stack, "{name}");

            // The journal still keeps a refused change with its reason. The
            // person did not decide it.
            proposals += usize::from(command.changes_context(&args));
            let recorded = s.state().context.proposals();
            assert_eq!(recorded.len(), proposals, "{name}");
            if command.changes_context(&args) {
                let verdict = last_verdict(s);
                assert_eq!(verdict.mode, ApprovalMode::Manual, "{name}");
                assert_eq!(verdict.decided_by, ActorRef::Harness, "{name}");
                assert_eq!(verdict.decision, Decision::Reject, "{name}");
                let reason: String =
                    crate::controls::read_object(s, verdict.reason_ref.unwrap()).unwrap();
                assert_eq!(reason, refusal, "{name}");
            }
        }
    }
}

#[tokio::test]
async fn a_person_still_decides_each_scope_call_that_can_be_carried_out() {
    for questions in [Questions::Change, Questions::ToolAndChange] {
        let (mut agent, p, person) = manual(questions);
        let mut last = String::new();
        for (command, mut args) in [
            (Command::Enter, json!({"goal":"Check the report"})),
            (Command::Note, json!({"text":"The report has two parts."})),
            (Command::Export, json!({"kind":"file", "descriptor":{}})),
            (Command::Succeed, json!({"goal":"Check the first part"})),
            (Command::Retry, json!({})),
            (Command::Raise, json!({"kind":"stale", "finding":"Old"})),
            (Command::Finish, json!({"narrative":"Correct."})),
            // The first cut that the call before it offered.
            (Command::Fold, json!({})),
            (Command::Fold, json!({"cut":null, "goal":"Check it"})),
            (Command::Rewind, json!({})),
            (Command::Rewind, json!({"cut":null})),
        ] {
            let name = format!("{questions:?} {command:?} {args}");
            if let Some(cut) = args.get_mut("cut") {
                *cut = last.split_once("  ").unwrap().0.into();
            }
            let expected = usize::from(questions == Questions::ToolAndChange)
                + usize::from(command.changes_context(&args));
            let (accepted, text) = call(&mut agent, &p, command.name(), args).await;
            assert!(accepted, "{name}: {text}");
            assert_eq!(person.asked(), vec![command.name(); expected], "{name}");
            last = text;
        }
    }
}

#[tokio::test]
async fn nobody_is_asked_about_the_second_scope_change_of_a_response() {
    let (mut agent, p, person) = manual(Questions::ToolAndChange);
    // The arguments of the last call are wrong too. The order comes first.
    p.push(
        Turn::new()
            .tool_call("first", "scope_enter", json!({"goal":"Check the report"}))
            .tool_call("second", "scope_enter", json!({"goal":"Count the rows"}))
            .tool_call("third", "scope_retry", json!({"attempt":"a99"})),
    );
    let run = agent.run().await.unwrap();
    assert_eq!(person.asked(), ["scope_enter"; 2]);
    assert_eq!(agent.session().state().attempts.attempts().count(), 1);
    let texts = [1, 2].map(|call| {
        let result = recorded(&agent, run.operations[call]);
        assert_eq!(result["is_error"], true);
        result["content"][0]["text"].as_str().unwrap().to_owned()
    });
    assert_eq!(
        texts,
        ["A response can enter only one scope.", SECOND_CHANGE]
    );
}

/// No person can give the review that this mode requires.
#[tokio::test]
async fn nobody_is_asked_about_a_scope_change_that_needs_a_reviewing_model() {
    let (mut agent, p, person) = manual(Questions::ToolAndChange);
    let decision = DecisionKind::LifecycleProposal;
    set_mode(&mut agent, decision, ApprovalMode::Auto);
    let result = call(&mut agent, &p, "scope_enter", json!({"goal":"Read"})).await;
    let text = "This session requires a reviewing model for lifecycle proposals.";
    assert_eq!(result, (false, text.to_owned()));
    assert_eq!(person.asked(), [""; 0]);
}

/// Without anyone to ask, the model reads what is wrong with the call and not
/// that an approval is missing.
#[tokio::test]
async fn a_bad_scope_call_says_what_is_wrong_when_there_is_nobody_to_ask() {
    for questions in [Questions::Change, Questions::ToolAndChange] {
        let (mut agent, p, _) = manual(questions);
        agent.scheduler.approvals = ApprovalFlow::headless(ApprovalConfig::default());
        let result = call(&mut agent, &p, "scope_retry", json!({"attempt":"a99"})).await;
        let text = "Unknown attempt handle a99. No attempt is open.";
        assert_eq!(result, (false, text.to_owned()), "{questions:?}");
    }
}

/// A scope can close while a person decides about a call that needs it.
#[tokio::test]
async fn a_yes_does_not_carry_out_a_change_that_became_impossible() {
    let (mut agent, p, _) = manual(Questions::Change);
    enter(&mut agent, &p, "Check the report").await;
    let s = agent.session_mut();
    let arguments = json!({"narrative":"Correct."});
    let block = verona_content::block::ToolCallBlock::new("finish", "scope_finish", arguments);
    let finish = ScopeCall {
        command: Command::Finish,
        skill: None,
        call: &block,
        invocation: s.next_id(),
        operation: s.next_id(),
        group: None,
        goals_readable: false,
        checkpoints: &[],
    };
    let yes = ApprovalOutcome {
        id: finish.approval_request(s).unwrap().id,
        decision: ApprovalDecision::AllowOnce,
        source: ApprovalSource::Approver,
        remembered: None,
    };
    let head = s.head();
    assert_eq!(finish.refused(s).unwrap(), None);
    assert_eq!(s.head(), head, "asking changes nothing");

    let closing = finish.propose(s, Some(&yes), None, None, None).unwrap();
    s.commit(closing.events).unwrap();
    let late = finish.propose(s, Some(&yes), None, None, None).unwrap();
    assert!(late.result.is_error && !late.replaces_result);
    let text = "There is no open scope to finish.";
    assert_eq!(late.result.joined_text(), text);
    s.commit(late.events).unwrap();
    let verdict = last_verdict(s);
    assert_eq!(verdict.decision, Decision::Reject);
    assert_eq!(verdict.decided_by, ActorRef::User);
    assert_eq!(finish.refused(s).unwrap().as_deref(), Some(text));
}
