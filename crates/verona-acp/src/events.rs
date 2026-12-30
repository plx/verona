//! Converts client-visible Verona events to ACP v1 session updates (#287, #701, #1455).

use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
    path::Path,
};
use verona_model::id::{InvocationId, OperationId, Seq};
use verona_protocol::{
    command::InputPart,
    event::{
        ClientEvent, Durable, Ephemeral, ErrorInfo, Notice, OutputPart, Rendering, ToolCallStatus,
        ToolContent, ToolOutput,
    },
};
use verona_types::{ApprovalId, BlockIndex, BuiltinTool, MediaType, RoleId};

/// Maintains the last durable cursor and the text already displayed for a live invocation.
#[derive(Default)]
pub(crate) struct Events {
    pub(crate) after: Seq,
    preview: BTreeMap<(InvocationId, BlockIndex), String>,
    // The tool calls on show, each by the approval id that its operation gives.
    tools: BTreeSet<ApprovalId>,
    // Internal invocations and completed live replies emit no further text.
    silent: BTreeSet<InvocationId>,
    previews_paused: bool,
}

impl Events {
    // Once any live text is missing, only committed output can fill its suffix.
    pub(super) fn pause_previews(&mut self) {
        self.previews_paused = true;
    }

    pub(super) fn pending(
        &mut self,
        question: &verona_protocol::wire::PendingApproval,
    ) -> Option<Value> {
        let id = tool_call(&question.approval);
        self.tools.insert(id.clone()).then(|| {
            json!({
                "sessionUpdate":"tool_call", "toolCallId":id, "title":question.summary,
                "name":question.tool, "kind":tool_kind(&question.tool), "status":"pending"
            })
        })
    }

    pub(crate) async fn map(
        &mut self,
        event: &ClientEvent,
        cwd: &Path,
        history: bool,
        internal: impl AsyncFnOnce(Seq, InvocationId, &RoleId) -> Result<bool, ErrorInfo>,
    ) -> Result<Vec<Value>, ErrorInfo> {
        Ok(match event {
            ClientEvent::Durable(frame) if frame.seq > self.after => {
                // The start can arrive on one feed and the finish during
                // catch-up on another. Keep the decision with this cursor.
                if let Durable::InvocationStarted {
                    invocation, role, ..
                } = &frame.event
                    && internal(frame.seq, *invocation, role).await?
                {
                    self.silent.insert(*invocation);
                }
                self.after = frame.seq;
                self.durable(&frame.event, cwd, history)
            }
            ClientEvent::Ephemeral(frame) => match &frame.event {
                // No committed output repeats a live notice, so it shows after
                // a gap too.
                Ephemeral::Notice(live) => vec![notice(live)],
                Ephemeral::TextDelta {
                    invocation,
                    index,
                    text,
                }
                | Ephemeral::BlockStarted {
                    invocation,
                    index,
                    part: OutputPart::Text { text },
                } if !self.previews_paused
                    && !text.is_empty()
                    && !self.silent.contains(invocation) =>
                {
                    self.preview
                        .entry((*invocation, *index))
                        .or_default()
                        .push_str(text);
                    vec![assistant(text)]
                }
                // ACP previews only assistant text, and none after a gap. Any
                // other live update, including a new kind, shows nothing until
                // it is committed.
                _ => vec![],
            },
            // Frames already published, and rejections, which ACP reads from
            // the submit result, send nothing.
            ClientEvent::Durable(_) | ClientEvent::Rejected(_) => vec![],
        })
    }

    fn finish_output(&mut self, invocation: InvocationId, output: &[OutputPart]) -> Vec<Value> {
        let mut chunks = vec![];
        for (idx, part) in BlockIndex::all().zip(output) {
            if let OutputPart::Text { text } = part {
                let sent = self.preview.remove(&(invocation, idx)).unwrap_or_default();
                let suffix = text.strip_prefix(&sent).unwrap_or(text);
                if !suffix.is_empty() {
                    chunks.push(assistant(suffix));
                }
            }
        }
        self.preview.retain(|(id, _), _| *id != invocation);
        chunks
    }

