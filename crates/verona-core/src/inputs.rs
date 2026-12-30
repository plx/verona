//! Frozen user attachments, harness notices and command expansions (#260, #1596).

use crate::session::{Session, SessionError};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use verona_content::{
    block::{ContentBlock, ImageBlock, MediaSource},
    item::{Item, Role},
};
use verona_exec::env::Environment;
use verona_model::{
    entry::EntryBody,
    id::{ObjectRef, OperationId},
    refs::{ActorRef, SourceRef},
    state::InboxProjection,
};
use verona_prompt::{
    attachments::{Attachment, AttachmentError, AttachmentLimits, AttachmentResolver, Mention},
    notices::{Notice, notice_registry},
    template::TemplateRef,
};
use verona_protocol::{
    command::InputPart,
    event::{ErrorInfo, ErrorKind},
};
use verona_types::error::ErrorChain;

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
    command_source: Option<ObjectRef>,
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
            command_source: None,
            budget_notice: None,
        }
    }

    /// Preserve the package definition with a normal user receipt. The
    /// existing input-sources edge includes this record in session bundles.
    pub(crate) fn expansion(text: &str, source: ObjectRef) -> Self {
        Self {
            command_source: Some(source),
            ..Self::plain(Item::text(Role::User, text))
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
        let environment = || {
            env.ok_or_else(|| {
                invalid("attachment resolution requires a session execution environment".into())
            })
        };
        for part in &parts {
            let (env, mention) = match part {
                InputPart::Text { text } => {
                    blocks.push(ContentBlock::text(text));
                    continue;
                }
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
                    continue;
                }
                InputPart::Attachment { reference } => {
                    let env = environment()?;
                    let mention = reference
                        .parse()
                        .map_err(|e: AttachmentError| invalid(ErrorChain::new(&e).to_string()))?;
                    (env, mention)
                }
                // A literal path is never read as mention syntax. Its lines
                // resolve as a selection, like `path#L2-L7` in a reference.
                InputPart::AttachmentPath { path, lines } => {
                    let env = environment()?;
                    let path = path.into();
                    let mention = match lines {
                        None => Mention::Path { path },
                        Some(lines) => Mention::Selection {
                            path,
                            lines: (*lines).into(),
                        },
                    };
                    (env, mention)
                }
                _ => return Err(invalid("unsupported input part".into())),
            };
            let resolver = match &mut resolver {
                Some(r) => r,
                empty => empty.insert(
                    AttachmentResolver::new(env.as_ref(), AttachmentLimits::default())
                        .map_err(|e| invalid(ErrorChain::new(&e).to_string()))?,
                ),
            };
            let attachment = resolver
                .resolve(&mention)
                .await
                .map_err(|e| invalid(ErrorChain::new(&e).to_string()))?;
            blocks.extend(attachment.blocks.iter().cloned());
            attachments.push(attachment);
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
            command_source: None,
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
        sources.extend(self.command_source);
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
    let stored = s.store().get(object.as_digest())?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use verona_exec::local::LocalEnvironment;
    use verona_prompt::attachments::Origin;
    use verona_types::{LineNumber, LineRange};

    fn text(incoming: &Incoming) -> String {
        incoming
            .item
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text(block) => Some(block.text.as_str()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn a_literal_path_attaches_the_named_file_and_a_mention_still_selects_lines() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes"), "first line\nsecond line\n").unwrap();
        std::fs::write(dir.path().join("notes#L12"), "literal one\nliteral two\n").unwrap();
        let env: Arc<dyn Environment> = Arc::new(LocalEnvironment::new(dir.path()).unwrap());

        let parts = vec![InputPart::AttachmentPath {
            path: "notes#L12".into(),
            lines: None,
        }];
        let literal = Incoming::user(parts.clone(), Some(&env)).await.unwrap();
        let [attachment] = literal.attachments.as_slice() else {
            panic!("one attachment: {:?}", literal.attachments);
        };
        assert_eq!(
            attachment.mention,
            Mention::Path {
                path: "notes#L12".into()
            }
        );
        let Origin::Workspace { path, .. } = &attachment.origin else {
            panic!("workspace origin: {:?}", attachment.origin);
        };
        assert!(path.ends_with("notes#L12"), "{}", path.display());
        let shown = text(&literal);
        assert!(shown.contains("literal one\nliteral two"), "{shown}");
        assert!(!shown.contains("first line"), "{shown}");
        assert_eq!(literal.submitted_parts, Some(parts));

        let selection = Incoming::user(
            vec![InputPart::Attachment {
                reference: "notes#L1".into(),
            }],
            Some(&env),
        )
        .await
        .unwrap();
        assert_eq!(
            selection.attachments[0].mention,
            Mention::Selection {
                path: "notes".into(),
                lines: LineRange::new(LineNumber::FIRST, LineNumber::FIRST)
                    .expect("a one-line range is in order"),
            }
        );
        let shown = text(&selection);
        assert!(shown.contains("first line"), "{shown}");
        assert!(
            !shown.contains("second line") && !shown.contains("literal"),
            "{shown}"
        );
    }

    #[tokio::test]
    async fn a_literal_path_with_lines_attaches_them_like_a_mention_selection() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes"), "one\ntwo\nthree\nfour\n").unwrap();
        std::fs::write(dir.path().join("notes#L12"), "literal one\nliteral two\n").unwrap();
        // Two selected lines that together pass the default text limit.
        let long = |c: &str| c.repeat(60 * 1024);
        let big = format!("head\n{}\n{}\ntail\n", long("a"), long("b"));
        std::fs::write(dir.path().join("big"), big).unwrap();
        let env: Arc<dyn Environment> = Arc::new(LocalEnvironment::new(dir.path()).unwrap());
        let attach = |parts: Vec<InputPart>| {
            let env = Arc::clone(&env);
            async move { Incoming::user(parts, Some(&env)).await }
        };
        let literal = |path: &str, start, end| InputPart::AttachmentPath {
            path: path.into(),
            lines: verona_protocol::command::LineRange::new(start, end),
        };

        let parts = vec![literal("notes", 2, 3)];
        let lines = attach(parts.clone()).await.unwrap();
        let shown = text(&lines);
        assert!(shown.contains("two\nthree\n"), "{shown}");
        assert!(!shown.contains("one") && !shown.contains("four"), "{shown}");
        assert_eq!(lines.submitted_parts, Some(parts));
        let reference = |reference: &str| {
            vec![InputPart::Attachment {
                reference: reference.into(),
            }]
        };
        // The same excerpt, source label, receipt and limits as `notes#L2-L3`.
        let selection = attach(reference("notes#L2-L3")).await.unwrap();
        assert_eq!(lines.attachments, selection.attachments);
        assert_eq!(lines.item, selection.item);
        let big = attach(vec![literal("big", 2, 3)]).await.unwrap();
        assert!(big.attachments[0].truncated);
        assert_eq!(
            big.attachments,
            attach(reference("big#L2-L3")).await.unwrap().attachments
        );

        // The range applies to the file the literal path names.
        let named = attach(vec![literal("notes#L12", 2, 2)]).await.unwrap();
        let two = LineNumber::new(2).expect("2 is a line number");
        assert_eq!(
            named.attachments[0].mention,
            Mention::Selection {
                path: "notes#L12".into(),
                lines: LineRange::new(two, two).expect("a one-line range is in order"),
            }
        );
        let shown = text(&named);
        assert!(shown.contains("literal two"), "{shown}");
        assert!(!shown.contains("literal one"), "{shown}");

        // A range past the end of the file is refused like a selection.
        let past = attach(vec![literal("notes", 4, 5)]).await.unwrap_err();
        assert_eq!(past.kind, ErrorKind::InvalidCommand);
        assert_eq!(
            past.message,
            attach(reference("notes#L4-L5")).await.unwrap_err().message
        );
    }

    #[tokio::test]
    async fn a_literal_path_needs_an_environment_and_an_existing_file() {
        let parts = vec![InputPart::AttachmentPath {
            path: "notes#L12".into(),
            lines: None,
        }];
        let error = Incoming::user(parts.clone(), None).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidCommand);

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes"), "first line\n").unwrap();
        let env: Arc<dyn Environment> = Arc::new(LocalEnvironment::new(dir.path()).unwrap());
        // `notes` exists, but the literal path names a different, missing file.
        let error = Incoming::user(parts, Some(&env)).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidCommand);
        assert!(error.message.contains("notes#L12"), "{error:?}");
    }
}
