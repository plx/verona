//! Real session transitions and provider omissions (#1586).

use super::*;
use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock},
};
use verona_core::{
    r#loop::{AgentLoop, LoopConfig, LoopSetup},
    prepare::{ModelConfig, entry_source},
    scope_tools::materialize::StoreMaterializer,
    session::{EventDraft, Session, SessionEnv},
};
use verona_model::{
    apply::Payload,
    capability,
    control::ApprovalMode,
    epoch::EpochReason,
    id::{EntryId, PolicyId},
    policy::TransitionCost,
    proposal::{Decision, Proposal, ProposalKind, ProposalSurface, Verdict},
    rebuild::{Disposition, Dropped, Method, Rebuild, Style, rebuild},
    refs::{ActorRef, EntryRef},
    revision::{Trigger, TriggerKind},
    rewind::{Rewind, copy_of, rewind},
    transition::{ContextTransition, LifecycleDecision},
};
use verona_provider::{
    adapter::{
        AdapterInfo, Capabilities, Change, Credentials, LoweredRequest, ProviderAdapter,
        ProviderStream, Transformation, WireDialect,
    },
    error::LowerError,
    request::{CanonicalRequest, RequestSourceRef},
};
use verona_store::journal::SqliteJournal;
use verona_testkit::scripted::{Script, ScriptedProvider, Turn};
use verona_tools::registry::ToolRegistry;
use verona_types::{ModelId, resource::ManualSelection};

pub(super) fn session() -> Session {
    Session::create(SessionEnv::new(
        Arc::new(SqliteJournal::open_in_memory().unwrap()),
        Arc::new(MemoryObjectStore::new()),
    ))
    .unwrap()
}

fn select(section: Option<&str>) -> ManualSelection {
    ManualSelection {
        label: label(),
        section: section.map(|s| s.parse().unwrap()),
    }
}

fn preamble(s: &Session, root: &Path) -> RequestPreamble {
    let mut preamble = RequestPreamble::default();
    preamble.pin_packages(s.store(), &freeze(root)).unwrap();
    preamble
}

fn trigger() -> Trigger {
    Trigger {
        kind: TriggerKind::Manual,
        evidence: vec![],
    }
}

fn apply(s: &mut Session, change: ContextTransition) {
    s.commit(vec![EventDraft::new(
        change.revision.defined_by.event_id,
        ActorRef::Harness,
        Payload::ContextTransitionCommitted(Box::new(change)),
    )])
    .unwrap();
}

fn rewind_after(s: &mut Session, entry: EntryId) {
    let at = s.event_ref(s.next_id());
    let request = Proposal {
        id: s.next_id(),
        kind: ProposalKind::Rewind,
        proposed_by: ActorRef::Harness,
        surface: ProposalSurface::Host,
        attempt_id: None,
        body_ref: s.put_json(&entry).unwrap(),
        informed_by: None,
        defined_by: at,
    };
    let accept = Verdict {
        proposal_id: request.id,
        mode: ApprovalMode::AcceptAll,
        decided_by: ActorRef::Harness,
        policy_id: PolicyId::new("fixture.manual", 1).unwrap(),
        decision: Decision::Accept,
        reason_ref: None,
        defined_by: at,
    };
    let rewind_to = Rewind {
        expected_head: s.state().head_revision_id,
        revision_id: s.next_id(),
        after: Some(entry),
        checkpoint: None,
        lessons: vec![],
        operations: BTreeMap::new(),
        decision: LifecycleDecision::Embedded {
            proposal: Box::new(request),
            verdict: Box::new(accept),
        },
        trigger: trigger(),
        cost: None,
        defined_by: at,
    };
    let rules = StoreMaterializer::new(s.store())
        .with_state(s.state())
        .cut_rules();
    let change = rewind(s.state(), rewind_to, &rules, &s.env().ids.as_ref()).unwrap();
    apply(s, change);
}

