//! The bounded model-facing reader for #111's spilled output (#1017).

use std::num::NonZeroU64;
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use verona_context::spill::{EvidenceError, ReadWindow, Spiller};
use verona_model::{id::OperationId, operation::OperationState};
use verona_provider::request::{PreambleSource, ToolDefinition};
use verona_store::objects::ObjectStore;
use verona_tokens::heuristic::HeuristicEstimator;
use verona_tools::context::{EnvironmentHandle, ToolContext};
use verona_tools::meta::ToolMeta;
use verona_tools::registry::{RegistryError, ToolOrigin};
use verona_tools::result::NativeResult;
use verona_tools::result::{ToolError, ToolResult};
use verona_tools::tool::Tool;
use verona_types::{BuiltinTool, ByteSize, SpillHandle};

use crate::api::{ApiError, SessionReader, blocking};
use crate::r#loop::LoopSetup;
use crate::prepare::views::{DisplayPlan, HISTORICAL_PREFIX, NativePresentation, ResultView};
use crate::session::Session;
use verona_store::objects::ObjectError;
use verona_types::error::ErrorChain;

const PAGE_BYTES: usize = 32 * 1024;
const SOURCE: PreambleSource<'static> = PreambleSource::Builtin(BuiltinTool::ReadSpill.name());

pub(super) fn advertised(setup: &LoopSetup) -> bool {
    setup.preamble.base.tools.iter().any(|t| {
        t.source.as_preamble() == Some(SOURCE) && t.spec.name() == BuiltinTool::ReadSpill.name()
    })
}

/// Freeze a reader into new tool-using epochs. Existing epochs retain their
/// preamble, and continue to receive complete results if they have no reader.
pub(crate) fn install_spill_reader(
    setup: &mut LoopSetup,
    new_epoch: bool,
) -> Result<(), RegistryError> {
    if !advertised(setup) {
        if !new_epoch
            || setup.tools.is_empty()
            || setup.tools.contains(BuiltinTool::ReadSpill.name())
            || setup
                .preamble
                .base
                .tools
                .iter()
                .any(|t| t.spec.name() == BuiltinTool::ReadSpill.name())
        {
            return Ok(());
        }
        setup.preamble.base.tools.push(ToolDefinition::function(
            SOURCE,
            BuiltinTool::ReadSpill.name(),
            Reader.description(),
            Reader.input_schema(),
        ));
    }
    let tools = Arc::make_mut(&mut setup.tools);
    tools.unregister(BuiltinTool::ReadSpill.name());
    tools.register(ToolOrigin::Builtin, Arc::new(Reader))?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    handle: SpillHandle,
    offset: u64,
    length: NonZeroU64,
}

#[derive(Deserialize)]
struct RecordedOutput {
    truncation: Option<Handle>,
}

#[derive(Deserialize)]
struct Handle {
    handle: SpillHandle,
}

struct Access {
    spiller: Spiller,
    handle: SpillHandle,
}

/// Only a handle recorded as truncated output of this session grants access.
/// The object store also holds prompts and requests and may serve other sessions.
pub(super) fn access(
    session: &Session,
    args: &Value,
    spiller: &Spiller,
) -> Result<Option<EnvironmentHandle>, ObjectError> {
    let Ok(args) = serde_json::from_value::<Args>(args.clone()) else {
        return Ok(None);
    };
    for reference in session
        .state()
        .operations
        .records()
        .filter_map(|op| op.result_ref)
    {
        // Other operation families can have differently shaped results.
        let object = session.store().get(reference.as_digest())?;
        if let Ok(record) = serde_json::from_slice::<RecordedOutput>(&object.bytes)
            && record.truncation.is_some_and(|t| t.handle == args.handle)
        {
            return Ok(Some(EnvironmentHandle::new(Access {
                spiller: spiller.clone(),
                handle: args.handle,
            })));
        }
    }
    Ok(None)
}

/// A new presentation of immutable evidence. The text may contain private
/// session data. It has no authority and is never appended to the transcript.
#[derive(Clone, PartialEq, Eq)]
pub struct HistoricalResult {
    /// The original operation.
    pub operation_id: OperationId,
    /// The independently bounded display, labeled historical.
    pub text: String,
    /// Facts about this rendering only.
    pub presentation: NativePresentation,
}

impl std::fmt::Debug for HistoricalResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HistoricalResult")
            .field("operation_id", &self.operation_id)
            .field("text_bytes", &self.text.len())
            .finish_non_exhaustive()
    }
}

