//! What the model, a client and the journal read when an entry cannot be
//! materialized (#790).
//!
//! The error of a damaged object has a cause of its own, so a place that
//! writes only the outer message loses it.

use std::sync::atomic::{AtomicUsize, Ordering};

use super::dialect::compacting;
use super::*;
use crate::r#loop::LoopError;
use crate::scope_tools::Command;
use crate::scope_tools::lifecycle::{DraftError, ScopeCall};
use verona_model::capability::CapabilityError;
use verona_model::id::IdGen;
use verona_model::tree::StackError;
use verona_store::objects::{Corruption, Object, ObjectError, ObjectMeta, PutOutcome};
use verona_testkit::scripted::{Script, ScriptedProvider, Turn};
use verona_types::{Blake3Digest, MediaType};

/// A store that finds one object damaged after a number of good reads.
struct Damaged {
    inner: Arc<dyn ObjectStore>,
    object: ObjectRef,
    good_reads: AtomicUsize,
}

impl ObjectStore for Damaged {
    fn put(&self, media_type: &MediaType, bytes: &[u8]) -> Result<PutOutcome, ObjectError> {
        self.inner.put(media_type, bytes)
    }

    fn get(&self, digest: &Blake3Digest) -> Result<Object, ObjectError> {
        let good = |left: usize| left.checked_sub(1);
        if digest == self.object.as_digest()
            && self
                .good_reads
                .try_update(Ordering::Relaxed, Ordering::Relaxed, good)
                .is_err()
        {
            return Err(ObjectError::Corrupt {
                digest: *digest,
                corruption: Corruption::Malformed("cut short".into()),
            });
        }
        self.inner.get(digest)
    }

    fn meta(&self, digest: &Blake3Digest) -> Result<ObjectMeta, ObjectError> {
        self.inner.meta(digest)
    }

    fn exists(&self, digest: &Blake3Digest) -> Result<bool, ObjectError> {
        self.inner.exists(digest)
    }
}

/// The session, reopened over a store that damages `object`.
fn damage(s: &Session, object: ObjectRef, good_reads: usize) -> Session {
    let env = s.env().clone();
    let store = Arc::new(Damaged {
        inner: Arc::clone(&env.store),
        object,
        good_reads: AtomicUsize::new(good_reads),
    });
    Session::open(SessionEnv { store, ..env }, s.id()).unwrap()
}

/// The whole text of the damaged object's error.
fn damaged(object: ObjectRef) -> String {
    let digest = object.as_digest();
    format!("object {digest} is corrupt: malformed record: cut short")
}

fn content_of(s: &Session, entry: EntryId) -> ObjectRef {
    let tree = s.state().context.tree().unwrap();
    let EntryBody::Content { content_ref, .. } = tree.get(entry).unwrap().body else {
        panic!("{entry} has no content")
    };
    content_ref
}

fn rules(s: &Session) -> ScopeCutRules<'_> {
    StoreMaterializer::new(s.store())
        .with_state(s.state())
        .cut_rules()
}

/// A scope that a tool call entered: the last entry before the call, the
/// call's group, the attempt, and the acknowledgment that answers the call.
struct Entered {
    after: EntryId,
    group: ProtocolGroupId,
    attempt: AttemptId,
    acknowledgment: ObjectRef,
}

fn entered_scope(s: &mut Session) -> Entered {
    let after = s.state().context.head().unwrap().head_id().unwrap();
    let group = s.next_id();
    let call = ToolCallBlock::new("enter-1", "scope_enter", json!({}));
    let call = content(s, &Item::assistant(vec![call.into()]), Some(group));
    append_items(s, vec![call]);
    let attempt = open_scope(s, Some(group));
    let opened = s.state().context.head().unwrap().head_id().unwrap();
    Entered {
        after,
        group,
        attempt,
        acknowledgment: content_of(s, opened),
    }
}

#[test]
fn a_damaged_archived_entry_or_note_is_named_with_its_cause() {
    let mut s = session();
    let before = s.state().context.head().unwrap().head_id().unwrap();
    let chosen = round(&mut s, "read-a");
    let fact = legacy_note(&mut s);
    let event = s.next_id();
    let mut projection = trace(&s, event, &chosen, 0, true);
    projection.stated_facts.push(fact);
    fold_trace(&mut s, before, event, projection).unwrap();
    let result = s.state().context.head().unwrap().head_id().unwrap();
    let archived = content_of(&s, chosen[1]);
    let note = s.state().notes[&fact.note_id].text_ref;

    for (object, text) in [
        (
            archived,
            format!("trace entry {}: {}", chosen[1], damaged(archived)),
        ),
        (
            note,
            format!("trace note {}: {}", fact.note_id, damaged(note)),
        ),
    ] {
        let s = damage(&s, object, 0);
        let entries = s.state().context.head().unwrap().entries();
        assert_eq!(
            rules(&s).check_rebuild(&entries),
            Err(CutError::ProtocolInput {
                entry: result,
                reason: text.clone(),
            })
        );
        let error = with_input(&s, |input, materializer| {
            let adapter = AnthropicClient::new().unwrap();
            prepare(input, materializer, &NoHooks, &adapter, s.store()).unwrap_err()
        });
        assert_eq!(
            ErrorChain::new(&error).to_string(),
            format!("entry {result} could not be materialized: {text}")
        );
    }
}