fn keep_only(s: &mut Session, keep: EntryId, preamble: &RequestPreamble) {
    let head = s.state().context.head().unwrap();
    let kept = s.state().context.tree().unwrap().get(keep).unwrap();
    let dropped = head
        .ids()
        .into_iter()
        .filter(|id| *id != keep)
        .map(|entry_id| Dropped {
            entry: EntryRef {
                session_id: s.id(),
                entry_id,
            },
            disposition: Disposition::Archived,
        })
        .collect();
    let replacement = Rebuild {
        from_revision: s.state().head_revision_id.unwrap(),
        to_epoch: s.next_id(),
        revision_id: s.next_id(),
        preamble_ref: s.put_json(preamble).unwrap(),
        reason: EpochReason::PreambleChange,
        style: Style::Selective,
        layout: vec![(copy_of(s.id(), kept, s.next_id()), Method::Copy)],
        dropped,
        opened: vec![],
        closed: vec![],
        decision: None,
        trigger: trigger(),
        focus_ref: None,
        cost: TransitionCost {
            tokens_billed_again: 0,
            bound_content_dropped: vec![],
        },
        defined_by: s.event_ref(s.next_id()),
    };
    let rules = StoreMaterializer::new(s.store())
        .with_state(s.state())
        .cut_rules();
    let change = rebuild(s.state(), replacement, &rules).unwrap();
    apply(s, change);
}

#[test]
fn rewind_restart_rebuild_and_a_new_revision_recompute_coverage() {
    let temp = tempfile::tempdir().unwrap();
    install(temp.path());
    let mut s = session();
    let first = preamble(&s, temp.path());
    s.start_epoch(&first).unwrap();
    let part = select(Some("zulu"));
    let whole = select(None);
    let load = |s: &mut Session, request| s.load_manual(request, ActorRef::User).unwrap();
    let id = load(&mut s, &part)[0];
    let checkpoint = s.head();
    assert!(
        s.load_manual(&select(Some("not-there")), ActorRef::User)
            .is_err()
    );
    assert_eq!(checkpoint, s.head());
    let before = s.state().head_revision_id;
    assert_eq!(load(&mut s, &whole).len(), 2);
    let revision = s
        .state()
        .context
        .revision(s.state().head_revision_id.unwrap())
        .unwrap();
    assert_eq!(revision.previous_head, before);
    assert_eq!(revision.added.len(), 2);
    assert_eq!(load(&mut s, &part), Vec::<EntryId>::new());
    let mut s = Session::open(s.env().clone(), s.id()).unwrap();
    let unchanged = s.head();
    assert_eq!(load(&mut s, &whole), Vec::<EntryId>::new());
    assert_eq!(s.head(), unchanged);
    rewind_after(&mut s, id);
    assert_eq!(load(&mut s, &part), Vec::<EntryId>::new());
    assert_eq!(load(&mut s, &whole).len(), 2);
    keep_only(&mut s, id, &first);
    assert_eq!(load(&mut s, &part), Vec::<EntryId>::new());
    assert_eq!(load(&mut s, &whole).len(), 2);
    // Changing another file changes the binding even for an unchanged section.
    fs::write(temp.path().join("guide/extra.md"), "Edited.").unwrap();
    let next = preamble(&s, temp.path());
    assert_ne!(next.package_index_ref(), first.package_index_ref());
    let first_copy = s.state().context.head().unwrap().ids()[0];
    keep_only(&mut s, first_copy, &next);
    assert_eq!(load(&mut s, &whole).len(), 3);
    assert_eq!(
        capability::active(s.state().context.head().unwrap()).len(),
        4
    );
    assert_eq!(s.state().grants.active().count(), 0);
    assert_eq!(s.state().attempts.attempts().count(), 0);
}

/// The first placement never reaches the model. Reusing just its path
/// capability or its source pointer would hide the guidance indefinitely.
#[derive(Debug)]
struct Omitting {
    inner: ScriptedProvider,
    omit: OnceLock<RequestSourceRef>,
}

