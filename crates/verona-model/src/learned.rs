//! Learned rules remain local to the producing session (spec 9.3, 11.3, #243).
//!
//! Record a [`Candidate`] against an existing note and the entries that led to
//! it. Its event reference is its identity. A separate [`Promotion`] records a
//! confirmation. Neither event changes the live path. When the host observes
//! the trigger again, [`load`] prepares an ordinary rederivable manual. The
//! host stores it and commits the returned transition (spec 11.1–11.2).
//!
//! This projection has no project-wide store or implicit index in a new
//! session. Cross-session promotion and learned tools are deferred.

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{
    capability::{self, Manual},
    entry::{CapabilityAction, ContextEntry, EntryBody, Retention},
    id::{AttemptId, EntryId, ObjectRef, RevisionId},
    outcome::Note,
    refs::{ActorRef, EntryRef, EventRef, NoteRef, SourceRef},
    scope::ScopeAttempt,
    state::SessionState,
    transition::{self, Append, ContextTransition, TransitionError},
};

/// A proposed rule. Text stays in the immutable note (spec 9.1, 9.3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    /// The stated fact to recall.
    pub fact: NoteRef,
    /// The attempt that produced the fact.
    pub attempt_id: AttemptId,
    /// Distinct entries from the attempt that support the fact. The fact
    /// must cite an entry or share its recorded inference or operation.
    pub evidence: Vec<EntryRef>,
    /// The host's immutable description of when this rule applies.
    pub trigger_ref: ObjectRef,
}

/// What confirmed the candidate. No reducer infers confirmation from text.
/// For a review or repeated use the harness attests to the result. The
/// reducer checks attribution and links, not the meaning of the evidence.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Confirmation {
    /// Explicit confirmation by the user, attributed to [`ActorRef::User`].
    User,
    /// A distinct review note citing the candidate event.
    Review {
        /// The reviewer's recorded conclusion.
        review: NoteRef,
    },
    /// Independent uses citing the candidate, attested by the host.
    RepeatedUse {
        /// At least two original content entries from distinct transitions.
        uses: Vec<EntryRef>,
    },
}

/// A decision to allow a particular recorded candidate to load locally.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Promotion {
    /// The exact candidate event, including its session.
    pub candidate: EventRef,
    /// How this candidate was confirmed.
    pub confirmation: Confirmation,
}

/// A projection of the candidate and its optional confirmation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    /// The original candidate. Promotion cannot replace its text or trigger.
    pub candidate: Candidate,
    /// The promotion event and its evidence, if confirmed.
    pub promotion: Option<(EventRef, Confirmation)>,
}

/// Session-owned projection of learned rules, keyed by the candidate event.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rules(BTreeMap<EventRef, Rule>);

impl Rules {
    /// Look up a candidate by the event that recorded it.
    #[must_use]
    pub fn get(&self, candidate: EventRef) -> Option<&Rule> {
        self.0.get(&candidate)
    }

    /// Inspect candidates and their promotion status in event ID order.
    pub fn iter(&self) -> impl Iterator<Item = (EventRef, &Rule)> {
        self.0.iter().map(|(at, rule)| (*at, rule))
    }
}

/// A failed record, promotion or load leaves session state unchanged.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum LearnedRuleError {
    /// No such candidate in this session.
    #[error("unknown learned-rule candidate in this session")]
    Unknown,
    /// Reusing a candidate identity or promoting twice.
    #[error("duplicate learned-rule candidate or promotion")]
    Duplicate,
    /// The note, attempt or supporting entries do not substantiate this candidate.
    #[error("invalid learned-rule provenance")]
    Provenance,
    /// The actor or evidence cannot support this confirmation.
    #[error("invalid learned-rule confirmation")]
    Confirmation,
    /// Candidates are inert until confirmed.
    #[error("learned rule awaits promotion")]
    Pending,
    /// The host observed a different trigger.
    #[error("learned-rule trigger does not match")]
    Trigger,
    /// The supplied fact differs from the recorded note.
    #[error("invalid learned-rule note text")]
    Text,
    /// The context cannot accept this load.
    #[error(transparent)]
    Transition(#[from] TransitionError),
}

