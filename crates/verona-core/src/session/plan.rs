//! Recover the current task list from successful operations in journal order (#178).

use super::{Session, SessionError};
use serde::Deserialize;
use serde_json::Value;
use verona_model::{id::Seq, operation::OperationSettled};
use verona_store::objects::{Digest, MediaType};
use verona_tools_session::plan::Plan;

#[derive(Deserialize)]
struct Request {
    #[serde(default)]
    session_plan: bool,
    #[serde(default)]
    arguments: Value,
}

impl Session {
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
            let mut newest = None;
            for row in rows
                .into_iter()
                .rev()
                .filter(|row| row.seq <= head && row.kind.as_str() == "operation.completed")
            {
                let completed: OperationSettled =
                    serde_json::from_value(row.data).map_err(SessionError::Encode)?;
                let Some(op) = self.state().operations.get(completed.operation_id) else {
                    continue;
                };
                let object = self
                    .store()
                    .get(&Digest::from_bytes(*op.request_ref.digest()))?;
                if object.meta.media_type != MediaType::JSON {
                    continue;
                }
                // Other operation kinds may record any JSON request shape.
                let Ok(request) = serde_json::from_slice::<Request>(&object.bytes) else {
                    continue;
                };
                if request.session_plan && request.arguments.get("items").is_some() {
                    newest =
                        Some(Plan::from_update(request.arguments).map_err(SessionError::Plan)?);
                    break;
                }
            }
            if let Some(plan) = newest {
                self.plan_cache.1 = plan;
            }
            self.plan_cache.0 = head;
        }
        Ok(self.plan_cache.1.clone())
    }
}
