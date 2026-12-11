//! Raise a signal and commit its default resolution atomically (#113).

use super::lifecycle::{DraftError, ScopeAction, ScopeCall};
use super::materialize::StoreMaterializer;
use super::retry::handles;
use crate::session::{EventDraft, Session};
use std::collections::BTreeMap;
use verona_content::item::{Item, Role};
use verona_model::apply::Payload;
use verona_model::id::{AttemptId, PolicyId};
use verona_model::outcome::{Elided, Outcome, Projection, Rung};
use verona_model::proposal::{ResolutionVerdict, Signal};
use verona_model::refs::{ActorRef, SourceRef};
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
        let finding = args["finding"].as_str().expect("validated finding");
        let signal_id = s.next_id();
        let raised = s.event_ref(s.next_id());
        let requested_receiver = args["requested_receiver"]
            .as_str()
            .map(|handle| {
                handles(s)
                    .get(handle)
                    .copied()
                    .ok_or_else(|| DraftError::Refuse(format!("Unknown receiver handle {handle}.")))
            })
            .transpose()?;
        let signal = Signal {
            id: signal_id,
            kind: args["kind"].as_str().expect("validated kind").into(),
            raised_by: raiser,
            payload_ref: s.put_json(&finding)?,
            requested_receiver,
            defined_by: raised,
        };
        let mut events = vec![EventDraft::new(
            raised.event_id,
            author.clone(),
            Payload::SignalRaised(signal),
        )];
        let state = s.preview(&events)?;
        let resolved = s.event_ref(s.next_id());
        let policy = state.policies.as_ref().map_or_else(
            || PolicyId::new("scope.nearest_receiver", 1).expect("static valid policy"),
            |p| p.signal_resolution.clone(),
        );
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
        let child = stack
            .frames()
            .windows(2)
            .find(|frames| frames[0].attempt_id == receiver)
            .map(|frames| frames[1].attempt_id)
            .expect("receiver is an open ancestor");
        let at = s.event_ref(s.next_id());
        let projection_id = s.next_id();
        let projection = Projection {
            id: projection_id,
            rung: Rung::RESULT,
            content_ref: Some(s.put_json(&Item::text(Role::User, finding))?),
            selected_entries: Vec::new(),
            stated_facts: Vec::new(),
            elided: Elided::default(),
            authored_by: author.clone(),
            first_hand: true,
            defined_by: at,
        };
        let outcome = Outcome {
            id: s.next_id(),
            attempt_id: child,
            narrative_ref: Some(s.put_json(&finding)?),
            structured_ref: None,
            projections: vec![projection],
            exports: vec![],
            notes: vec![],
            source_refs: vec![SourceRef::Invocation {
                invocation_id: self.invocation,
            }],
            signal_id: Some(signal_id),
            contract_check: None,
            template_ref: None,
            defined_by: at,
        };
        let rules = StoreMaterializer::new(s.store())
            .with_state(&state)
            .cut_rules()
            .with_outcome(&outcome, ClosureDisposition::Unwound);
        let tx = unwind(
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
