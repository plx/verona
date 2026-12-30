//! Follow durable, typed links. User text, arbitrary JSON and object-shaped
//! strings in tool output do not grant access to the project's shared objects.

use super::BundleError;
use crate::objects::Object;
use serde_json::Value;
use std::collections::BTreeSet;
use verona_model::{
    apply::Payload,
    entry::{EntryBody, Retention},
    event::SessionEvent,
    id::ObjectRef,
    invocation::InvocationProgress,
    outcome::Outcome,
    proposal::{Proposal, ResolutionVerdict, Verdict},
    refs::{ActorRef, SourceRef},
    transition::{ContextTransition, LifecycleDecision},
};
use verona_types::{Blake3Digest, SpillHandle};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Kind {
    Plain,
    Settings,
    ModelConfig,
    Resolution,
    TransportAttempt,
    Input,
    ToolResult,
    Preamble,
    SkillCatalog,
    PackageIndex,
}

#[derive(Default)]
pub(super) struct Edges {
    pub(super) pending: BTreeSet<(ObjectRef, Kind)>,
    pub(super) unknown_reference: Option<String>,
}

impl Edges {
    fn add(&mut self, reference: ObjectRef, kind: Kind) {
        self.pending.insert((reference, kind));
    }
    fn plain(&mut self, refs: impl IntoIterator<Item = ObjectRef>) {
        self.pending
            .extend(refs.into_iter().map(|r| (r, Kind::Plain)));
    }
    fn actor(&mut self, actor: &ActorRef) {
        match actor {
            ActorRef::Command { template_ref } => self.plain([*template_ref]),
            ActorRef::Unknown(unknown) => self.unknown_reference = Some(unknown.type_name().into()),
            ActorRef::Harness
            | ActorRef::Model { .. }
            | ActorRef::User
            | ActorRef::Session { .. }
            | ActorRef::External { .. } => {}
        }
    }
    fn sources<'a>(&mut self, refs: impl IntoIterator<Item = &'a SourceRef>) {
        for source in refs {
            match source {
                SourceRef::Object { object } => self.plain([*object]),
                SourceRef::Unknown(unknown) => {
                    self.unknown_reference = Some(unknown.type_name().into());
                }
                SourceRef::Event { .. }
                | SourceRef::Entry { .. }
                | SourceRef::Operation { .. }
                | SourceRef::Message { .. }
                | SourceRef::Invocation { .. }
                | SourceRef::Session { .. }
                | SourceRef::External { .. } => {}
            }
        }
    }
    fn proposal(&mut self, proposal: &Proposal) {
        self.actor(&proposal.proposed_by);
        self.plain([proposal.body_ref]);
    }
    fn verdict(&mut self, verdict: &Verdict) {
        self.actor(&verdict.decided_by);
        self.plain(verdict.reason_ref);
    }
    fn outcome(&mut self, o: &Outcome) {
        self.plain(
            o.narrative_ref
                .into_iter()
                .chain(o.structured_ref)
                .chain(o.template_ref),
        );
        self.sources(&o.source_refs);
        self.plain(o.exports.iter().map(|e| e.descriptor_ref));
        for p in &o.projections {
            self.actor(&p.authored_by);
            self.plain(p.content_ref);
        }
        if let Some(c) = &o.contract_check {
            self.actor(&c.checked_by);
            self.plain([c.contract_ref]);
        }
    }
    fn transition(&mut self, t: &ContextTransition) {
        if let Some(rebuild) = &t.rebuild {
            self.add(rebuild.epoch.preamble_ref, Kind::Preamble);
            self.plain(rebuild.focus_ref);
        }
        for e in &t.entries {
            if let Retention::Rederivable { trigger_ref } = e.base.retention {
                self.plain([trigger_ref]);
            }
            match &e.body {
                EntryBody::Content {
                    content_ref,
                    source_refs,
                    ..
                } => {
                    self.plain([*content_ref]);
                    self.sources(source_refs);
                }
                EntryBody::Capability { capability_ref, .. } => self.plain([*capability_ref]),
                EntryBody::ScopeOpen { .. }
                | EntryBody::ScopeSuccession { .. }
                | EntryBody::ScopeResult { .. } => {}
            }
        }
        for s in &t.scopes {
            self.actor(s.goal_authority());
            self.plain(
                [s.goal_ref()]
                    .into_iter()
                    .chain(s.goal_brief_ref())
                    .chain(s.outcome_contract_ref())
                    .chain(s.template_ref()),
            );
            self.plain(s.signal_hints().iter().filter_map(|hint| hint.note_ref));
        }
        self.plain(t.closed.iter().filter_map(|c| c.reason_ref));
        for o in &t.outcomes {
            self.outcome(o);
        }
        if let Some(LifecycleDecision::Embedded { proposal, verdict }) = &t.decision {
            self.proposal(proposal);
            self.verdict(verdict);
        }
        for step in &t.unwind_steps {
            self.plain(
                step.released
                    .capabilities
                    .iter()
                    .copied()
                    .chain(step.contribution_ref),
            );
        }
    }

    fn workspace(&mut self, record: &verona_model::workspace::WorkspaceRefRecorded) {
        self.plain(record.snapshot_ref);
        self.plain(record.workspace_ref.as_ref().and_then(|r| r.skipped_ref));
    }

    fn operation(&mut self, record: &verona_model::operation::OperationRecord) {
        self.plain([record.request_ref]);
        if let Some(result) = record.result_ref {
            self.add(result, Kind::ToolResult);
        }
    }

    pub(super) fn event(&mut self, event: &SessionEvent<Payload>) {
        self.actor(&event.actor);
        match &event.data {
            Payload::SessionCreated(_)
            | Payload::SessionChildOf(_)
            | Payload::SessionChildStarted(_)
            | Payload::SessionRenamed(_)
            | Payload::SessionResumed(_)
            | Payload::SessionSealed(_)
            | Payload::PolicySelected(_)
            | Payload::ControlChanged(_)
            | Payload::MessageDispositionRecorded(_)
            | Payload::OperationStarted(_)
            | Payload::OperationCancellationRequested(_)
            | Payload::OperationTransferred(_)
            | Payload::RulePromoted(_) => {}
            Payload::SessionProjectAssigned(p) => self.sources(p.source.as_ref()),
            Payload::SessionContinuedFrom(p) => self.plain([p.handoff_ref]),
            Payload::ConfigApplied(p) => {
                self.add(p.values_ref, Kind::Settings);
                self.sources(p.source.as_ref());
            }
            Payload::GrantGiven(p) => {
                self.actor(&p.granted_by);
                self.plain([p.permits_ref]);
            }
            Payload::GrantRevoked(p) => {
                if let verona_model::control::GrantEndReason::Revoked { by } = &p.reason {
                    self.actor(by);
                }
            }
            Payload::CancellationRequested(p) => self.plain(p.reason_ref),
            Payload::MessageReceived(p) => {
                self.actor(&p.from);
                self.add(p.content_ref, Kind::Input);
            }
            Payload::MessageSent(p) => self.add(p.content_ref, Kind::Input),
            Payload::EpochStarted(p) => self.add(p.preamble_ref, Kind::Preamble),
            Payload::SnapshotRecorded(p) => {
                self.plain([p.snapshot_ref].into_iter().chain(p.previous_ref));
            }
            Payload::WorkspaceRefRecorded(p) => self.workspace(p),
            Payload::InvocationPrepared(p) => {
                self.add(p.model_config_ref, Kind::ModelConfig);
                self.add(p.preamble_ref, Kind::Preamble);
                self.plain(
                    [p.request_ref]
                        .into_iter()
                        .chain(p.source_map_ref)
                        .chain(p.reported_transformations_ref),
                );
                self.sources(&p.included_source_refs);
            }
            Payload::InvocationDispatched(p)
            | Payload::InvocationCompleted(p)
            | Payload::InvocationFailed(p) => match p.progress {
                InvocationProgress::DispatchAttempted { attempt_ref } => {
                    if let Some(reference) = attempt_ref {
                        self.add(reference, Kind::TransportAttempt);
                    }
                }
                InvocationProgress::OutputReceived { output_ref } => self.plain([output_ref]),
                InvocationProgress::Failed { error_ref } => self.plain([error_ref]),
                InvocationProgress::DispatchIntended
                | InvocationProgress::Acknowledged
                | InvocationProgress::OutcomeUnknown => {}
            },
            Payload::OperationRequested(p) => self.operation(p),
            Payload::OperationAdopted(p) => self.operation(&p.transfer.operation),
            Payload::OperationCompleted(p)
            | Payload::OperationFailed(p)
            | Payload::OperationCancelled(p) => {
                if let Some(r) = p.result_ref {
                    self.add(r, Kind::ToolResult);
                }
            }
            Payload::OperationOutcomeUnknown(p) => {
                if let Some(reference) = p.reason_ref {
                    self.add(reference, Kind::ToolResult);
                }
            }
            Payload::ProposalRecorded(p) => self.proposal(p),
            Payload::VerdictRecorded(p) => self.verdict(p),
            Payload::SignalRaised(p) => self.plain([p.payload_ref]),
            Payload::SignalResolved(p) => {
                self.actor(&p.resolver);
                self.plain(p.considered.iter().filter_map(|a| a.reason_ref));
                if let ResolutionVerdict::Resume { guidance_ref } = p.verdict {
                    self.plain([guidance_ref]);
                }
            }
            Payload::PressureMeasured(p) => self.add(p.model_config_ref, Kind::ModelConfig),
            Payload::NoteRecorded(p) => {
                self.plain([p.text_ref]);
                self.sources(&p.source_refs);
            }
            Payload::RuleCandidateRecorded(p) => self.plain([p.trigger_ref]),
            Payload::ExportRecorded(p) => self.plain([p.descriptor_ref]),
            Payload::ContextTransitionCommitted(t) => self.transition(t),
        }
    }

    // Only the index selected by an epoch can name package inputs (#1580).
    // Neither revision digests nor object-shaped strings inside files are edges.
    fn package_inputs(&mut self, value: Value) -> Result<(), BundleError> {
        use verona_config::packages::{PackageFile, PackageInventory};
        #[derive(serde::Deserialize)]
        struct Inputs {
            files: std::collections::BTreeMap<PackageFile, ObjectRef>,
        }
        #[derive(serde::Deserialize)]
        struct Index {
            version: u8,
            packages: Vec<Inputs>,
        }
        let index: Index = serde_json::from_value(value)?;
        if index.version != PackageInventory::SNAPSHOT_VERSION {
            return Err(BundleError::Invalid(
                "unsupported package index version".into(),
            ));
        }
        for package in index.packages {
            self.plain(package.files.into_values());
        }
        Ok(())
    }

    pub(super) fn nested(&mut self, kind: Kind, object: &Object) -> Result<(), BundleError> {
        if kind == Kind::Plain {
            return Ok(());
        }
        // The store also permits non-JSON message and configuration objects.
        let value = match serde_json::from_slice::<Value>(&object.bytes) {
            Ok(value) => value,
            Err(error) if kind == Kind::PackageIndex => return Err(error.into()),
            // absent-ok: non-JSON messages and settings have no nested references.
            Err(_) => return Ok(()),
        };
        let (child, child_kind) = match kind {
            Kind::Preamble => {
                if let Some(index) = value.get("capability_index") {
                    let entries = serde_json::from_value::<
                        std::collections::BTreeMap<String, verona_model::capability::Listing>,
                    >(index.clone())?;
                    self.plain(entries.values().map(|entry| entry.reference));
                }
                if let Some(index) = value.get("package_index_ref").filter(|v| !v.is_null()) {
                    self.add(serde_json::from_value(index.clone())?, Kind::PackageIndex);
                }
                (value.get("skill_catalog_ref"), Kind::SkillCatalog)
            }
            Kind::PackageIndex => return self.package_inputs(value),
            Kind::SkillCatalog => {
                // The catalog records shadowed and over-budget sources alongside listed ones.
                #[derive(serde::Deserialize)]
                struct Source {
                    manual_ref: ObjectRef,
                }
                #[derive(serde::Deserialize)]
                struct Catalog {
                    available: Vec<Source>,
                }
                let catalog: Catalog = serde_json::from_value(value)?;
                self.plain(catalog.available.iter().map(|source| source.manual_ref));
                return Ok(());
            }
            Kind::Settings if value["verona_settings"] == "loop" => {
                (value.get("catalog_ref"), Kind::Plain)
            }
            Kind::ModelConfig => (value.get("role_resolution_ref"), Kind::Resolution),
            Kind::Resolution => (value.get("trace_ref"), Kind::Plain),
            Kind::TransportAttempt => {
                let outcome = &value["outcome"];
                match outcome["type"].as_str() {
                    Some("succeeded") => (outcome.get("output_ref"), Kind::Plain),
                    Some("retry_scheduled" | "gave_up") => (outcome.get("error_ref"), Kind::Plain),
                    _ => return Ok(()),
                }
            }
            Kind::Input => {
                if let Some(sources) = value.get("input_sources")
                    && serde_json::from_value::<verona_content::item::Item>(value.clone()).is_ok()
                {
                    self.plain(serde_json::from_value::<Vec<ObjectRef>>(sources.clone())?);
                }
                return Ok(());
            }
            Kind::ToolResult => {
                if !value["content"].is_array() || value.get("decision").is_none() {
                    return Ok(());
                }
                // Only a host-owned object receipt creates an evidence edge.
                // Inline values, text and MCP data can contain arbitrary keys.
                let evidence = &value["native"]["evidence"];
                if evidence["retention"] == "object" {
                    self.plain([serde_json::from_value(evidence["object_ref"].clone())?]);
                }
                if let Some(handle) = value.pointer("/truncation/handle") {
                    // Only the form `SpillHandle` writes names an object
                    // here, not the bare digest its lenient parser also reads.
                    let hex = handle
                        .as_str()
                        .and_then(|s| s.strip_prefix(SpillHandle::PREFIX))
                        .ok_or_else(|| BundleError::Invalid("invalid spill handle".into()))?;
                    let digest = Blake3Digest::from_hex(hex).map_err(|error| {
                        BundleError::Invalid(format!("invalid spill handle: {error}"))
                    })?;
                    self.plain([ObjectRef::from(digest)]);
                }
                return Ok(());
            }
            Kind::Settings | Kind::Plain => return Ok(()),
        };
        if let Some(reference) = child.filter(|v| !v.is_null()) {
            self.add(serde_json::from_value(reference.clone())?, child_kind);
        }
        Ok(())
    }
}
