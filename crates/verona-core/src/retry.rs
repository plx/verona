//! Engine transport retry and provider fallback. Owned by #112.
//!
//! Retrying the same transport reuses the invocation and its exact request
//! bytes. Switching providers freezes a fresh input with its own resolution
//! trace, caused by the failed invocation. So does a request that offers
//! hosted web search after the user has ruled it out. It is not sent, or it is
//! stopped if its answer has not started, and the same provider gets a new one
//! (#1222). Neither creates a scope attempt.

use std::collections::BTreeSet;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use verona_model::apply::Payload;
use verona_model::id::{EntryId, InvocationId, ObjectRef, OperationId};
use verona_model::invocation::{InvocationInput, InvocationProgress, InvocationProgressed};
use verona_model::refs::{ActorRef, EventRef, SourceRef};
use verona_model::state::SessionState;
use verona_provider::adapter::{AdapterInfo, LoweredRequest, OmittedBlocks};
use verona_provider::error::ProviderError;
use verona_provider::event::DecodedResponse;
use verona_provider::request::CanonicalRequest;
use verona_provider::retry::{DelaySource, GiveUpReason, RetryPolicy, RetrySchedule};
use verona_roles::resolve::ResolveError;
use verona_tokens::endpoint::{InputEstimate, Reconciliation};
use verona_tokens::estimator::EstimatorRegistry;
use verona_types::{BilledTokens, ProviderId, RoleId};

use crate::scheduler::TurnPolicy;

use crate::r#loop::{
    AgentLoop, Dispatch, FailureRecord, InvocationFailure, LoopError, LoopState, StreamFailure,
};
use crate::roles::{HealthChange, RoleError, RoleProvider};
use crate::session::EventDraft;

/// Evidence from one observed dispatch of a frozen invocation input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransportAttempt {
    /// Number within this invocation, starting at one.
    pub number: u32,
    /// The maximum number of sends the policy allowed for this provider.
    pub max_attempts: u32,
    /// How long the transport ran before the result was observed, by
    /// tokio's clock, which a test can pause.
    pub elapsed: Duration,
    /// Comparison with this response's reported input usage, when available (#225).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_reconciliation: Option<Reconciliation>,
    /// Provider eligibility changed on this observation (#267).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_health: Option<HealthChange>,
    /// Observed result and, on failure, the policy's decision.
    pub outcome: TransportOutcome,
}

impl TransportAttempt {
    /// Reads optional calibration evidence without imposing a schema on older
    /// or third-party transport diagnostics.
    #[must_use]
    pub fn reconciliation_from(bytes: &[u8]) -> Option<Reconciliation> {
        #[derive(Deserialize)]
        struct Evidence {
            input_reconciliation: Option<Reconciliation>,
        }
        serde_json::from_slice::<Evidence>(bytes)
            .ok()?
            .input_reconciliation
    }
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

impl TransportOutcome {
    fn failed(
        error_ref: ObjectRef,
        decision: Result<(Duration, DelaySource), GiveUpReason>,
    ) -> Self {
        match decision {
            Ok((delay, source)) => Self::RetryScheduled {
                error_ref,
                delay,
                source,
            },
            Err(reason) => Self::GaveUp { error_ref, reason },
        }
    }
}

pub(crate) struct ReceivedOutput {
    pub(crate) response: DecodedResponse,
    pub(crate) output_ref: ObjectRef,
}

struct FailedTransport {
    reason: InvocationFailure,
    record: FailureRecord,
    error_ref: ObjectRef,
    can_fallback: bool,
}

impl FailedTransport {
    fn stopped(
        session: &crate::session::Session,
        interrupted: bool,
    ) -> Result<Box<Self>, LoopError> {
        let reason = InvocationFailure::stopped(interrupted);
        let mut record = FailureRecord::of(&reason, None);
        record.interrupted = interrupted;
        Ok(Box::new(Self {
            reason,
            error_ref: session.put_json(&record)?,
            record,
            can_fallback: false,
        }))
    }
}

fn exhausted_resolution(error: &ResolveError, tried: &BTreeSet<ProviderId>) -> bool {
    use verona_roles::resolve::SkipReason;
    match error {
        ResolveError::OverrideRejected {
            provider,
            reason: SkipReason::Unavailable { .. },
            ..
        } => tried.contains(provider),
        ResolveError::Unresolved { trace, .. } => trace.skipped().any(|(_, id, reason)| {
            tried.contains(id) && matches!(reason, SkipReason::Unavailable { .. })
        }),
        _ => false,
    }
}

impl StreamFailure {
    fn retry_delay(
        &self,
        schedule: &mut RetrySchedule<'_>,
    ) -> Result<(Duration, DelaySource), GiveUpReason> {
        let Some(error) = self.reason.provider_error() else {
            // The schedule logs that it gives up on a provider. A tool call's
            // deadline and a withdrawn request say nothing about one.
            let ours = matches!(
                self.reason,
                InvocationFailure::ToolTimeout | InvocationFailure::SearchWithdrawn
            );
            return Err(if ours {
                GiveUpReason::NotRetryable
            } else {
                schedule.give_up()
            });
        };
        // Some adapters report decoded output on the error itself. In
        // either case, replaying that output could duplicate streamed text
        // or tool calls already seen by the client.
        let delivered = self.partial.is_some()
            || matches!(error, ProviderError::StreamInterrupted { decoded, .. } if **decoded != DecodedResponse::default());
        if !delivered && crate::roles::HealthFailure::account_quota(error) {
            return Err(schedule.give_up());
        }
        schedule.after_failure(error, delivered)
    }
}

pub(crate) type TurnOutput = (InvocationInput, ReceivedOutput, EventRef, TurnPolicy);

/// The context entries that an earlier request held. A compaction or a cut
/// removes entries, so a later request can lack some of them (#1394).
struct SentEntries(BTreeSet<EntryId>);

impl SentEntries {
    fn of(input: &InvocationInput) -> Self {
        let entries = input.included_source_refs.iter().filter_map(|source| {
            if let SourceRef::Entry { entry } = source {
                Some(entry.entry_id)
            } else {
                None
            }
        });
        Self(entries.collect())
    }

