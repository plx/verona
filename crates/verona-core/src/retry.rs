//! Engine transport retry and provider fallback. Owned by #112.
//!
//! Retrying the same transport reuses the invocation and its exact request
//! bytes. Switching providers freezes a fresh input with its own resolution
//! trace, caused by the failed invocation. Neither creates a scope attempt.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use verona_model::apply::Payload;
use verona_model::id::{InvocationId, ObjectRef, OperationId};
use verona_model::invocation::{InvocationInput, InvocationProgress, InvocationProgressed};
use verona_model::refs::{ActorRef, EventRef};
use verona_provider::adapter::LoweredRequest;
use verona_provider::error::ProviderError;
use verona_provider::event::DecodedResponse;
use verona_provider::retry::{DelaySource, GiveUpReason, RetryPolicy, RetrySchedule};
use verona_roles::role::RoleId;

use crate::r#loop::{
    AgentLoop, FailureRecord, InvocationFailure, LoopError, LoopState, StreamFailure,
};
use crate::roles::RoleProvider;
use crate::session::EventDraft;

/// Evidence from one observed dispatch of a frozen invocation input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransportAttempt {
    /// Number within this invocation, starting at one.
    pub number: u32,
    /// The maximum number of sends the policy allowed for this provider.
    pub max_attempts: u32,
    /// How long the transport ran before the result was observed.
    pub elapsed: Duration,
    /// Observed result and, on failure, the policy's decision.
    pub outcome: TransportOutcome,
}

/// The result observed from one adapter stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TransportOutcome {
    /// The stream completed with the referenced decoded response.
    Succeeded {
        /// The same response later referenced by the invocation completion.
        output_ref: ObjectRef,
    },
    /// A retry was scheduled. Its own dispatch intent is written after the wait.
    RetryScheduled {
        /// The immutable failure, including any provider request id.
        error_ref: ObjectRef,
        /// The chosen wait.
        delay: Duration,
        /// Whether the wait was set by the server or exponential backoff.
        source: DelaySource,
    },
    /// No more sends of this invocation are scheduled.
    GaveUp {
        /// The immutable failure record.
        error_ref: ObjectRef,
        /// Why this transport stopped.
        reason: GiveUpReason,
    },
}

pub(crate) struct ReceivedOutput {
    pub(crate) response: DecodedResponse,
    pub(crate) output_ref: ObjectRef,
}

struct FailedTransport {
    reason: InvocationFailure,
    record: FailureRecord,
    error_ref: ObjectRef,
    stop: GiveUpReason,
}

impl StreamFailure {
    fn retry_delay(
        &self,
        schedule: &mut RetrySchedule<'_>,
    ) -> Result<(Duration, DelaySource), GiveUpReason> {
        if let InvocationFailure::Provider(error) = &self.reason {
            // Some adapters report decoded output on the error itself. In
            // either case, replaying that output could duplicate streamed text
            // or tool calls already seen by the client.
            let delivered = self.partial.is_some()
                || matches!(error, ProviderError::StreamInterrupted { decoded, .. } if **decoded != DecodedResponse::default());
            schedule.after_failure(error, delivered)
        } else {
            Err(GiveUpReason::NotRetryable)
        }
    }
}

impl AgentLoop {
    /// Runs one turn's model request, recording every observed send. An
    /// interrupt returns no response and balances any completed tool calls.
    pub(crate) async fn invoke_with_retry(
        &mut self,
        invocations: &mut Vec<InvocationId>,
        operations: &mut Vec<OperationId>,
        limit: usize,
    ) -> Result<Option<(InvocationInput, ReceivedOutput, EventRef)>, LoopError> {
        let mut unavailable = BTreeSet::new();
        let mut previous = None;
        loop {
            self.enter(LoopState::Preparing);
            if let Some(reason) = self.check_budgets()? {
                return Err(LoopError::BudgetReached(reason));
            }
            self.session.include_queued_messages()?;
            let settings = self.session.settings()?;
            let candidates = self
                .providers
                .candidates(&settings, &RoleId::from(settings.role.as_str()))?;
            let choice = std::iter::once(candidates.primary)
                .chain(candidates.fallbacks)
                .find(|choice| !unavailable.contains(&choice.provider));
            let Some(choice) = choice else {
                let (_, error) = previous.expect("the primary is eligible on the first dispatch");
                return Err(error);
            };
            let (prepared, provider) = self.prepare(&choice, &settings)?;
            let invocation = prepared.input.invocation_id;
            let intent =
                self.record_prepared(&prepared, &choice, previous.take().map(|(event, _)| event))?;
            invocations.push(invocation);
            let (observed, result) = self
                .send_with_retry(invocation, &provider, prepared.lowered, intent)
                .await?;
            let failure = match result {
                Ok(response) => return Ok(Some((prepared.input, response, observed))),
                Err(failure) => failure,
            };
            let FailedTransport {
                reason,
                record,
                error_ref,
                stop,
            } = *failure;
            let failed = self.record_failure(invocation, &record, error_ref, observed)?;
            if !self.steering.interrupted()
                && let Some(reason) = self.check_budgets()?
            {
                self.steering.stop_for_budget(reason);
            }
            if self.steering.interrupted() {
                if let Some(partial) = record.partial {
                    operations.extend(self.balance_interrupted_calls(
                        &prepared.input,
                        &partial,
                        failed,
                    )?);
                }
                return Ok(None);
            }
            let error = LoopError::Invocation { invocation, reason };
            if invocations.len() == limit
                || !matches!(
                    stop,
                    GiveUpReason::AttemptsExhausted | GiveUpReason::RetryAfterTooLong { .. }
                )
            {
                return Err(error);
            }
            unavailable.insert(choice.provider);
            previous = Some((failed, error));
            // A fallback freezes a new invocation. Apply messages and controls
            // received during the preceding transport before preparing it.
            self.session.include_queued_messages()?;
        }
    }