#[test]
fn a_rebuild_without_an_entering_call_says_why_the_call_cannot_be_read() {
    let mut s = session();
    let entered = entered_scope(&mut s);
    let s = damage(&s, entered.acknowledgment, 0);
    let mut entries = s.state().context.head().unwrap().entries();
    entries.retain(|entry| protocol_group(entry) != Some(entered.group));
    let marker = entries.iter().find(|e| e.body.is_scope_marker()).unwrap();
    assert_eq!(
        rules(&s).check_rebuild(&entries),
        Err(CutError::ProtocolInput {
            entry: marker.id(),
            reason: damaged(entered.acknowledgment),
        })
    );
}

/// The reason that a scope tool gives the model.
fn refusal<T>(drafted: Result<T, DraftError>) -> Option<String> {
    match drafted {
        Ok(_) => None,
        Err(DraftError::Refuse(reason)) => Some(reason),
        Err(DraftError::Engine(error)) => panic!("{error:?}"),
    }
}

fn scope_call<'a>(s: &Session, command: Command, call: &'a ToolCallBlock) -> ScopeCall<'a> {
    ScopeCall {
        command,
        skill: None,
        call,
        invocation: s.next_id(),
        operation: s.next_id(),
        group: None,
        goals_readable: false,
        checkpoints: &[],
    }
}

/// A trace reads the acknowledgment more than once, so each read fails in
/// turn: the model gets the reason of the one that does.
#[test]
fn a_refused_trace_or_retry_tells_the_model_why_an_entry_cannot_be_read() {
    let mut s = session();
    let entered = entered_scope(&mut s);
    close_scope(&mut s, entered.attempt, false).unwrap();
    let result = s.state().context.head().unwrap().head_id().unwrap();
    let cause = damaged(entered.acknowledgment);

    let call = ToolCallBlock::new("fold", "scope_fold", json!({"trace_calls": ["enter-1"]}));
    let mut refusals = Vec::new();
    for good_reads in 0..10 {
        let s = damage(&s, entered.acknowledgment, good_reads);
        let at = s.event_ref(s.next_id());
        let drafted =
            scope_call(&s, Command::Fold, &call).trace(&s, entered.after, &ActorRef::Harness, at);
        match refusal(drafted) {
            Some(reason) => refusals.push(reason),
            None => break,
        }
    }
    assert_eq!(
        refusals,
        [
            "A selected trace call has no complete tool round in the covered range.".to_owned(),
            cause.clone(),
            format!("trace entry {result}: {cause}"),
        ]
    );

    let s = damage(&s, entered.acknowledgment, 0);
    let call = ToolCallBlock::new("again", "scope_retry", json!({}));
    let event = s.next_id();
    let decision = accept(
        &s,
        event,
        ProposalKind::Retry,
        ProposalSurface::ToolCall,
        Some(entered.attempt),
    );
    let drafted = scope_call(&s, Command::Retry, &call).retry(
        &s,
        s.event_ref(event),
        Some(entered.attempt),
        decision,
    );
    assert_eq!(refusal(drafted), Some(cause));
}

/// Each read of the message fails in turn. The first failures are in the main
/// request, and a later one is in the handoff that summarizes the message.
#[tokio::test]
async fn a_compaction_that_cannot_read_an_entry_shows_the_cause() {
    for good_reads in 0..20 {
        let mut s = session();
        let long = Item::text(Role::User, "test results ".repeat(12_000));
        let object = s.put_json(&long).unwrap();
        let message = content(&s, &long, None);
        append_items(&mut s, vec![message]);
        let script = Script::new()
            .turn(Turn::new().text("Tests ran."))
            .turn(Turn::new().text("Done."));
        let provider = Arc::new(ScriptedProvider::new(script));
        let mut agent = compacting(damage(&s, object, good_reads), provider);
        let error = Box::pin(agent.run()).await.unwrap_err();
        if matches!(error, LoopError::CompactionInput(_)) {
            assert_eq!(
                ErrorChain::new(&error).to_string(),
                format!("could not compact working context: {}", damaged(object))
            );
            return;
        }
    }
    panic!("no run failed while it compacted")
}

/// A scope tool's refusal shows these texts to the model, and the journal
/// stores the refusal, so they stay as recorded sessions have them.
#[track_caller]
fn assert_texts<const N: usize>(rows: [(MaterializeError, String); N]) {
    for (error, text) in rows {
        assert_eq!(ErrorChain::new(&error).to_string(), text, "{error:?}");
    }
}

