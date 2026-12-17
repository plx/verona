//! Recover the current task list from successful operations in journal order (#178).

use super::{Session, SessionError};
use serde::Deserialize;
use verona_model::event::EventKind;
use verona_model::operation::OperationSettled;
use verona_store::objects::Digest;
use verona_tools_session::plan::Plan;
use verona_types::MediaType;

#[derive(Deserialize)]
struct RecordedPlan {
    #[serde(default)]
    plan_update: Option<Plan>,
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
                .filter(|row| row.seq <= head && row.kind == EventKind::OperationCompleted)
            {
                let completed: OperationSettled =
                    serde_json::from_value(row.data).map_err(SessionError::Encode)?;
                let Some(reference) = completed.result_ref else {
                    continue;
                };
                let object = self.store().get(&Digest::from_bytes(*reference.digest()))?;
                if object.meta.media_type != MediaType::JSON {
                    continue;
                }
                // Only the built-in plan tool records a typed update at settlement.
                if let Ok(RecordedPlan {
                    plan_update: Some(plan),
                }) = serde_json::from_slice(&object.bytes)
                {
                    newest = Some(plan);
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
