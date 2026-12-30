//! Drive one isolated interpreter up to its next host boundary (#210).

use monty_pool::{
    Checkout, Pool, PoolConfig, PoolError, ReplConfig, ResumeValue, TurnEvent, on_print_sync,
};
use monty_proto::pb;
use monty_types::{ExcType, MontyObject, ResourceLimits};
use std::{thread, time::Duration};

use super::{
    Call, Limits, MontyRuntime, Paused, Resource, Result, RuntimeError, State, Step, values::Budget,
};

pub(super) enum Input<'a> {
    Source(&'a str),
    Dump(Vec<u8>),
}

fn failed(err: impl std::fmt::Display) -> RuntimeError {
    RuntimeError::Script(format!("Monty worker failed: {err}"))
}

fn error(err: PoolError) -> RuntimeError {
    match err {
        PoolError::Timeout { .. } | PoolError::CpuLimit { .. } => {
            RuntimeError::Limit(Resource::Time)
        }
        PoolError::Runtime(err) => match err.exc_type() {
            ExcType::TimeoutError => RuntimeError::Limit(Resource::Time),
            ExcType::MemoryError => RuntimeError::Limit(Resource::Memory),
            ExcType::RecursionError => RuntimeError::Limit(Resource::Recursion),
            _ => RuntimeError::Script(format!(
                "{err}\nUse Monty's Python subset and await named host calls, e.g. await read(path='a.txt')."
            )),
        },
        PoolError::Typing(message) => RuntimeError::Script(message),
        other => failed(other),
    }
}

// The Runtime trait is synchronous, including in callers already inside a
// Tokio runtime. Keep all process I/O and teardown on a separate runtime.
#[expect(
    clippy::map_err_ignore,
    reason = "the join error is the panic's payload, which the panic hook has reported"
)]
fn isolated<T: Send>(task: impl Future<Output = Result<T>> + Send) -> Result<T> {
    thread::scope(|scope| {
        thread::Builder::new()
            .spawn_scoped(scope, move || {
                let executor = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(1)
                    .enable_all()
                    .build()
                    .map_err(failed)?;
                executor.block_on(task)
            })
            .map_err(failed)?
            .join()
            .map_err(|_| failed("worker driver stopped"))?
    })
}

async fn open(runtime: &MontyRuntime, limits: Limits) -> Result<(Pool, Checkout)> {
    let declarations = runtime.stubs.as_ref().map(|stubs| stubs.declarations());
    if declarations
        .as_ref()
        .is_some_and(|s| s.len() > limits.memory_bytes)
    {
        return Err(RuntimeError::Limit(Resource::Memory));
    }
    let mut config = PoolConfig::subprocess(&runtime.executable);
    config.min_processes = 0;
    config.max_processes = 1;
    config.request_timeout = Some(limits.execution_time.saturating_add(Duration::from_secs(2)));
    config.max_decode_bytes = limits.memory_bytes;
    let pool = Pool::new(config).await.map_err(error)?;
    let repl = ReplConfig {
        type_check: declarations.is_some(),
        type_check_stubs: declarations,
        limits: Some(ResourceLimits {
            max_memory: Some(limits.memory_bytes),
            max_feed_duration: Some(limits.execution_time),
            max_recursion_depth: limits.recursion_depth,
            // The protocol also counts name lookups and waits. Enforce
            // Verona's host-call limit separately when collecting calls.
            max_suspensions: limits
                .host_calls
                .saturating_mul(3)
                .max(monty_types::DEFAULT_MAX_SUSPENSIONS),
            max_total_sleep: Some(Duration::ZERO),
            ..ResourceLimits::default()
        }),
        ..ReplConfig::default()
    };
    let session = pool.checkout(&repl).await.map_err(error)?;
    Ok((pool, session))
}

pub(super) fn run(runtime: &MontyRuntime, state: State, input: Input<'_>) -> Result<Step> {
    isolated(async {
        let (pool, mut session) = open(runtime, state.limits).await?;
        let result = drive(runtime, &mut session, state, input).await;
        session.terminate().await;
        pool.close().await;
        result
    })
}

// A typed Checkout::restore hides the execution clock in the worker's reply.
// A dedicated, load-only checkout exposes it without answering a host call.
// Only authenticated dumps reach this boundary. Keep it separate from all
// typed operations as required by Checkout::turn_raw.
pub(super) fn check_time(runtime: &MontyRuntime, state: &State, bytes: Vec<u8>) -> Result<Vec<u8>> {
    isolated(async {
        let (pool, mut session) = open(runtime, state.limits).await?;
        let request = pb::ClientRequest {
            kind: Some(pb::client_request::Kind::Load(pb::Load {
                state: bytes.into(),
            })),
            ..pb::ClientRequest::default()
        };
        let mut discard =
            |_: &pb::WorkerEvent| -> monty_pool::PrintFuture { Box::pin(std::future::ready(())) };
        let event = session.turn_raw(&request, &mut discard).await;
        session.terminate().await;
        pool.close().await;
        let event = event.map_err(error)?;
        if u128::from(event.feed_execution_micros) >= state.limits.execution_time.as_micros() {
            return Err(RuntimeError::Limit(Resource::Time));
        }
        let Some(pb::worker_event::Kind::ResolveFutures(waiting)) = event.kind else {
            return Err(RuntimeError::InvalidSnapshot);
        };
        verify(
            &mut waiting.pending_call_ids.into_inner(),
            state
                .pending
                .iter()
                .map(|call| call.id)
                .chain(state.answers.iter().map(|(id, _)| *id)),
        )?;
        let Some(pb::client_request::Kind::Load(load)) = request.kind else {
            return Err(RuntimeError::InvalidSnapshot);
        };
        Ok(load.state.into_inner())
    })
}