    async fn send_with_retry(
        &mut self,
        invocation: InvocationId,
        provider: &RoleProvider,
        request: LoweredRequest,
        mut intent: EventRef,
    ) -> Result<(EventRef, Result<ReceivedOutput, Box<FailedTransport>>), LoopError> {
        let policy = RetryPolicy::default();
        let mut schedule = policy.schedule();
        let max_attempts = policy.attempts();
        for number in 1..=max_attempts {
            self.enter(LoopState::Streaming);
            let started = Instant::now();
            let result = self.stream(invocation, request.clone(), provider).await;
            let elapsed = started.elapsed();
            self.enter(LoopState::Committing);
            let error = match result {
                Ok(response) => {
                    let output_ref = self.session.put_json(&response)?;
                    let outcome = TransportOutcome::Succeeded { output_ref };
                    let observed = self.observe(
                        invocation,
                        intent,
                        &TransportAttempt {
                            number,
                            max_attempts,
                            elapsed,
                            outcome,
                        },
                    )?;
                    return Ok((
                        observed,
                        Ok(ReceivedOutput {
                            response,
                            output_ref,
                        }),
                    ));
                }
                Err(error) => error,
            };
            let decision = error.retry_delay(&mut schedule);
            let StreamFailure { reason, partial } = *error;
            let mut record = FailureRecord::of(&reason, partial);
            record.interrupted = self.steering.interrupted();
            let error_ref = self.session.put_json(&record)?;
            let outcome = match decision {
                Ok((delay, source)) => TransportOutcome::RetryScheduled {
                    error_ref,
                    delay,
                    source,
                },
                Err(reason) => TransportOutcome::GaveUp { error_ref, reason },
            };
            let observed = self.observe(
                invocation,
                intent,
                &TransportAttempt {
                    number,
                    max_attempts,
                    elapsed,
                    outcome,
                },
            )?;
            let delay = match decision {
                Ok((delay, _)) => delay,
                Err(stop) => {
                    return Ok((
                        observed,
                        Err(Box::new(FailedTransport {
                            reason,
                            record,
                            error_ref,
                            stop,
                        })),
                    ));
                }
            };
            if self
                .steering
                .wait(
                    &mut self.session,
                    Some(invocation),
                    tokio::time::sleep(delay),
                )
                .await
                .is_none()
            {
                let reason = InvocationFailure::Provider(ProviderError::Cancelled);
                let mut record = FailureRecord::of(&reason, None);
                record.interrupted = true;
                let error_ref = self.session.put_json(&record)?;
                return Ok((
                    observed,
                    Err(Box::new(FailedTransport {
                        reason,
                        record,
                        error_ref,
                        stop: GiveUpReason::NotRetryable,
                    })),
                ));
            }
            intent = self.progress(invocation, observed, InvocationProgress::DispatchIntended)?;
        }
        unreachable!("the schedule exhausts its backoff on the last allowed attempt")
    }

    fn observe(
        &mut self,
        invocation: InvocationId,
        intent: EventRef,
        attempt: &TransportAttempt,
    ) -> Result<EventRef, LoopError> {
        let reference = self.session.put_json(attempt)?;
        self.progress(
            invocation,
            intent,
            InvocationProgress::DispatchAttempted {
                attempt_ref: Some(reference),
            },
        )
    }

    fn progress(
        &mut self,
        invocation: InvocationId,
        cause: EventRef,
        progress: InvocationProgress,
    ) -> Result<EventRef, LoopError> {
        let id = self.session.next_id();
        let row = EventDraft::new(
            id,
            ActorRef::Harness,
            Payload::InvocationDispatched(InvocationProgressed {
                invocation_id: invocation,
                progress,
            }),
        )
        .caused_by(cause)
        .attributed(self.attribution(invocation, None)?);
        self.session.commit(vec![row])?;
        Ok(self.session.event_ref(id))
    }
}

#[cfg(test)]
mod tests;