#[test]
fn the_texts_about_a_result_and_its_opening_do_not_change() {
    use MaterializeError as E;

    let ids = SequentialIdGen::new();
    let (id, outcome, projection) = (ids.next_id(), ids.next_id(), ids.next_id());
    let entry = ids.next_id();
    let reopened = StackError::Reopened {
        entry,
        attempt_id: id,
    };
    assert_texts([
        (E::NoState, "scope results require session state".into()),
        (
            E::MissingClosure(id),
            format!("missing matching closure for {id}"),
        ),
        (
            E::MissingOutcome(outcome),
            format!("missing outcome {outcome}"),
        ),
        (
            E::ForeignOutcome,
            "scope result belongs to a different outcome or attempt".into(),
        ),
        (
            E::MissingProjection {
                outcome,
                projection,
            },
            format!("outcome {outcome} has no projection {projection}"),
        ),
        (
            E::NoRendering(projection),
            format!("projection {projection} requires a trace rendering"),
        ),
        (
            E::UnsupportedRendering(projection),
            format!("projection {projection} must render user text, images or documents"),
        ),
        (E::MissingAttempt(id), format!("missing attempt {id}")),
        (
            E::MissingOpeningTree(id),
            format!("missing opening tree for {id}"),
        ),
        (
            E::MissingOpeningMarker(id),
            format!("missing opening marker for {id}"),
        ),
        (
            E::MissingOpeningRevision(id),
            format!("missing opening revision for {id}"),
        ),
        (E::MissingOpeningPrefix, "missing opening prefix".into()),
        (
            E::MissingAcknowledgment(id),
            format!("missing opening acknowledgment for {id}"),
        ),
        (
            E::UnknownCall(id),
            format!("opening acknowledgment for {id} answers an unknown call"),
        ),
        (
            E::Stack(reopened),
            format!("marker {entry} opens {id}, which the path already introduced"),
        ),
        (
            E::Capability(CapabilityError::Invalid("name")),
            "invalid capability name".into(),
        ),
        (E::Host("no projection".into()), "no projection".into()),
    ]);
}

#[test]
fn the_texts_about_a_trace_do_not_change() {
    use MaterializeError as E;

    let ids = SequentialIdGen::new();
    let (attempt, entry, note) = (ids.next_id(), ids.next_id(), ids.next_id());
    assert_texts([
        (E::MissingArchiveTree, "missing archive tree".into()),
        (
            E::MissingTraceNote(note),
            format!("missing trace note {note}"),
        ),
        (
            E::MissingCoveredAttempt(attempt),
            format!("missing covered attempt {attempt}"),
        ),
        (
            E::MissingCoveredRevision(attempt),
            format!("missing covered revision for {attempt}"),
        ),
        (
            E::MissingCoveredPath(attempt),
            format!("missing covered path for {attempt}"),
        ),
        (
            E::MissingCoveredRegion(attempt),
            format!("missing covered region for {attempt}"),
        ),
        (
            E::OutsideTrace { entry, attempt },
            format!("entry {entry} is outside the ordered trace region for {attempt}"),
        ),
        (
            E::MissingEntry(entry),
            format!("entry {entry} is not in the entry tree"),
        ),
        (
            E::UnsupportedCachedTrace,
            "cached trace must contain user text, images or documents".into(),
        ),
        (
            E::IncompleteTrace,
            "selected trace has an incomplete tool round and no cached rendering".into(),
        ),
        (
            E::RepeatedCall,
            "selected trace repeats an earlier tool call id and has no cached rendering".into(),
        ),
    ]);
}

#[test]
fn an_object_that_is_missing_or_is_no_item_gives_its_own_error() {
    let store = MemoryObjectStore::new();
    let absent = ObjectRef::of(b"absent");
    let missing = load_item(&store, &absent).unwrap_err();
    assert!(
        matches!(&missing, MaterializeError::Store(ObjectError::NotFound(digest))
            if digest == absent.as_digest()),
        "{missing:?}"
    );
    assert_eq!(
        ErrorChain::new(&missing).to_string(),
        format!("object {} not found", absent.as_digest())
    );

    store.put(&MediaType::JSON, b"[]").unwrap();
    let decode = load_item(&store, &ObjectRef::of(b"[]")).unwrap_err();
    let MaterializeError::Decode(cause) = &decode else {
        panic!("{decode:?}")
    };
    assert_eq!(ErrorChain::new(&decode).to_string(), cause.to_string());

    let entry = SequentialIdGen::new().next_id();
    let manual = json!({"name": "two words", "description": "d", "body": "b"});
    let manual = serde_json::to_vec(&manual).unwrap();
    let decoded = |bytes| {
        crate::capabilities::decode_document(bytes, entry, CapabilityAction::Add).unwrap_err()
    };
    assert!(matches!(decoded(b"[]"), MaterializeError::Decode(_)));
    assert!(matches!(
        decoded(&manual),
        MaterializeError::Capability(CapabilityError::Invalid("name"))
    ));
}