fn verify(ids: &mut [u32], expected: impl Iterator<Item = u32>) -> Result<()> {
    let mut expected = expected.collect::<Vec<_>>();
    ids.sort_unstable();
    expected.sort_unstable();
    if ids.is_empty() || ids != expected {
        return Err(RuntimeError::InvalidSnapshot);
    }
    Ok(())
}

// Only answer the exact futures rediscovered in the authenticated dump.
async fn resume(session: &mut Checkout, state: &mut State, bytes: Vec<u8>) -> Result<TurnEvent> {
    let mut discard = on_print_sync(|_, _| {});
    let mut budget = Budget(state.limits.memory_bytes);
    let (
        Some(TurnEvent::ResolveFutures {
            mut pending_call_ids,
            ..
        }),
        _,
    ) = session
        .restore(bytes, vec![], &mut discard)
        .await
        .map_err(error)?
    else {
        return Err(RuntimeError::InvalidSnapshot);
    };
    verify(
        &mut pending_call_ids,
        state.answers.iter().map(|(id, _)| *id),
    )?;
    let results = state
        .answers
        .drain(..)
        .map(|(id, reply)| Ok((id, budget.reply(&reply)?)))
        .collect::<Result<Vec<_>>>()?;
    session
        .resume_futures(results, &mut discard)
        .await
        .map_err(error)
}

async fn drive(
    runtime: &MontyRuntime,
    session: &mut Checkout,
    mut state: State,
    input: Input<'_>,
) -> Result<Step> {
    let mut discard = on_print_sync(|_, _| {});
    let mut event = match input {
        Input::Source(source) => session
            .feed(source, vec![], vec![], false, &mut discard)
            .await
            .map_err(error)?,
        Input::Dump(bytes) => resume(session, &mut state, bytes).await?,
    };
    let mut budget = Budget(state.limits.memory_bytes);
    loop {
        event = match event {
            TurnEvent::NameLookup {
                name,
                object_id: None,
                ..
            } => {
                // An unknown name is only a proposed host function. The
                // runtime has no access to the registry or permission engine.
                session
                    .resume_name_lookup(MontyObject::async_function(name, None), &mut discard)
                    .await
            }
            TurnEvent::FunctionCall {
                function_name,
                args,
                call_id,
                object_id: None,
                ..
            } => {
                if state.issued >= state.limits.host_calls {
                    return Err(RuntimeError::Limit(Resource::HostCalls));
                }
                state.issued += 1;
                budget.charge(function_name.len().saturating_add(size_of::<Call>()))?;
                let arguments = budget.arguments(&args)?;
                let name = match &runtime.stubs {
                    Some(stubs) => stubs.checked_name(&function_name, &arguments)?.clone(),
                    None => function_name.into(),
                };
                state.pending.push_back(Call {
                    id: call_id,
                    name,
                    arguments,
                });
                // Register a future without invoking anything. Continue only
                // to discover other calls the script can issue concurrently.
                session.resume(ResumeValue::Future, &mut discard).await
            }
            TurnEvent::ResolveFutures {
                mut pending_call_ids,
                ..
            } => {
                verify(
                    &mut pending_call_ids,
                    state.pending.iter().map(|call| call.id),
                )?;
                state.retained = state.limits.memory_bytes - budget.0;
                let dump = session.dump().await.map_err(error)?;
                state.check(dump.len())?;
                return Ok(Step::Suspended(Box::new(Paused {
                    runtime: runtime.clone(),
                    state,
                    dump,
                })));
            }
            TurnEvent::Complete(value) => {
                if !state.pending.is_empty() {
                    return Err(RuntimeError::Script(
                        "await all calls; use await asyncio.gather(...) for parallel calls".into(),
                    ));
                }
                return Ok(Step::Complete(budget.decode(value.as_ref(), 0)?));
            }
            TurnEvent::OsCall { .. }
            | TurnEvent::NameLookup { .. }
            | TurnEvent::FunctionCall { .. } => {
                return Err(RuntimeError::Script(
                    "OS and object access is unavailable; await a named host function".into(),
                ));
            }
        }
        .map_err(error)?;
    }
}