    /// Whether the request held `entry` or what it is a copy of. A compaction
    /// carries entries as copies with new ids. What was sent once can be taken
    /// once, even if a trace now shows it beside its copy.
    ///
    /// A summary also names the entries it derives from, but it has a body of
    /// its own.
    fn take(&mut self, entry: EntryId, state: &SessionState) -> bool {
        let find = |id| state.context.tree_containing(id)?.get(id);
        let mut pending = vec![entry];
        while let Some(id) = pending.pop() {
            if self.0.remove(&id) {
                return true;
            }
            let Some(copy) = find(id) else {
                // A notice that is not committed yet.
                continue;
            };
            let sources = copy.base.derived_from.iter().map(|source| source.entry_id);
            pending.extend(sources.filter(|id| find(*id).is_some_and(|e| e.body == copy.body)));
        }
        false
    }
}

enum AttemptResult {
    Output(Box<TurnOutput>),
    Pressure(Box<crate::compaction::Pending>),
    Changed,
    Interrupted,
}

impl AgentLoop {
    /// Runs one turn's model request, recording every observed send. An
    /// interrupt returns no response and balances any completed tool calls.
    pub(crate) async fn invoke_with_retry(
        &mut self,
        invocations: &mut Vec<InvocationId>,
        operations: &mut Vec<OperationId>,
        limit: usize,
    ) -> Result<Option<TurnOutput>, LoopError> {
        let mut pending: Option<Box<crate::compaction::Pending>> = None;
        let mut rebuilt = false;
        while invocations.len() < limit {
            match self
                .invoke_target(invocations, operations, limit, pending.as_deref())
                .await?
            {
                AttemptResult::Output(out) => {
                    let (input, output, at, policy) = *out;
                    if let Some(plan) = pending.take() {
                        self.finish_compaction(&plan, &input, &output, at)?;
                        self.family.permit = None;
                        rebuilt = true;
                    } else {
                        return Ok(Some((input, output, at, policy)));
                    }
                }
                AttemptResult::Pressure(plan) if !rebuilt => {
                    self.family.permit = None;
                    pending = Some(plan);
                }
                AttemptResult::Pressure(_) => {
                    return Err(LoopError::Compaction(
                        "the compacted context still exceeds the resolved model's limit",
                    ));
                }
                AttemptResult::Changed => {
                    pending = None;
                }
                AttemptResult::Interrupted => return Ok(None),
            }
        }
        Ok(None)
    }

