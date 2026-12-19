//! Raise a signal and commit its default resolution atomically (#113).

use super::lifecycle::{DraftError, ScopeAction, ScopeCall};
use super::materialize::StoreMaterializer;
use super::retry::handles;
use crate::session::{EventDraft, Session};
use std::collections::BTreeMap;
use verona_model::apply::Payload;
use verona_model::id::AttemptId;
use verona_model::proposal::{ResolutionVerdict, Signal};
use verona_model::refs::ActorRef;
use verona_model::scope::ClosureDisposition;
use verona_model::unwind::{Unwind, resolve_default, unwind};
use verona_tools::result::ToolResult;

impl ScopeCall<'_> {
    pub(super) fn raise(
        &self,
        s: &Session,
        author: &ActorRef,
        decider: &ActorRef,
        top: Option<AttemptId>,
    ) -> Result<ScopeAction, DraftError> {
        let args = &self.call.arguments;
        let raiser = top.ok_or_else(|| {
            DraftError::Refuse("There is no open attempt to raise a signal from.".into())
        })?;
        let finding = args["finding"]
            .as_str()
            .ok_or_else(|| DraftError::Refuse("Supply the finding as a string.".into()))?;
        let signal_id = s.next_id();
        let signal_event = s.event_ref(s.next_id());
        let requested_receiver = receiver(s, raiser, args["requested_receiver"].as_str())?;
        let signal = Signal {
            id: signal_id,
            kind: args["kind"]
                .as_str()
                .ok_or_else(|| DraftError::Refuse("Supply the signal kind as a string.".into()))?
                .into(),
            raised_by: raiser,
            payload_ref: s.put_json(&finding)?,
            requested_receiver,
            defined_by: signal_event,
        };
        let mut events = vec![EventDraft::new(
            signal_event.event_id,
            author.clone(),
            Payload::SignalRaised(signal),
        )];
        let state = s.preview(&events)?;
        let resolved = s.event_ref(s.next_id());
        let policy = crate::controls::session_policies(&state)
            .signal_resolution
            .clone();
        let mut resolution = resolve_default(&state, signal_id, policy, resolved)?;
        resolution.resolver = decider.clone();
        let receiver = match resolution.verdict {
            ResolutionVerdict::UnwindTo { receiver } => Some(receiver),
            ResolutionVerdict::Escalate => None,
            ResolutionVerdict::Resume { .. } => unreachable!("default resolver never resumes"),
        };
        events.push(EventDraft::new(
            resolved.event_id,
            decider.clone(),
            Payload::SignalResolved(resolution),
        ));
        let Some(receiver) = receiver else {
            return Ok(ScopeAction {
                result: ToolResult::text(
                    "The signal was escalated to the user. The current attempt remains open.",
                ),
                events,
                replaces_result: false,
            });
        };
        let state = s.preview(&events)?;
        let stack = state.context.stack()?;
        #[expect(
            clippy::expect_used,
            reason = "the receiver is a proper ancestor of the raising attempt, so a frame follows it on the stack"
        )]
        let child = stack
            .frames()
            .windows(2)
            .find(|frames| frames[0].attempt_id == receiver)
            .map(|frames| frames[1].attempt_id)
            .expect("receiver is an open ancestor");
        let at = s.event_ref(s.next_id());
        let (mut outcome, projection_id) = self.outcome(s, child, at, Some(finding), None)?;
        outcome.signal_id = Some(signal_id);
        let rules = StoreMaterializer::for_invocation(s.store(), &state, Some(self.invocation))
            .cut_rules()
            .with_outcome(&outcome, ClosureDisposition::Unwound);
        let mut tx = unwind(
            &state,
            Unwind {
                expected_head: state.head_revision_id,
                revision_id: s.next_id(),
                signal_id,
                outcome: outcome.clone(),
                projection_id,
                result_entry_id: s.next_id(),
                operations: BTreeMap::new(),
                contributions: BTreeMap::new(),
                trigger: None,
                defined_by: at,
            },
            &rules,
            &s.env().ids.as_ref(),
        )?;
        super::cost::record(s, &state, &mut tx).map_err(|e| DraftError::Engine(Box::new(e)))?;
        events.push(EventDraft::new(
            at.event_id,
            ActorRef::Harness,
            Payload::ContextTransitionCommitted(Box::new(tx)),
        ));
        Ok(ScopeAction {
            result: ToolResult::text("Raised the finding to its receiving scope."),
            events,
            replaces_result: true,
        })
    }
}

fn receiver(
    s: &Session,
    raiser: AttemptId,
    handle: Option<&str>,
) -> Result<Option<AttemptId>, DraftError> {
    let requested_receiver = handle
        .map(|handle| {
            handles(s)
                .get(handle)
                .copied()
                .ok_or_else(|| DraftError::Refuse(format!("Unknown receiver handle {handle}.")))
        })
        .transpose()?;
    if let Some(receiver) = requested_receiver {
        let stack = s.state().context.stack()?;
        if receiver == raiser || !stack.is_open(receiver) {
            return Err(DraftError::Refuse(
                "The requested signal receiver must be an open ancestor of the raising attempt."
                    .into(),
            ));
        }
    }
    Ok(requested_receiver)
}
