//! Schema-constrained final responses and bounded corrections (#259).
//!
//! Install an [`OutputContract`] on [`LoopConfig`](crate::loop::LoopConfig). A completed
//! turn returns its validated JSON value through [`RunOutcome`](crate::loop::RunOutcome).
//! An engine starts its child sessions with that configuration too. To leave them out, use
//! [`EngineBuilder::output_contract`](crate::api::EngineBuilder::output_contract).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use verona_content::{
    block::ContentBlock,
    item::{Item, Role},
};
use verona_model::{
    apply::Payload,
    entry::EntryBody,
    id::InvocationId,
    refs::{ActorRef, EventRef, SourceRef},
    transition::{Append, NewEntry, append},
};
use verona_provider::{
    event::DecodedResponse,
    request::{PreambleSource, SystemBlock},
};
use verona_tools::{schema::SchemaError, validate::CompiledSchema};

use crate::{
    r#loop::{AgentLoop, LoopError},
    session::EventDraft,
};
use verona_types::error::ErrorChain;

/// A final response must be a single JSON value satisfying the original schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputContract {
    /// A self-contained JSON Schema. Local references are supported.
    pub schema: Value,
    /// Maximum correction requests per turn, also subject to the loop's overall iteration guard.
    pub max_retries: u8,
}

impl OutputContract {
    /// Construct a contract with two correction requests per turn.
    #[must_use]
    pub fn new(schema: Value) -> Self {
        Self {
            schema,
            max_retries: 2,
        }
    }

    /// Compile the schema, resolving references locally.
    ///
    /// # Errors
    ///
    /// Returns [`OutputError::Schema`] if the schema is invalid.
    pub fn compile(&self) -> Result<CompiledSchema, OutputError> {
        Ok(CompiledSchema::compile(&self.schema)?)
    }

    pub(crate) fn instruction(&self) -> SystemBlock {
        SystemBlock::new(
            PreambleSource::Block("output-contract"),
            format!(
                "Your final response must be one JSON value matching this JSON Schema. Return only JSON. Use tools normally before the final response.\n{}",
                self.schema
            ),
        )
    }
}

/// An invalid schema or an answer that could not satisfy it.
#[derive(Debug, thiserror::Error)]
pub enum OutputError {
    /// The requested JSON Schema could not be compiled.
    #[error("invalid output schema")]
    Schema(#[from] SchemaError),
    /// The response was malformed or failed a schema constraint.
    #[error("final response does not satisfy the output contract: {0}")]
    Mismatch(String),
}

pub(crate) fn validate(
    schema: &CompiledSchema,
    response: &DecodedResponse,
) -> Result<Value, OutputError> {
    let text: String = response
        .blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect();
    let value: Value = serde_json::from_str(&text)
        .map_err(|error| OutputError::Mismatch(format!("invalid JSON: {error}")))?;
    schema.validate(&value).map_err(|errors| {
        let details = errors
            .issues()
            .iter()
            .map(|issue| format!("result{}: {}", issue.pointer, issue.message))
            .collect::<Vec<_>>()
            .join("\n");
        OutputError::Mismatch(details)
    })?;
    Ok(value)
}

impl AgentLoop {
    pub(crate) fn request_correction(
        &mut self,
        invocation_id: InvocationId,
        cause: EventRef,
        error: &OutputError,
    ) -> Result<(), LoopError> {
        let attribution = self.attribution(invocation_id, None)?;
        let session = &mut self.session;
        let content = Item::text(
            Role::User,
            format!(
                "{}\nReturn a corrected final JSON value matching the output schema.",
                ErrorChain::new(error)
            ),
        );
        let id = session.next_id();
        let transition = append(
            session.state(),
            Append {
                expected_head: session.state().head_revision_id,
                revision_id: session.next_id(),
                added: vec![NewEntry::new(
                    session.next_id(),
                    EntryBody::Content {
                        content_ref: session.put_json(&content)?,
                        source_refs: vec![SourceRef::Invocation { invocation_id }],
                        origin_attempt_id: attribution.attempt_id,
                        protocol_group_id: None,
                    },
                )],
                defined_by: session.event_ref(id),
            },
        )?;
        session.commit(vec![
            EventDraft::new(
                id,
                ActorRef::Harness,
                Payload::ContextTransitionCommitted(Box::new(transition)),
            )
            .caused_by(cause)
            .attributed(attribution),
        ])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn split_json_recovers_the_exact_value_and_rejects_trailing_documents(
            text in ".*", count in any::<i64>(), flag in any::<bool>(), split in any::<usize>(),
        ) {
            let data = serde_json::json!({"text":text,"count":count,"flag":flag});
            let encoded = data.to_string();
            let boundary = encoded.char_indices().map(|(byte,_)| byte).chain(std::iter::once(encoded.len()))
                .collect::<Vec<_>>();
            let (left,right) = encoded.split_at(boundary[split % boundary.len()]);
            let schema = CompiledSchema::compile(&serde_json::json!({"type":"object","required":["text","count","flag"]})).unwrap();
            let mut response = DecodedResponse { blocks: vec![ContentBlock::text(left),ContentBlock::text(right)], ..Default::default() };
            prop_assert_eq!(validate(&schema,&response).unwrap(),data);
            response.blocks.push(ContentBlock::text(" null"));
            prop_assert!(validate(&schema,&response).is_err());
        }
    }
}