    #[expect(
        clippy::expect_used,
        reason = "previous is checked in the match guard, and a provider becomes unavailable only after a failed dispatch sets previous"
    )]
    async fn invoke_target(
        &mut self,
        invocations: &mut Vec<InvocationId>,
        operations: &mut Vec<OperationId>,
        limit: usize,
        compaction: Option<&crate::compaction::Pending>,
    ) -> Result<AttemptResult, LoopError> {
        let mut unavailable = BTreeSet::new();
        let mut previous: Option<(EventRef, LoopError)> = None;
        loop {
            self.enter(LoopState::Preparing);
            if !self.budget_admission().await? {
                return Ok(AttemptResult::Interrupted);
            }
            self.session.include_queued_messages()?;
            let settings = self.session.settings()?;
            if compaction.is_some_and(|p| !p.is_current(&self.session)) {
                self.family.permit = None;
                return Ok(AttemptResult::Changed);
            }
            let role = self.invocation_role(&settings, compaction.is_some())?;
            let candidates =
                match self
                    .providers
                    .candidates_at(&settings, &role, self.session.env().clock.now())
                {
                    Err(RoleError::Resolve(error))
                        if previous.is_some() && exhausted_resolution(&error, &unavailable) =>
                    {
                        return Err(previous.take().expect("previous failed dispatch").1);
                    }
                    result => result?,
                };
            let choice = std::iter::once(candidates.primary)
                .chain(candidates.fallbacks)
                .find(|choice| !unavailable.contains(&choice.provider));
            let Some(choice) = choice else {
                let (_, error) = previous.expect("the primary is eligible on the first dispatch");
                return Err(error);
            };
            let crate::r#loop::TurnInput {
                prepared,
                provider,
                estimate,
                hard,
            } = self.prepare(&choice, &settings, compaction)?;
            if let Some(hard) = hard {
                let plan = self.hard_pressure(&prepared, &choice.provider, hard)?;
                return Ok(AttemptResult::Pressure(Box::new(plan)));
            }
            let invocation = prepared.input.invocation_id;
            // Bind the offer before dispatch. A refresh while waiting for
            // the reply cannot supply a different native contract (#1582).
            let mut policy = TurnPolicy::new(&prepared, self);
            let cause = previous.take().map(|(event, _)| event);
            let dispatch =
                self.record_prepared(&prepared, &choice, cause, None, compaction.is_some())?;
            invocations.push(invocation);
            let (observed, result) = self
                .send_with_retry(
                    dispatch,
                    &choice.provider,
                    &provider,
                    prepared.lowered,
                    &estimate,
                )
                .await?;
            let failure = match result {
                Ok(response) => {
                    policy.observe(&response.response);
                    let received = (prepared.input, response, observed, policy);
                    return Ok(AttemptResult::Output(Box::new(received)));
                }
                Err(failure) => failure,
            };
            let FailedTransport {
                reason,
                record,
                error_ref,
                can_fallback,
            } = *failure;
            let failed = self.record_failure(dispatch, &record, error_ref, observed)?;
            self.family.permit = None;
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
                return Ok(AttemptResult::Interrupted);
            }
            unavailable.extend(reason.failed_provider(choice.provider));
            let error = LoopError::Invocation { invocation, reason };
            if invocations.len() == limit || !can_fallback {
                return Err(error);
            }
            previous = Some((failed, error));
            // A fallback freezes a new invocation. Apply messages and controls
            // received during the preceding transport before preparing it.
            self.session.include_queued_messages()?;
        }
    }

    fn invocation_role(
        &self,
        settings: &crate::controls::SessionSettings,
        compaction: bool,
    ) -> Result<RoleId, LoopError> {
        Ok(if compaction {
            RoleId::from(verona_context::compaction::ROLE)
        } else {
            crate::commands::scope_role(&self.session)?.unwrap_or_else(|| settings.role.clone())
        })
    }

    pub(crate) fn input_estimate(
        &self,
        request: &CanonicalRequest,
        omitted: &OmittedBlocks,
        provider: &ProviderId,
        adapter: &AdapterInfo,
        epoch_preamble: ObjectRef,
        auxiliary: bool,
    ) -> Result<InputEstimate, LoopError> {
        let estimator =
            EstimatorRegistry::default().estimator_for(&adapter.id, request.model.as_str());
        let costs = self
            .request_counts
            .measure(request, omitted, estimator.as_ref());
        let baseline = costs.total_tokens();
        let mut estimate = InputEstimate {
            provider: provider.clone(),
            model: request.model.clone(),
            family: estimator.family().clone(),
            preamble_override: if auxiliary {
                let reference = self.session.put_json(&request.preamble)?;
                Some((*reference.as_digest()).into())
            } else {
                None
            },
            baseline,
            // No observation yet. `calibrate` below replaces this with the
            // latest compatible one, if there is any.
            estimated: baseline.as_uncalibrated_billed(),
        };

        // The epoch preamble fixes the tool set and the adapter version fixes the
        // lowering. Consult the latest comparable dispatch's durable observation
        // so opening the same session in a new process gives the same prediction.
        let state = self.session.state();
        let mut previous: Vec<_> = state
            .invocations
            .records()
            .filter(|record| {
                record.input.preamble_ref == epoch_preamble
                    && record.input.adapter_id == adapter.id
                    && record.input.adapter_version == adapter.version
            })
            .filter_map(|record| {
                Some((
                    record.input.observed_through_seq,
                    *record.transport_attempts.last()?,
                    &record.input,
                ))
            })
            .collect();
        previous.sort_by_key(|(seq, reference, _)| (*seq, *reference));
        // Read newest first. A missing counter or an intervening model switch
        // must not mask an earlier observation for this provider and tokenizer.
        while let Some((_, reference, input)) = previous.pop() {
            let object = self
                .session
                .store()
                .get(reference.as_digest())
                .map_err(crate::controls::SettingsError::from)?;
            let Some(sample) = TransportAttempt::reconciliation_from(&object.bytes) else {
                continue;
            };
            let mut sent = SentEntries::of(input);
            let kept = costs.kept_tokens(|entry| sent.take(entry, state));
            if estimate.calibrate(&sample, kept) {
                break;
            }
        }
        Ok(estimate)
    }

    /// Send a tool-free auxiliary invocation without changing the context
    /// head or turning a model proposal into another operation (#274).
    /// Cancelling `owner`, the token of the tool call that asked for it, also
    /// stops the invocation.
    pub(crate) async fn send_summary(
        &mut self,
        dispatch: Dispatch,
        choice: &verona_roles::resolve::Resolution,
        provider: &RoleProvider,
        request: LoweredRequest,
        estimate: &InputEstimate,
        owner: &CancellationToken,
    ) -> Result<(EventRef, Option<ReceivedOutput>), LoopError> {
        let (observed, result) = self
            .send_owned_with_retry(
                dispatch,
                &choice.provider,
                provider,
                request,
                estimate,
                Some(owner),
            )
            .await?;
        match result {
            Ok(output) => Ok((observed, Some(output))),
            Err(failure) => {
                let at =
                    self.record_failure(dispatch, &failure.record, failure.error_ref, observed)?;
                Ok((at, None))
            }
        }
    }

    async fn send_with_retry(
        &mut self,
        dispatch: Dispatch,
        provider_id: &ProviderId,
        provider: &RoleProvider,
        request: LoweredRequest,
        estimate: &InputEstimate,
    ) -> Result<(EventRef, Result<ReceivedOutput, Box<FailedTransport>>), LoopError> {
        self.send_owned_with_retry(dispatch, provider_id, provider, request, estimate, None)
            .await
    }

    /// As [`Self::send_with_retry`]. When a tool call started the invocation,
    /// `owner` is that call's token and each attempt listens on a child of it.
    #[expect(
        clippy::unreachable,
        reason = "the schedule has one delay fewer than the policy has attempts, so the last attempt returns"
    )]
    async fn send_owned_with_retry(
        &mut self,
        mut dispatch: Dispatch,
        provider_id: &ProviderId,
        provider: &RoleProvider,
        request: LoweredRequest,
        estimate: &InputEstimate,
        owner: Option<&CancellationToken>,
    ) -> Result<(EventRef, Result<ReceivedOutput, Box<FailedTransport>>), LoopError> {
        let invocation = dispatch.invocation;
        let now = self.session.env().clock.now();
        let recovery = self.providers.recovery(provider_id, now);
        let early = matches!(&recovery, Some(change) if now < change.evidence().retry_at);
        let policy = RetryPolicy::default();
        let mut schedule = policy.schedule();
        let max_attempts = policy.attempts();
        for number in 1..=max_attempts {
            self.enter(LoopState::Streaming);
            let started = Instant::now();
            let result = self
                .stream(dispatch, request.clone(), provider_id, provider, owner)
                .await?;
            let elapsed = started.elapsed();
            self.enter(LoopState::Committing);
            let attempt = |outcome, input_reconciliation, provider_health| TransportAttempt {
                number,
                max_attempts,
                elapsed,
                input_reconciliation,
                provider_health,
                outcome,
            };
            let error = match result {
                Ok(response) => {
                    let output_ref = self.session.put_json(&response)?;
                    let outcome = TransportOutcome::Succeeded { output_ref };
                    let observed = self.observe(
                        dispatch,
                        &attempt(outcome, reconcile(estimate, &response), recovery),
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
            let outcome = TransportOutcome::failed(error_ref, decision);
            let check = record.partial.as_ref().and_then(|r| reconcile(estimate, r));
            let health = HealthChange::failed(
                &self.session,
                provider_id,
                provider,
                invocation,
                &reason,
                decision.err(),
                &record,
            );
            // The provider is still down, so a resumed session makes no other
            // early call.
            if early && health.is_some() {
                self.providers.keep_cooldowns();
            }
            // A refused request starts no cooldown, so `health` says nothing
            // about it. A fallback must not repeat output that already arrived.
            let refused = record.partial.is_none()
                && matches!(&reason, InvocationFailure::Provider(error)
                    if crate::roles::HealthFailure::refused_request(error));
            let can_fallback = health.is_some()
                || refused
                || matches!(
                    decision,
                    Err(GiveUpReason::AttemptsExhausted | GiveUpReason::RetryAfterTooLong { .. })
                )
                || matches!(reason, InvocationFailure::SearchWithdrawn);
            let observed = self.observe(dispatch, &attempt(outcome, check, health))?;
            let Ok((delay, _)) = decision else {
                let failed = FailedTransport {
                    reason,
                    record,
                    error_ref,
                    can_fallback,
                };
                return Ok((observed, Err(Box::new(failed))));
            };
            let delayed = self.steering.wait(
                &mut self.session,
                Some(invocation),
                tokio::time::sleep(delay),
            );
            if dispatch.deadline.wait(delayed).await.flatten().is_none()
                || dispatch.deadline.elapsed()
            {
                let failure = FailedTransport::stopped(&self.session, self.steering.interrupted())?;
                return Ok((observed, Err(failure)));
            }
            dispatch.intent =
                self.progress(dispatch, observed, InvocationProgress::DispatchIntended)?;
        }
        unreachable!("the schedule exhausts its backoff on the last allowed attempt")
    }

    fn observe(
        &mut self,
        dispatch: Dispatch,
        attempt: &TransportAttempt,
    ) -> Result<EventRef, LoopError> {
        let reference = self.session.put_json(attempt)?;
        let observed = self.progress(
            dispatch,
            dispatch.intent,
            InvocationProgress::DispatchAttempted {
                attempt_ref: Some(reference),
            },
        )?;
        if let Some(change) = &attempt.provider_health {
            self.providers.observe_health(change);
        }
        Ok(observed)
    }

    fn progress(
        &mut self,
        dispatch: Dispatch,
        cause: EventRef,
        progress: InvocationProgress,
    ) -> Result<EventRef, LoopError> {
        let id = self.session.next_id();
        let row = EventDraft::new(
            id,
            ActorRef::Harness,
            Payload::InvocationDispatched(InvocationProgressed {
                invocation_id: dispatch.invocation,
                progress,
            }),
        )
        .caused_by(cause)
        .attributed(self.attribution(dispatch.invocation, dispatch.operation)?);
        self.session.commit(vec![row])?;
        Ok(self.session.event_ref(id))
    }
}

/// The local margin is five percent of reported input, with a 16-token
/// allowance for small prompts. Missing uncached input is unknown.
fn reconcile(estimate: &InputEstimate, response: &DecodedResponse) -> Option<Reconciliation> {
    response.usage.input_tokens?;
    let input = response.usage.total_input_tokens();
    Some(estimate.reconcile(input, BilledTokens::new((input.get() / 20).max(16))))
}

#[cfg(test)]
mod tests;