    #[expect(
        clippy::let_underscore_must_use,
        reason = "fmt::Write for String cannot fail"
    )]
    fn durable(&mut self, event: &Durable, cwd: &Path, history: bool) -> Vec<Value> {
        match event {
            Durable::InvocationFinished {
                invocation, output, ..
            } => {
                if self.silent.contains(invocation) {
                    return vec![];
                }
                // Finite catch-up can run ahead of buffered live previews.
                if !history {
                    self.silent.insert(*invocation);
                }
                self.finish_output(*invocation, output)
            }
            Durable::MessageReceived { content, .. }
            | Durable::PeerMessageReceived { content, .. }
                if history =>
            {
                content
                    .iter()
                    .filter_map(|part| {
                        let block = user_block(part)?;
                        Some(json!({"sessionUpdate":"user_message_chunk","content":block}))
                    })
                    .collect()
            }
            Durable::ToolCallStarted {
                operation,
                tool,
                arguments,
                ..
            } => {
                let id = ApprovalId::from(*operation);
                let update = if self.tools.insert(id.clone()) {
                    "tool_call"
                } else {
                    "tool_call_update"
                };
                vec![
                    json!({"sessionUpdate":update, "toolCallId":id, "title":tool,
                    "kind":tool_kind(tool),"status":"in_progress","rawInput":arguments}),
                ]
            }
            Durable::ToolCallFinished {
                operation,
                status,
                result,
            } => {
                self.tools.remove(&ApprovalId::from(*operation));
                let (content, locations) = tool_content(cwd, result);
                let state = if matches!(status, ToolCallStatus::Succeeded) {
                    "completed"
                } else {
                    "failed"
                };
                vec![
                    json!({"sessionUpdate":"tool_call_update","toolCallId":operation,"status":state,
                    "content":content,"locations":locations,"rawOutput":result.structured}),
                ]
            }
            Durable::ScopeEntered {
                scope,
                attempt,
                parent_attempt,
                retry_of,
                goal,
            } => {
                let mut text = format!("Entered scope {scope} for {goal} (attempt {attempt}");
                if let Some(parent) = parent_attempt {
                    let _ = write!(text, ", inside attempt {parent}");
                }
                if let Some(previous) = retry_of {
                    let _ = write!(text, ", retrying attempt {previous}");
                }
                text.push_str(")\n");
                vec![assistant(&text)]
            }
            Durable::ScopeClosed {
                scope,
                attempt,
                disposition,
                headline,
                ..
            } => {
                let details = headline
                    .as_ref()
                    .map_or_else(String::new, |s| format!(": {s}"));
                vec![assistant(&format!(
                    "Closed scope {scope} (attempt {attempt}, {disposition:?}){details}\n"
                ))]
            }
            Durable::Notice(recorded) => vec![notice(recorded)],
            // Other committed events, including a new kind, send no update.
            _ => vec![],
        }
    }
}

/// A recorded message part as the ACP content block that replays it.
fn user_block(part: &InputPart) -> Option<Value> {
    Some(match part {
        InputPart::Text { text } => text_block(text),
        InputPart::Image { media_type, data } => image(data, media_type),
        InputPart::Attachment { reference } => text_block(reference),
        InputPart::AttachmentPath { path, lines: None } => text_block(path),
        // Shown like the attachment's source label.
        InputPart::AttachmentPath {
            path,
            lines: Some(lines),
        } => text_block(&format!("{path}#L{}-L{}", lines.start(), lines.end())),
        // A new input kind is left out of the replayed message until it is
        // mapped here.
        _ => return None,
    })
}

pub(super) fn text_block(text: &str) -> Value {
    json!({"type":"text","text":text})
}
fn image(data: &str, mime: &MediaType) -> Value {
    json!({"type":"image","data":data,"mimeType":mime})
}
pub(super) fn assistant(text: &str) -> Value {
    json!({"sessionUpdate":"agent_message_chunk","content":text_block(text)})
}