impl ProviderAdapter for Omitting {
    fn info(&self) -> AdapterInfo {
        self.inner.info()
    }
    fn capabilities(&self, model: &ModelId) -> Capabilities {
        self.inner.capabilities(model)
    }
    fn dialect(&self, model: &ModelId) -> WireDialect {
        self.inner.dialect(model)
    }

    fn lower(&self, request: &CanonicalRequest) -> Result<LoweredRequest, LowerError> {
        let mut sent = request.clone();
        sent.items
            .retain(|item| self.omit.get() != Some(&item.source));
        let mut lowered = self.inner.lower(&sent)?;
        if let Some(source) = self.omit.get()
            && sent.items.len() != request.items.len()
        {
            lowered.transformations.push(Transformation {
                source: source.clone(),
                block: Some(0),
                change: Change::Omitted {
                    reason: "fixture skipped the earlier placement".into(),
                },
            });
        }
        Ok(lowered)
    }

    fn stream(
        &self,
        request: LoweredRequest,
        credentials: Credentials,
        cancel: tokio_util::sync::CancellationToken,
    ) -> ProviderStream {
        self.inner.stream(request, credentials, cancel)
    }
}

#[tokio::test]
async fn omitted_guidance_does_not_count_and_the_retry_has_one_complete_copy() {
    let temp = tempfile::tempdir().unwrap();
    install(temp.path());
    let s = session();
    let provider = Arc::new(Omitting {
        inner: ScriptedProvider::new(
            Script::new()
                .turn(Turn::new().text("Try again."))
                .turn(Turn::new().text("Done.")),
        ),
        omit: OnceLock::new(),
    });
    let setup = LoopSetup {
        adapter: Arc::<Omitting>::clone(&provider),
        credentials: Credentials::None,
        preamble: preamble(&s, temp.path()),
        tools: Arc::new(ToolRegistry::new()),
        environment: None,
        config: LoopConfig::new(ModelConfig::new("scripted")),
    };
    let mut agent = AgentLoop::start(s, setup).unwrap();
    let whole = select(None);
    agent.submit(&Item::text(Role::User, "Start.")).unwrap();
    let ids = agent
        .session_mut()
        .load_manual(&whole, ActorRef::User)
        .unwrap();
    provider.omit.set(entry_source(ids[1])).unwrap();
    agent.run().await.unwrap();
    agent.submit(&Item::text(Role::User, "Again.")).unwrap();
    let retry = agent
        .session_mut()
        .load_manual(&whole, ActorRef::User)
        .unwrap();
    assert_eq!(retry.len(), 1);
    assert_ne!(retry[0], ids[1]);
    agent.run().await.unwrap();
    assert_eq!(
        agent
            .session_mut()
            .load_manual(&whole, ActorRef::User)
            .unwrap(),
        Vec::<EntryId>::new()
    );
    provider.inner.assert_finished();
    let counts: Vec<_> = provider
        .inner
        .requests()
        .iter()
        .map(|request| {
            let sent = std::str::from_utf8(&request.body).unwrap();
            ["Unclosed {{ broken", "Example: /review", "Keep exactly."]
                .map(|s| sent.matches(s).count())
        })
        .collect();
    assert_eq!(counts, [[1, 0, 1], [1, 1, 1]]);
}

#[test]
fn command_requirements_reuse_one_copy_even_for_repeated_selectors() {
    use verona_core::capabilities::command_manuals;
    let temp = tempfile::tempdir().unwrap();
    install(temp.path());
    let s = session();
    let packages = freeze(temp.path());
    let owner = "@acme//guide:run".parse().unwrap();
    let mut repeated = vec![select(Some("zulu")); 510];
    repeated.extend([select(None), select(Some("alpha"))]);
    let result = command_manuals(&s, &packages, &owner, &repeated).unwrap();
    let all = store_fragments(s.store(), &packages.manual(&label()).unwrap(), None).unwrap();
    assert_eq!(result, [all[1], all[0], all[2]]);
    repeated.push(select(Some("missing")));
    assert!(command_manuals(&s, &packages, &owner, &repeated).is_err());
    assert!(s.state().context.head().is_none());
}