fn note(state: &SessionState, reference: NoteRef) -> Option<&Note> {
    let note = state.notes.get(&reference.note_id)?;
    (state.session_id == Some(reference.session_id)
        && note.defined_by.session_id == reference.session_id)
        .then_some(note)
}

fn entry(state: &SessionState, reference: EntryRef) -> Option<&ContextEntry> {
    let entry = state
        .context
        .tree_containing(reference.entry_id)?
        .get(reference.entry_id)?;
    (state.session_id == Some(reference.session_id)
        && entry.base.defined_by.session_id == reference.session_id)
        .then_some(entry)
}

// Check the path that actually contained the entry. A later fold, cut or
// epoch change may already have removed it from the live path.
fn supports(state: &SessionState, attempt: &ScopeAttempt, evidence: EntryRef) -> bool {
    let Some(entry) = entry(state, evidence) else {
        return false;
    };
    if matches!(
        entry.body,
        EntryBody::ScopeOpen { .. } | EntryBody::ScopeSuccession { .. }
    ) {
        return false;
    }
    let Some(tree) = state.context.tree_containing(evidence.entry_id) else {
        return false;
    };
    if let Some(range) = &attempt.covers {
        return range.after.session_id == evidence.session_id
            && range.through.session_id == evidence.session_id
            && tree
                .path_to(Some(range.through.entry_id))
                .and_then(|path| path.prefix_through(Some(evidence.entry_id)))
                .is_some_and(|path| path.parent().contains(range.after.entry_id));
    }
    tree.path_to(Some(evidence.entry_id))
        .and_then(|p| p.stack().ok())
        .is_some_and(|stack| stack.is_open(attempt.id))
}

fn linked(state: &SessionState, fact: &Note, reference: EntryRef) -> bool {
    if fact
        .source_refs
        .contains(&SourceRef::Entry { entry: reference })
    {
        return true;
    }
    // scope_note cites the invocation that authored the note. The
    // corresponding assistant entry cites the same invocation.
    let Some(ContextEntry {
        body: EntryBody::Content { source_refs, .. },
        ..
    }) = entry(state, reference)
    else {
        return false;
    };
    source_refs.iter().any(|source| {
        matches!(
            source,
            SourceRef::Invocation { .. } | SourceRef::Operation { .. }
        ) && fact.source_refs.contains(source)
    })
}

pub(crate) fn record(
    state: &mut SessionState,
    candidate: &Candidate,
    at: EventRef,
) -> Result<(), LearnedRuleError> {
    if state.learned.get(at).is_some() {
        return Err(LearnedRuleError::Duplicate);
    }
    let attempt = state
        .attempts
        .get(candidate.attempt_id)
        .ok_or(LearnedRuleError::Provenance)?;
    let fact = note(state, candidate.fact).ok_or(LearnedRuleError::Provenance)?;
    let mut distinct = BTreeSet::new();
    if attempt.defined_by.session_id != at.session_id
        || !candidate.evidence.iter().any(|e| linked(state, fact, *e))
        || !candidate
            .evidence
            .iter()
            .all(|e| distinct.insert(*e) && supports(state, attempt, *e))
    {
        return Err(LearnedRuleError::Provenance);
    }
    state.learned.0.insert(
        at,
        Rule {
            candidate: candidate.clone(),
            promotion: None,
        },
    );
    Ok(())
}

fn repeated(state: &SessionState, uses: &[EntryRef], source: &SourceRef) -> bool {
    let mut events = BTreeSet::new();
    uses.len() >= 2 && uses.iter().all(|r| {
        let Some(e) = entry(state, *r) else {
            return false;
        };
        !e.base.is_copy()
            && matches!(&e.body, EntryBody::Content { source_refs, .. } if source_refs.contains(source))
            && events.insert(e.base.defined_by)
    })
}