/// The ACP tool call that a permission question is about, as the approval id
/// that [`Events`] keys it by. Two questions about one operation have an id
/// each and belong to one tool call. An id that was not made from an operation
/// names a call of its own.
pub(super) fn tool_call(approval: &ApprovalId) -> ApprovalId {
    OperationId::of_approval(approval).map_or_else(|| approval.clone(), ApprovalId::from)
}

/// A notice for the person, in one form whether the journal keeps it or not.
fn notice(notice: &Notice) -> Value {
    assistant(&format!("{}\n", notice.text))
}

pub(super) fn tool_kind(name: &str) -> &'static str {
    match BuiltinTool::from_name(name) {
        Some(BuiltinTool::Read | BuiltinTool::ViewImage | BuiltinTool::List) => "read",
        Some(
            BuiltinTool::Write
            | BuiltinTool::Edit
            | BuiltinTool::MultiEdit
            | BuiltinTool::ApplyPatch,
        ) => "edit",
        Some(BuiltinTool::Glob | BuiltinTool::Grep) => "search",
        Some(BuiltinTool::Shell) => "execute",
        Some(BuiltinTool::WebFetch) => "fetch",
        Some(
            BuiltinTool::ArchiveLoad
            | BuiltinTool::ArchiveSearch
            | BuiltinTool::AskUser
            | BuiltinTool::CallTool
            | BuiltinTool::ChildSend
            | BuiltinTool::ChildSpawn
            | BuiltinTool::ChildWait
            | BuiltinTool::LoadSkill
            | BuiltinTool::Lsp
            | BuiltinTool::LspDiagnostics
            | BuiltinTool::ReadSpill
            | BuiltinTool::RunScript
            | BuiltinTool::ScopeEnter
            | BuiltinTool::ScopeExport
            | BuiltinTool::ScopeFinish
            | BuiltinTool::ScopeFold
            | BuiltinTool::ScopeNote
            | BuiltinTool::ScopeRaise
            | BuiltinTool::ScopeRetry
            | BuiltinTool::ScopeRewind
            | BuiltinTool::ScopeSucceed
            | BuiltinTool::ScriptTools
            | BuiltinTool::SubmitPlan
            | BuiltinTool::ToolSearch
            | BuiltinTool::UpdatePlan
            | BuiltinTool::WebSearch,
        )
        | None => "other",
    }
}

fn tool_content(cwd: &Path, result: &ToolOutput) -> (Vec<Value>, Vec<Value>) {
    let mut content = vec![];
    let mut locations = vec![];
    for part in &result.content {
        let block = match part {
            ToolContent::Text { text } => text_block(text),
            ToolContent::Image { media_type, data } => image(data, media_type),
            ToolContent::Document {
                title, media_type, ..
            } => text_block(&format!("{title} ({media_type})")),
            // A new content kind is left out of the tool call's ACP content
            // until it is mapped here.
            _ => continue,
        };
        content.push(json!({"type":"content","content":block}));
    }
    match &result.rendering {
        Some(Rendering::Text { text } | Rendering::Markdown { text }) => {
            content.push(json!({"type":"content","content":text_block(text)}));
        }
        Some(Rendering::Diff { files }) => {
            for file in files {
                let path = cwd.join(&file.path);
                locations.push(json!({"path":path}));
                if let Some(new_text) = created_file(&file.path, &file.unified) {
                    content.push(json!({"type":"diff","path":path,"newText":new_text}));
                } else {
                    // ACP's native Diff requires the complete after-image.
                    // Preserve a partial patch verbatim when replaying it.
                    content.push(json!({"type":"content","content":text_block(&file.unified)}));
                }
            }
        }
        // No rendering, or a new kind of rendering, adds nothing. The content
        // blocks above still show the result.
        _ => {}
    }
    (content, locations)
}

