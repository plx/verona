//! The bounded model-facing reader for #111's spilled output.

use std::num::NonZeroU64;
use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use verona_context::spill::{ReadWindow, SpillHandle, Spiller};
use verona_provider::request::{PreambleSource, ToolDefinition};
use verona_tools::context::{EnvironmentHandle, ToolContext};
use verona_tools::meta::ToolMeta;
use verona_tools::registry::{RegistryError, ToolOrigin};
use verona_tools::result::{ToolError, ToolResult};
use verona_tools::tool::Tool;

use crate::r#loop::LoopSetup;
use crate::session::Session;
use verona_store::objects::{Digest, ObjectError};
use verona_types::error::ErrorChain;

pub(super) const NAME: &str = "read_spill";
const PAGE_BYTES: u64 = 32 * 1024;
const SOURCE: PreambleSource<'static> = PreambleSource::Builtin("read_spill");

pub(super) fn advertised(setup: &LoopSetup) -> bool {
    setup
        .preamble
        .base
        .tools
        .iter()
        .any(|t| t.source.as_preamble() == Some(SOURCE) && t.spec.name() == NAME)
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
            || setup.tools.contains(NAME)
            || setup
                .preamble
                .base
                .tools
                .iter()
                .any(|t| t.spec.name() == NAME)
        {
            return Ok(());
        }
        setup.preamble.base.tools.push(ToolDefinition::function(
            SOURCE,
            NAME,
            Reader.description(),
            Reader.input_schema(),
        ));
    }
    let tools = Arc::make_mut(&mut setup.tools);
    tools.unregister(NAME);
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
        let object = session
            .store()
            .get(&Digest::from_bytes(*reference.digest()))?;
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

struct Reader;

#[async_trait]
impl Tool for Reader {
    fn name(&self) -> &'static str {
        NAME
    }
    fn description(&self) -> &'static str {
        "Read a bounded UTF-8 page from a spill: handle in a tool result. Supply a byte offset (zero for the beginning) and a positive length. Each page contains up to 32 KiB. To continue, advance the offset by the byte length of the returned text."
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
        let access = ctx.environment_as::<Access>().map_err(|_| {
            ToolError::permission_denied("This session has no spilled output with that handle.")
        })?;
        if args.handle != access.handle {
            return Err(ToolError::permission_denied(
                "The handle does not match this call.",
            ));
        }
        let page = access
            .spiller
            .read(
                &args.handle,
                ReadWindow::Bytes {
                    offset: args.offset,
                    len: args.length.get().min(PAGE_BYTES),
                },
            )
            .map_err(|e| ToolError::failed(ErrorChain::new(&e).to_string()))?;
        Ok(ToolResult::text(page.text))
    }
}
