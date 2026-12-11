//! Deliver elapsed-time warnings and expiry while the writer awaits model or tool work (#258).

use super::{BudgetStop, notice};
use crate::{
    r#loop::LoopError,
    session::{EventDraft, Session},
};
use std::{collections::VecDeque, time::Duration};
use tokio::time::Instant;
use verona_model::{apply::Payload, control::ControlChange, refs::ActorRef};

#[derive(Debug, Default)]
pub(crate) struct Timers(VecDeque<(Instant, BudgetStop)>);
impl Timers {
    pub(super) fn schedule(&mut self, now: Instant, value: u64, target: u64, reason: &BudgetStop) {
        if target > value
            && let Some(at) = now.checked_add(Duration::from_millis(target - value))
        {
            let index = self.0.partition_point(|(other, _)| *other <= at);
            self.0.insert(
                index,
                (
                    at,
                    BudgetStop {
                        spent: Some(target),
                        ..reason.clone()
                    },
                ),
            );
        }
    }

    pub(crate) async fn wait(&self) {
        if let Some((at, _)) = self.0.front() {
            tokio::time::sleep_until(*at).await;
        } else {
            std::future::pending::<()>().await;
        }
    }

    pub(crate) fn tick(&mut self, session: &mut Session) -> Result<Option<BudgetStop>, LoopError> {
        while self.0.front().is_some_and(|(at, _)| *at <= Instant::now()) {
            let Some((_, reason)) = self.0.pop_front() else {
                break;
            };
            let name = reason.key();
            let Some(value) = reason.spent else {
                continue;
            };
            let spent = session
                .state()
                .controls
                .budgets
                .get(&name)
                .map_or(0, |b| b.spent);
            if value > spent {
                let change = EventDraft::new(
                    session.next_id(),
                    ActorRef::Harness,
                    Payload::ControlChanged(ControlChange::BudgetSpent {
                        budget: name,
                        amount: value - spent,
                    }),
                );
                session.commit(vec![change, notice(session, &reason)?])?;
            }
            if value >= reason.limit {
                return Ok(Some(reason));
            }
        }
        Ok(None)
    }
}