/// Failure of an authorized historical evidence lookup.
#[derive(Debug, thiserror::Error)]
pub enum InspectionError {
    /// The host declined access before the lookup.
    #[error("the requested result cannot be inspected")]
    Refused,
    /// The session has no completed native operation with that result.
    #[error("no matching completed native result is available")]
    Unavailable,
    /// The current display limit cannot even hold the historical label.
    #[error("the display limit is too small to identify a historical result")]
    DisplayLimit,
    /// A journal entry or result object could not be read.
    #[error(transparent)]
    Read(#[from] ApiError),
    /// Evidence is incomplete, damaged or incompatible with this view.
    #[error(transparent)]
    Evidence(#[from] EvidenceError),
}

pub(crate) fn historical(
    reader: &SessionReader,
    objects: Arc<dyn ObjectStore>,
    operation: OperationId,
    selector: ResultView<'_>,
    scheduler: &super::SchedulerConfig,
) -> Result<HistoricalResult, InspectionError> {
    #[derive(Deserialize)]
    struct Receipt {
        native: Option<NativeResult>,
        decision: Option<super::RecordedDecision>,
    }

    // No model-provided handle can enter this lookup. Only follow the
    // settled operation's own result in the requesting session.
    let state = reader.state()?;
    let reference = state
        .operations
        .get(operation)
        .filter(|op| op.session_id == reader.id() && op.state == OperationState::Completed)
        .and_then(|op| op.result_ref)
        .ok_or(InspectionError::Unavailable)?;
    let object = reader.object(reference)?;
    let receipt: Receipt = serde_json::from_slice(&object.bytes).map_err(|error| {
        // Decoding errors can echo a private value. Keep only its location.
        ApiError::Json(serde::de::Error::custom(format_args!(
            "invalid operation result at line {} column {}",
            error.line(),
            error.column()
        )))
    })?;
    let result = receipt
        .native
        .filter(|result| result.operation_id == operation)
        .ok_or(InspectionError::Unavailable)?;
    let decision = receipt
        .decision
        .filter(|decision| decision.effect != super::Effect::Deny)
        .ok_or(InspectionError::Unavailable)?;
    let spiller = Spiller::new(
        objects,
        Arc::new(HeuristicEstimator::default()),
        scheduler.spill.clone(),
    );
    let value = spiller.read_evidence(&result, selector.input())?;
    // Credentials may have changed since capture. Check before a renderer
    // can transform the original text, for example by escaping attributes.
    if super::redact::restricted(&scheduler.secrets, &value) {
        return Err(InspectionError::Refused);
    }
    let (text, presentation) =
        DisplayPlan::historical(&decision.tool, selector, scheduler, &spiller)
            .present(&result, value);
    if !text.starts_with(HISTORICAL_PREFIX) {
        return Err(InspectionError::DisplayLimit);
    }
    Ok(HistoricalResult {
        operation_id: operation,
        text,
        presentation,
    })
}

fn failed(error: &dyn std::error::Error) -> ToolError {
    ToolError::failed(ErrorChain::new(error).to_string())
}

struct Reader;

#[async_trait]
impl Tool for Reader {
    fn name(&self) -> &'static str {
        BuiltinTool::ReadSpill.name()
    }
    fn description(&self) -> &'static str {
        static DESCRIPTION: LazyLock<String> = LazyLock::new(|| {
            format!(
                "Read a page from a spill handle in this session's tool results. Supply a zero-based \
                 byte offset on a UTF-8 character boundary and a positive byte length. Pages contain \
                 whole characters up to {}. Advance by the byte length of the returned text. An empty \
                 page means end of output.",
                ByteSize::from_len(PAGE_BYTES)
            )
        });
        &DESCRIPTION
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object","properties":{
            "handle":{"type":"string","pattern":"^spill:[0-9a-f]{64}$"},
            "offset":{"type":"integer","minimum":0},
            "length":{"type":"integer","minimum":1}
        },"required":["handle","offset","length"],"additionalProperties":false})
    }
    fn meta(&self) -> ToolMeta {
        ToolMeta::read_only()
    }
    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        let args: Args = serde_json::from_value(args)
            .map_err(|e| ToolError::invalid_arguments(e.to_string()))?;
        #[expect(
            clippy::map_err_ignore,
            reason = "the error names Rust types of the harness, which tell the model nothing"
        )]
        let access = ctx.environment_as::<Access>().map_err(|_| {
            ToolError::permission_denied("This session has no spilled output with that handle.")
        })?;
        if args.handle != access.handle {
            return Err(ToolError::permission_denied(
                "The handle does not match this call.",
            ));
        }
        // A read resolves the whole spilled object, however short the page is.
        let window = ReadWindow::Bytes {
            offset: args.offset,
            len: args.length.get().min(ByteSize::from_len(PAGE_BYTES).get()),
        };
        let (spiller, handle) = (access.spiller.clone(), args.handle);
        let read = blocking::run("the spill read", move || spiller.read(&handle, window));
        let page = tokio::select! {
            biased;
            page = read => page.map_err(|e| failed(&e))?.map_err(|e| failed(&e))?,
            // The read cannot be stopped. It changes nothing, so leave it.
            () = ctx.cancellation().cancelled() => return Err(ToolError::Cancelled),
        };
        // A start past EOF also moves back, but returns an empty page.
        if args.offset < page.total.bytes && args.offset != page.offset {
            return Err(ToolError::invalid_arguments(format!(
                "offset {} is inside a UTF-8 character. Please use offset {}.",
                args.offset, page.offset
            )));
        }
        // A byte window can round its end up. Leave a character crossing
        // the page ceiling for the next call at the returned byte count.
        let mut text = page.text;
        text.truncate(text.floor_char_boundary(PAGE_BYTES));
        Ok(ToolResult::text(text))
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Mutex, time::Duration};

    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;
    use verona_context::spill::SpillPolicy;
    use verona_store::objects::{MemoryObjectStore, Object, ObjectMeta, PutOutcome};
    use verona_tools::context::test_operation_id;
    use verona_types::{Blake3Digest, MediaType};

    use super::*;

    /// A store whose reads wait for the test, as a slow disk's would.
    struct HeldStore {
        objects: MemoryObjectStore,
        reading: mpsc::UnboundedSender<()>,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl HeldStore {
        /// Tells the test that a read has begun, then waits for its release.
        fn hold(&self) {
            self.reading.send(()).unwrap();
            let release = self.release.lock().unwrap();
            release.recv_timeout(Duration::from_secs(10)).unwrap();
        }
    }

    impl ObjectStore for HeldStore {
        fn put(&self, media_type: &MediaType, bytes: &[u8]) -> Result<PutOutcome, ObjectError> {
            self.objects.put(media_type, bytes)
        }
        fn get(&self, digest: &Blake3Digest) -> Result<Object, ObjectError> {
            self.hold();
            self.objects.get(digest)
        }
        fn meta(&self, digest: &Blake3Digest) -> Result<ObjectMeta, ObjectError> {
            self.objects.meta(digest)
        }
        fn exists(&self, digest: &Blake3Digest) -> Result<bool, ObjectError> {
            self.objects.exists(digest)
        }
    }

    /// Starts a read of `spilled output` and drives it until the store is
    /// reading. `then` runs on the test's only thread while that read is held.
    /// It gets the sender that ends the read. Returns the call's result.
    async fn held_read(
        cancel: CancellationToken,
        then: impl FnOnce(std::sync::mpsc::Sender<()>),
    ) -> Result<ToolResult, ToolError> {
        let (reading, mut read) = mpsc::unbounded_channel();
        let (release, held) = std::sync::mpsc::channel();
        let store = HeldStore {
            objects: MemoryObjectStore::new(),
            reading,
            release: Mutex::new(held),
        };
        let stored = store.put(&MediaType::TEXT_UTF8, b"spilled output").unwrap();
        let handle = SpillHandle::from_digest(stored.meta.digest);
        let spiller = Spiller::new(
            Arc::new(store),
            Arc::new(HeuristicEstimator::new()),
            SpillPolicy::default(),
        );
        let ctx = ToolContext::new(test_operation_id(1))
            .with_environment(EnvironmentHandle::new(Access { spiller, handle }))
            .with_cancellation(cancel);
        let mut call = Reader.call(&ctx, json!({"handle":handle,"offset":8,"length":6}));
        tokio::select! {
            biased;
            started = read.recv() => started.unwrap(),
            ended = &mut call => panic!("the call ended before its read: {ended:?}"),
        }
        then(release);
        call.await
    }

    #[tokio::test]
    async fn a_slow_read_leaves_the_worker_free() {
        let page = held_read(CancellationToken::new(), |release| {
            release.send(()).unwrap();
        });
        assert_eq!(page.await.unwrap().joined_text(), "output");
    }

    #[tokio::test]
    async fn cancelling_a_call_does_not_wait_for_a_slow_read() {
        let cancel = CancellationToken::new();
        let mut held = None;
        let result = held_read(cancel.clone(), |release| {
            cancel.cancel();
            held = Some(release);
        });
        assert!(matches!(result.await, Err(ToolError::Cancelled)));
        held.unwrap().send(()).unwrap();
    }
}
