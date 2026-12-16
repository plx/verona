//! Frozen user attachments and harness-authored notice receipts (#260).

use crate::session::{Session, SessionError};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use verona_content::{
    block::{ContentBlock, ImageBlock, MediaSource},
    item::Item,
};
use verona_exec::env::Environment;
use verona_model::{
    entry::EntryBody,
    id::{ObjectRef, OperationId},
    refs::{ActorRef, SourceRef},
    state::InboxProjection,
};
use verona_prompt::{
    attachments::{Attachment, AttachmentLimits, AttachmentResolver},
    notices::{Notice, notice_registry},
    template::TemplateRef,
};
use verona_protocol::{
    command::InputPart,
    event::{ErrorInfo, ErrorKind},
};
use verona_store::objects::Digest;

/// Resolve the content from a recorded user receipt, even after a carry.
/// Notices and peer messages can also be rendered in the user role (#665, #666).
pub(crate) fn user_message_content(inbox: &InboxProjection, body: &EntryBody) -> Option<ObjectRef> {
    let EntryBody::Content {
        content_ref,
        source_refs,
        ..
    } = body
    else {
        return None;
    };
    source_refs.iter().find_map(|source| {
        let SourceRef::Message { message_id } = source else {
            return None;
        };
        // A derived note can cite a receipt without carrying its original content.
        let received = &inbox.get(*message_id)?.received;
        (received.from == ActorRef::User && received.content_ref == *content_ref)
            .then_some(*content_ref)
    })
}

/// Additional metadata in the immutable message item. Earlier items contain
/// only `role` and `content`, which still decode identically.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct InputMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) hook_operation_id: Option<OperationId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) input_sources: Vec<ObjectRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) budget_notice: Option<crate::budgets::BudgetStop>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) submitted_parts: Option<Vec<InputPart>>,
}

#[derive(Debug)]
pub(crate) struct Incoming {
    pub(crate) actor: ActorRef,
    pub(crate) hook_operation_id: Option<OperationId>,
    pub(crate) item: Item,
    attachments: Vec<Attachment>,
    submitted_parts: Option<Vec<InputPart>>,
    notice: Option<NoticeSource>,
    pub(crate) budget_notice: Option<crate::budgets::BudgetStop>,
}

#[derive(Debug, Serialize)]
struct NoticeSource {
    notice: Notice,
    template: TemplateRef,
    dependencies: Vec<TemplateRef>,
}

impl Incoming {
    pub(crate) fn plain(item: Item) -> Self {
        Self {
            actor: ActorRef::User,
            hook_operation_id: None,
            item,
            attachments: vec![],
            submitted_parts: None,
            notice: None,
            budget_notice: None,
        }
    }

    pub(crate) async fn user(
        parts: Vec<InputPart>,
        env: Option<&Arc<dyn Environment>>,
    ) -> Result<Self, ErrorInfo> {
        let invalid = |e: String| ErrorInfo::new(ErrorKind::InvalidCommand, e);
        let mut blocks = Vec::new();
        let mut attachments = Vec::new();
        let mut resolver = None;
        for part in &parts {
            match part {
                InputPart::Text { text } => blocks.push(ContentBlock::text(text)),
                InputPart::Image { media_type, data } => {
                    // A part reads leniently so that recorded parts still
                    // load, but a new one must name a valid media type.
                    media_type.validate().map_err(|e| invalid(e.to_string()))?;
                    blocks.push(ContentBlock::Image(ImageBlock {
                        source: MediaSource::Base64 {
                            media_type: media_type.clone(),
                            data: data.clone(),
                        },
                    }));
                }
                InputPart::Attachment { reference } => {
                    let env = env.ok_or_else(|| {
                        invalid(
                            "attachment resolution requires a session execution environment".into(),
                        )
                    })?;
                    let mention = reference.parse().map_err(
                        |e: verona_prompt::attachments::AttachmentError| invalid(e.to_string()),
                    )?;
                    let resolver = match &mut resolver {
                        Some(r) => r,
                        empty => empty.insert(
                            AttachmentResolver::new(env.as_ref(), AttachmentLimits::default())
                                .map_err(|e| invalid(e.to_string()))?,
                        ),
                    };
                    let attachment = resolver
                        .resolve(&mention)
                        .await
                        .map_err(|e| invalid(e.to_string()))?;
                    blocks.extend(attachment.blocks.iter().cloned());
                    attachments.push(attachment);
                }
                _ => return Err(invalid("unsupported input part".into())),
            }
        }
        let mut incoming = Self::plain(Item::user(blocks));
        if !attachments.is_empty() {
            incoming.attachments = attachments;
            incoming.submitted_parts = Some(parts);
        }
        Ok(incoming)
    }

    pub(crate) fn notice(notice: Notice) -> Result<Self, verona_prompt::template::TemplateError> {
        let registry = notice_registry()?;
        let rendered = notice.render(&registry)?;
        Ok(Self {
            actor: rendered.actor,
            hook_operation_id: None,
            item: rendered.item,
            attachments: Vec::new(),
            submitted_parts: None,
            budget_notice: None,
            notice: Some(NoticeSource {
                notice,
                template: rendered.template,
                dependencies: rendered.dependencies,
            }),
        })
    }

    pub(crate) fn freeze(&self, s: &Session) -> Result<ObjectRef, SessionError> {
        #[derive(Serialize)]
        struct Record<'a> {
            #[serde(flatten)]
            item: &'a Item,
            #[serde(flatten)]
            metadata: InputMetadata,
        }
        let mut sources: Vec<_> = self
            .attachments
            .iter()
            .map(|a| s.put_json(a))
            .collect::<Result<_, _>>()?;
        if let Some(notice) = &self.notice {
            sources.push(s.put_json(notice)?);
        }
        if sources.is_empty() && self.hook_operation_id.is_none() {
            return s.put_json(&self.item);
        }
        s.put_json(&Record {
            item: &self.item,
            metadata: InputMetadata {
                hook_operation_id: self.hook_operation_id,
                input_sources: sources,
                budget_notice: self.budget_notice.clone(),
                submitted_parts: self.submitted_parts.clone(),
            },
        })
    }
}

pub(crate) fn metadata(s: &Session, object: ObjectRef) -> Result<InputMetadata, SessionError> {
    let stored = s.store().get(&Digest::from_bytes(*object.digest()))?;
    serde_json::from_slice(&stored.bytes)
        .map_err(|source| SessionError::InputObject { object, source })
}

pub(crate) fn ready_for_notice(s: &Session) -> Result<bool, SessionError> {
    if s.state()
        .invocations
        .records()
        .any(|r| crate::r#loop::is_active(r.status))
    {
        return Ok(false);
    }
    let Some(path) = s.state().context.head() else {
        return Ok(true);
    };
    let items = crate::prepare::sequence::materialize(
        &path.entries(),
        path.epoch_id(),
        &crate::r#loop::StoreMaterializer::new(s.store()).with_state(s.state()),
    )
    .map_err(|(entry, source)| SessionError::NoticeHistory { entry, source })?;
    Ok(verona_prompt::notices::ready_at_tail(
        false,
        items.iter().flatten().map(|i| &i.request.item),
    ))
}