// A unified patch from /dev/null contains the entire file. Check the hunk
// range, count and end-of-file marker before using it as an ACP after-image.
fn created_file(filename: &str, patch: &str) -> Option<String> {
    let mut lines = patch.split_inclusive('\n');
    if lines.next()? != "--- /dev/null\n" || lines.next()? != format!("+++ {filename}\n") {
        return None;
    }
    let range = lines
        .next()?
        .strip_prefix("@@ -0,0 +")?
        .strip_suffix(" @@\n")?;
    let count = if range == "1" {
        1
    } else {
        range.strip_prefix("1,")?.parse().ok()?
    };
    let mut after = String::new();
    for _ in 0..count {
        after.push_str(lines.next()?.strip_prefix('+')?);
    }
    if let Some(marker) = lines.next() {
        if marker.trim_end_matches('\n') != "\\ No newline at end of file" || lines.next().is_some()
        {
            return None;
        }
        after = after.strip_suffix('\n')?.to_owned();
    }
    Some(after)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::executor::block_on;
    use proptest::prelude::*;
    use verona_model::id::{IdGen, SequentialIdGen};
    use verona_model::refs::Timestamp;
    use verona_protocol::command::LineRange;
    use verona_protocol::event::{
        DurableEvent, EphemeralEvent, ErrorKind, FileDiff, InvocationOutcome, StopReason, Usage,
    };
    use verona_protocol::wire::PendingApproval;

    fn text(updates: Vec<Value>) -> String {
        updates
            .into_iter()
            .map(|update| {
                assert_eq!(update["sessionUpdate"], "agent_message_chunk");
                update["content"]["text"].as_str().unwrap().to_owned()
            })
            .collect()
    }

    fn started(invocation: InvocationId) -> Durable {
        Durable::InvocationStarted {
            invocation,
            attempt: None,
            role: "compaction".into(),
            provider: "fixture".into(),
            model: "same".into(),
            effort: None,
        }
    }

    #[test]
    fn a_failed_lookup_keeps_the_cursor_before_the_start() {
        let ids = SequentialIdGen::new();
        let start = ClientEvent::Durable(DurableEvent::new(
            ids.next_id(),
            Seq::new(1),
            ids.next_id(),
            Timestamp::UNIX_EPOCH,
            started(ids.next_id()),
        ));
        let mut events = Events::default();
        let cwd = Path::new("/project");
        let error = ErrorInfo::new(ErrorKind::Storage, "failed read");
        assert_eq!(
            block_on(events.map(&start, cwd, false, async |_, _, _| Err(error.clone()))),
            Err(error)
        );
        assert_eq!(events.after, Seq::ZERO);
        block_on(events.map(&start, cwd, false, async |_, _, _| Ok(true))).unwrap();
        assert_eq!(events.after, Seq::new(1));
        block_on(events.map(&start, cwd, false, async |_, _, _| {
            panic!("repeated lookup")
        }))
        .unwrap();
    }

    proptest! {
        #[test]
        fn interleaved_live_prefix_and_replay_show_each_public_character_once(
            parts in prop::collection::vec(".{0,16}", 1..12),
            before in 0_usize..19,
            gap in any::<bool>(),
            internal in any::<bool>(),
        ) {
            let ids = SequentialIdGen::new();
            let session = ids.next_id();
            let invocation = ids.next_id();
            let render = |events: &mut Events, event: &ClientEvent, history| {
                let lookup = async |seq, id, role: &RoleId| {
                    assert_eq!((seq, id, role.as_str()), (Seq::new(1), invocation, "compaction"));
                    Ok(internal)
                };
                text(block_on(events.map(event, Path::new("/project"), history, lookup)).unwrap())
            };
            let start = ClientEvent::Durable(DurableEvent::new(
                session, Seq::new(1), ids.next_id(), Timestamp::UNIX_EPOCH, started(invocation),
            ));
            let previews: Vec<_> = parts.iter().enumerate().map(|(index, part)| {
                let event = if index == 0 {
                    Ephemeral::BlockStarted {
                        invocation,
                        index: BlockIndex::FIRST,
                        part: OutputPart::Text { text: part.clone() },
                    }
                } else {
                    Ephemeral::TextDelta { invocation, index: BlockIndex::FIRST, text: part.clone() }
                };
                ClientEvent::Ephemeral(EphemeralEvent::new(session, event))
            }).collect();
            let full = parts.concat();
            let finish = ClientEvent::Durable(DurableEvent::new(
                session, Seq::new(9), ids.next_id(), Timestamp::UNIX_EPOCH, Durable::InvocationFinished {
                    invocation, outcome: InvocationOutcome::Completed { stop: StopReason::EndTurn },
                    output: vec![OutputPart::Text { text: full.clone() }], usage: Usage::default(),
                },
            ));
            let mut live = Events::default();
            let mut shown = render(&mut live, &start, false);
            for preview in previews.iter().take(before) {
                shown += &render(&mut live, preview, false);
            }
            // A reader can miss a delta, or catch-up can overtake buffered previews.
            if gap {
                live.pause_previews();
                for preview in previews.iter().skip(before + 1) {
                    shown += &render(&mut live, preview, false);
                }
            }
            shown += &render(&mut live, &finish, false);
            shown += &render(&mut live, &finish, false);
            for preview in previews.iter().skip(before) {
                shown += &render(&mut live, preview, false);
            }
            let expected = if internal { "" } else { &full };
            prop_assert_eq!(shown, expected);
            let mut loaded = Events::default();
            let replay = render(&mut loaded, &start, true) + &render(&mut loaded, &finish, true);
            prop_assert_eq!(replay, expected);
            prop_assert_eq!((live.after, loaded.after), (Seq::new(9), Seq::new(9)));
        }
    }

    fn question(approval: ApprovalId) -> PendingApproval {
        PendingApproval {
            approval,
            tool: "shell".into(),
            summary: "make".into(),
            explanation: "Shell commands ask first.".into(),
            suggested_rule: None,
        }
    }

    #[test]
    fn both_questions_about_one_operation_belong_to_its_tool_call() {
        let operation: OperationId = SequentialIdGen::new().next_id();
        let permission = question(operation.into());
        let change = question(operation.scope_change_approval());
        // A rule can allow the tool, and then only the second question comes.
        for [first, second] in [[&permission, &change], [&change, &permission]] {
            let mut events = Events::default();
            let asked = events.pending(first).expect("a new tool call");
            assert_eq!(asked["toolCallId"], operation.to_string());
            assert_eq!(events.pending(second), None);
        }
    }

    #[test]
    fn a_live_notice_looks_like_a_recorded_one_and_shows_after_a_gap() {
        let ids = SequentialIdGen::new();
        let session = ids.next_id();
        let cwd = Path::new("/project");
        let mut events = Events::default();
        let mut show = |event: &ClientEvent| {
            block_on(events.map(event, cwd, false, async |_, _, _| {
                panic!("a notice belongs to no invocation")
            }))
            .unwrap()
        };
        let recorded = show(&ClientEvent::Durable(DurableEvent::new(
            session,
            Seq::new(1),
            ids.next_id(),
            Timestamp::UNIX_EPOCH,
            Durable::Notice(Notice::warning("Look at this.")),
        )));
        let live = ClientEvent::Ephemeral(EphemeralEvent::new(
            session,
            Ephemeral::Notice(Notice::warning("Look at this.")),
        ));
        assert_eq!(show(&live), recorded);
        assert_eq!(text(recorded.clone()), "Look at this.\n");
        events.pause_previews();
        let shown = block_on(events.map(&live, cwd, false, async |_, _, _| Ok(false)));
        assert_eq!(shown, Ok(recorded));
    }

    #[test]
    fn a_pending_approval_and_the_call_it_allows_are_one_tool_call() {
        let ids = SequentialIdGen::new();
        let operation: OperationId = ids.next_id();
        let cwd = Path::new("/project");
        let mut events = Events::default();
        let question = question(operation.into());
        let asked = events.pending(&question).expect("a new tool call");
        assert_eq!(asked["sessionUpdate"], "tool_call");
        assert_eq!(asked["toolCallId"], operation.to_string());
        assert_eq!(events.pending(&question), None);

        let started = events.durable(
            &Durable::ToolCallStarted {
                operation,
                invocation: ids.next_id(),
                call: "toolu_01".into(),
                tool: "shell".into(),
                arguments: json!({"command": "make"}),
            },
            cwd,
            false,
        );
        let finished = events.durable(
            &Durable::ToolCallFinished {
                operation,
                status: ToolCallStatus::Succeeded,
                result: ToolOutput::text("done"),
            },
            cwd,
            false,
        );
        for (update, status) in [(started, "in_progress"), (finished, "completed")] {
            assert_eq!(update.len(), 1);
            assert_eq!(update[0]["sessionUpdate"], "tool_call_update");
            assert_eq!(update[0]["toolCallId"], asked["toolCallId"]);
            assert_eq!(update[0]["status"], status);
        }
    }

    #[test]
    fn scope_updates_identify_nested_and_retried_attempts() {
        let ids = SequentialIdGen::new();
        let scope = ids.next_id();
        let attempt = ids.next_id();
        let parent = ids.next_id();
        let previous = ids.next_id();
        let mut events = Events::default();
        let cwd = Path::new("/project");
        let entered = text(events.durable(
            &Durable::ScopeEntered {
                scope,
                attempt,
                parent_attempt: Some(parent),
                retry_of: Some(previous),
                goal: "format files".into(),
            },
            cwd,
            true,
        ));
        for part in [
            scope.to_string(),
            attempt.to_string(),
            parent.to_string(),
            previous.to_string(),
            "format files".into(),
        ] {
            assert!(entered.contains(&part));
        }
        let closed = text(events.durable(
            &Durable::ScopeClosed {
                scope,
                attempt,
                disposition: verona_protocol::event::Disposition::Completed,
                outcome: None,
                headline: Some("done".into()),
            },
            cwd,
            true,
        ));
        assert!(closed.contains(&attempt.to_string()) && closed.contains("done"));
    }

    #[test]
    fn replayed_user_messages_show_attachment_references_and_literal_paths() {
        let mut events = Events::default();
        let received = Durable::MessageReceived {
            message: SequentialIdGen::new().next_id(),
            content: vec![
                InputPart::text("Compare these."),
                InputPart::Attachment {
                    reference: "notes#L1".into(),
                },
                InputPart::AttachmentPath {
                    path: "/w/notes#L12".into(),
                    lines: None,
                },
                InputPart::AttachmentPath {
                    path: "/w/a.rs".into(),
                    lines: LineRange::new(10, 20),
                },
            ],
        };
        let shown: Vec<_> = events
            .durable(&received, Path::new("/w"), true)
            .into_iter()
            .map(|update| {
                assert_eq!(update["sessionUpdate"], "user_message_chunk");
                update["content"]["text"].as_str().unwrap().to_owned()
            })
            .collect();
        assert_eq!(
            shown,
            [
                "Compare these.",
                "notes#L1",
                "/w/notes#L12",
                "/w/a.rs#L10-L20"
            ]
        );
    }

    #[test]
    fn native_create_diffs_preserve_the_final_newline_and_reject_incomplete_hunks() {
        let patch = "--- /dev/null\n+++ notes\n@@ -0,0 +1,2 @@\n+one\n+two\n";
        assert_eq!(created_file("notes", patch).as_deref(), Some("one\ntwo\n"));
        assert_eq!(
            created_file("notes", &format!("{patch}\\ No newline at end of file\n")).as_deref(),
            Some("one\ntwo")
        );
        assert!(created_file("notes", &patch.replace("+1,2", "+1,3")).is_none());
        assert!(created_file("other", patch).is_none());
    }

    #[test]
    fn file_hunks_keep_the_recorded_patch_and_absolute_location_without_reading_the_file() {
        let result = ToolOutput::text("updated").with_rendering(Rendering::Diff {
            files: vec![FileDiff {
                path: "src/example.rs".into(),
                unified: "@@ -9 +9 @@\n-old\n+new\n".into(),
            }],
        });
        let (content, locations) = tool_content(Path::new("/abs/workspace"), &result);
        assert_eq!(locations[0]["path"], "/abs/workspace/src/example.rs");
        assert_eq!(content[1]["content"]["text"], "@@ -9 +9 @@\n-old\n+new\n");
    }
}
