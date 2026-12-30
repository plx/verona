//! Recover the current task list from successful operations in journal order (#178, #1022).

use super::{Session, SessionError};
use crate::scheduler::{RecordedApproval, RecordedDecision};
use serde::Deserialize;
use serde_json::Value;
use verona_model::apply::{AnyEvent, Payload};
use verona_model::event::{EventKind, JournalEvent};
use verona_model::operation::OperationSettled;
use verona_model::refs::ActorRef;
use verona_permissions::rule::Effect;
use verona_tools_session::plan::Plan;
use verona_types::BuiltinTool;

// The scheduler alone stores an authorized call and repeats its decision at
// settlement. Only built-ins have bare names. Inspect the request for the
// kind of call, never for the task text, which has not yet been redacted.
fn authorized_edit(request: &Value) -> bool {
    let auth = &request["authorization"];
    if request["name"] != BuiltinTool::UpdatePlan.name()
        || !request["id"].is_string()
        || !request["arguments"]["items"].is_array()
        || !auth["denial"].is_null()
    {
        return false;
    }
    // Other producers' application payloads need not be scheduler decisions.
    let Ok(decision) = RecordedDecision::deserialize(&auth["decision"]) else {
        return false;
    };
    decision.tool == BuiltinTool::UpdatePlan.name()
        && match decision.effect {
            Effect::Allow => auth["approval"].is_null(),
            Effect::Ask => RecordedApproval::deserialize(&auth["approval"])
                .is_ok_and(|approval| approval.decision.is_allowed()),
            Effect::Deny => false,
        }
}

impl Session {
    fn plan_update(&self, completed: OperationSettled) -> Result<Option<Plan>, SessionError> {
        let Some(result_ref) = completed.result_ref else {
            return Ok(None);
        };
        let operation = completed.operation_id;
        let Some(op) = self.state().operations.get(operation) else {
            return Ok(None);
        };
        if op.origin_invocation_id.is_none() {
            return Ok(None);
        }
        // A request can be arbitrary application bytes (spec 12.2). The
        // first writer of identical bytes decides their media type.
        let request = self.store().get(op.request_ref.as_digest())?;
        let Ok(request) = serde_json::from_slice::<Value>(&request.bytes) else {
            return Ok(None);
        };
        if !authorized_edit(&request) {
            return Ok(None);
        }
        let auth = &request["authorization"];
        let decode = |source| SessionError::PlanRecord {
            operation,
            object: result_ref,
            source,
        };
        let stored = self.store().get(result_ref.as_digest())?;
        let result: Value = serde_json::from_slice(&stored.bytes).map_err(decode)?;
        if result["decision"] != auth["decision"]
            || result["approval"] != auth["approval"]
            || !result["denial"].is_null()
            || result.get("is_error").is_some_and(|flag| flag != false)
            || !result["content"].is_array()
        {
            return Ok(None);
        }
        // Older receipts can omit the snapshot. A present but invalid one
        // must fail the read before we advance the cache.
        result
            .get("plan_update")
            .map(Plan::deserialize)
            .transpose()
            .map_err(decode)
    }

    /// The most recent successful task list update in this session.
    ///
    /// A rewind, an unsuccessful edit and a read of the list leave the last
    /// update in force. The ordered journal establishes recency.
    ///
    /// # Errors
    /// Returns a session error when a committed plan cannot be read or decoded.
    pub fn plan(&mut self) -> Result<Plan, SessionError> {
        let head = self.head();
        let after = self.plan_cache.0;
        if head != after {
            let rows = self
                .env()
                .journal
                .read_events(&self.id(), after)
                .map_err(SessionError::Journal)?;
            for row in rows.into_iter().rev().filter(|row| {
                row.seq <= head
                    && row.kind == EventKind::OperationCompleted
                    && row.actor == ActorRef::Harness
            }) {
                let seq = row.seq;
                let event = AnyEvent::from_raw(row)
                    .map_err(|source| SessionError::Decode { seq, source })?;
                if let JournalEvent::Known(event) = event
                    && let Payload::OperationCompleted(completed) = event.data
                    && let Some(plan) = self.plan_update(completed)?
                {
                    self.plan_cache.1 = plan;
                    break;
                }
            }
            self.plan_cache.0 = head;
        }
        Ok(self.plan_cache.1.clone())
    }
}