pub(crate) fn promote(
    state: &mut SessionState,
    promotion: &Promotion,
    at: EventRef,
    actor: &ActorRef,
) -> Result<(), LearnedRuleError> {
    let id = promotion.candidate;
    let rule = state.learned.get(id).ok_or(LearnedRuleError::Unknown)?;
    if at == id || rule.promotion.is_some() {
        return Err(LearnedRuleError::Duplicate);
    }
    let source = SourceRef::Event { event: id };
    let valid = match (actor, &promotion.confirmation) {
        (ActorRef::User, Confirmation::User) => true,
        (ActorRef::Harness, Confirmation::Review { review }) => {
            *review != rule.candidate.fact
                && note(state, *review).is_some_and(|n| n.source_refs.contains(&source))
        }
        (ActorRef::Harness, Confirmation::RepeatedUse { uses }) => repeated(state, uses, &source),
        _ => false,
    };
    if !valid {
        return Err(LearnedRuleError::Confirmation);
    }
    let rule = state
        .learned
        .0
        .get_mut(&id)
        .ok_or(LearnedRuleError::Unknown)?;
    rule.promotion = Some((at, promotion.confirmation.clone()));
    Ok(())
}

/// Input to an explicit trigger firing. The host supplies the immutable
/// note's decoded JSON string. The digest is checked before creating a manual.
#[derive(Debug, Clone)]
pub struct Load<'a> {
    /// The event that recorded the candidate.
    pub candidate: EventRef,
    /// The trigger the host observed.
    pub trigger_ref: ObjectRef,
    /// The stated fact as stored by the note writer.
    pub text: &'a str,
    /// Fresh context entry identity.
    pub entry_id: EntryId,
    /// Fresh revision identity.
    pub revision_id: RevisionId,
    /// The event that will carry this load.
    pub defined_by: EventRef,
}

/// Prepare an ordinary capability transition (spec 11.1). Store the returned
/// manual as JSON before committing the transition. If already active on
/// the current path, the same rule returns `None`. History alone never
/// suppresses a new load (spec 4.6).
///
/// # Errors
///
/// Refuses foreign or unpromoted candidates, mismatched triggers or text,
/// and invalid context transitions.
pub fn load(
    state: &SessionState,
    command: &Load<'_>,
) -> Result<Option<(Manual, ContextTransition)>, LearnedRuleError> {
    if state.session_id != Some(command.candidate.session_id)
        || command.defined_by.session_id != command.candidate.session_id
    {
        return Err(LearnedRuleError::Unknown);
    }
    let rule = state
        .learned
        .get(command.candidate)
        .ok_or(LearnedRuleError::Unknown)?;
    if rule.promotion.is_none() {
        return Err(LearnedRuleError::Pending);
    }
    if rule.candidate.trigger_ref != command.trigger_ref {
        return Err(LearnedRuleError::Trigger);
    }
    let fact = note(state, rule.candidate.fact).ok_or(LearnedRuleError::Provenance)?;
    #[expect(
        clippy::map_err_ignore,
        reason = "serde_json writes every string, so there is no cause to keep"
    )]
    let bytes = serde_json::to_vec(command.text).map_err(|_| LearnedRuleError::Text)?;
    if command.text.trim().is_empty() || ObjectRef::of(&bytes) != fact.text_ref {
        return Err(LearnedRuleError::Text);
    }
    let manual = Manual {
        name: format!(
            "learned-{}-{}",
            command.candidate.session_id, command.candidate.event_id
        ),
        description: "Confirmed guidance for this session.".into(),
        body: command.text.into(),
    };
    #[expect(
        clippy::map_err_ignore,
        reason = "the manual holds only strings, which serde_json always writes, so there is no cause to keep"
    )]
    let reference =
        ObjectRef::of(&serde_json::to_vec(&manual).map_err(|_| LearnedRuleError::Text)?);
    if state
        .context
        .head()
        .is_some_and(|p| capability::active(p).contains(&reference))
    {
        return Ok(None);
    }
    let added = capability::entry(
        command.entry_id,
        reference,
        CapabilityAction::Add,
        Retention::Rederivable {
            trigger_ref: command.trigger_ref,
        },
    );
    let transition = transition::load_capability(
        state,
        Append {
            expected_head: state.head_revision_id,
            revision_id: command.revision_id,
            added: vec![added],
            defined_by: command.defined_by,
        },
    )?;
    Ok(Some((manual, transition)))
}
