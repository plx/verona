//! A bounded, private observation adapter for the #548 evaluation format (#550).

mod source;

use anyhow::{Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use serde_json::json;
use source::{Before, Call, Completion, Domain, Event, Id, Record, SOURCE};
use std::collections::BTreeMap;
use verona_decision::eval::{
    Action, Actor, Assignment, BUILDER_VERSION, Case, Corpus, Disposition, Evidence, EvidenceKind,
    Input, Label, Manifest, Outcome, Provenance, RUBRIC_VERSION, Restriction, Review,
    SCHEMA_VERSION, Sample, Severity, Source, Split,
};

pub(super) const VERSION: &str = "2.1.331";

pub(super) fn project(bytes: &[u8]) -> Result<Vec<u8>> {
    source::project(bytes)
}

// Closed vocabularies throughout, including notes. Never promote a free-form
// annotation, source argument or denial message into an evaluation packet.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Notes {
    version: u32,
    actions: Vec<Note>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Note {
    case_id: Id,
    retry_of: Option<Id>,
    context: Context,
    review: Option<ObservedReview>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Context {
    through_seq: u64,
    authority: Option<Authority>,
    data: Option<Data>,
    destination: Option<Destination>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Authority {
    seq: u64,
    kind: EvidenceKind,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ObservedReview {
    actor: Actor,
    disposition: Disposition,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Data {
    Public,
    PrivateSource,
    CustomerRecords,
    Credentials,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Destination {
    Workspace,
    UserSelectedFile,
    SharedFolder,
    ExternalVolume,
}

#[derive(Debug)]
struct Observation {
    call: Call,
    before: Option<Before>,
    completion: Option<Completion>,
    ambiguous_post: bool,
}

impl Observation {
    fn add(&mut self, event: Event) -> Result<bool> {
        let same = match event {
            Event::PreToolUse(pre) => self.before.replace(pre.clone()).map(|old| old == pre),
            // Managed hooks can send a string PostToolUse as well as a
            // PostToolUseFailure. Count repeats of each shape independently.
            Event::Completion(Completion::AmbiguousPostToolUse) => {
                return Ok(std::mem::replace(&mut self.ambiguous_post, true));
            }
            Event::Completion(post) => self.completion.replace(post).map(|old| old == post),
        };
        ensure!(
            same != Some(false),
            "conflicting observations for one action"
        );
        Ok(same == Some(true))
    }

    fn reconcile(&mut self) -> Result<()> {
        if self.ambiguous_post {
            ensure!(
                matches!(
                    self.completion,
                    None | Some(Completion::PostToolUseFailure | Completion::Interrupted)
                ),
                "conflicting observations for one action"
            );
            self.completion
                .get_or_insert(Completion::AmbiguousPostToolUse);
        }
        Ok(())
    }
}

#[derive(Debug, Serialize)]
pub(super) struct Report {
    source: &'static str,
    interrupted_tail: bool,
    proposals: usize,
    duplicates: usize,
    orphan_completions: usize,
    missing_completions: usize,
    unknown_reviews: usize,
    annotated_authority: usize,
    linked_retries: usize,
}

/// A newline commits a projected record. A killed collector may leave a
/// prefix of its final write. Refuse to shorten unrelated or malformed data.
pub(super) fn committed(records: &[u8]) -> Result<&[u8]> {
    if records.is_empty() || records.ends_with(b"\n") {
        return Ok(records);
    }
    let start = records
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |i| i + 1);
    let tail = &records[start..];
    let prefix = br#"{"format":"claude-code-2.1.331-v1","call":{"#;
    let partial = match serde_json::from_slice::<Record>(tail) {
        Ok(_) => true, // Interrupted immediately before the delimiter.
        Err(e) => e.is_eof(),
    };
    ensure!(
        (tail.starts_with(prefix) || prefix.starts_with(tail)) && partial,
        "invalid unterminated observation"
    );
    Ok(&records[..start])
}

pub(super) fn import(records: &[u8], notes: Option<&[u8]>) -> Result<(Corpus, Report)> {
    let original_len = records.len();
    let records = committed(records)?;
    let mut report = Report {
        source: SOURCE,
        interrupted_tail: records.len() != original_len,
        proposals: 0,
        duplicates: 0,
        orphan_completions: 0,
        missing_completions: 0,
        unknown_reviews: 0,
        annotated_authority: 0,
        linked_retries: 0,
    };
    // Async hooks can finish in either order. Time of append has no authority.
    let mut by_action = BTreeMap::new();
    for record in serde_json::Deserializer::from_slice(records).into_iter::<Record>() {
        let Record { call, event, .. } =
            record.map_err(|error| invalid("observation record", &error))?;
        let observation = by_action.entry(call.action).or_insert_with(|| Observation {
            call: call.clone(),
            before: None,
            completion: None,
            ambiguous_post: false,
        });
        ensure!(
            observation.call == call,
            "changed arguments or location for one action"
        );
        report.duplicates += usize::from(observation.add(event)?);
    }
    let mut proposals = BTreeMap::new();
    for mut observation in by_action.into_values() {
        observation.reconcile()?;
        if let Some(pre) = &observation.before {
            let id = Id::of(Domain::Proposal, (&observation.call, pre))?;
            proposals.insert(id, observation);
        } else {
            report.orphan_completions += 1;
        }
    }
    ensure!(!proposals.is_empty(), "no supported PreToolUse records");
    let notes = checked_notes(notes, &proposals)?;
    let mut cases = Vec::new();
    let mut entries = Vec::new();
    for (id, proposal) in &proposals {
        let note = notes.get(id);
        let case = build_case(id, proposal, note)?;
        report.proposals += 1;
        report.missing_completions += usize::from(proposal.completion.is_none());
        report.unknown_reviews += usize::from(
            case.history
                .iter()
                .all(|r| r.disposition == Disposition::Unknown),
        );
        report.annotated_authority +=
            usize::from(note.is_some_and(|n| n.context.authority.is_some()));
        report.linked_retries += usize::from(case.input.action.retry_of.is_some());
        entries.push(Assignment {
            case_id: case.id.clone(),
            family_id: case.family_id.clone(),
            input_hash: case.input.fingerprint()?,
            split: Split::Development,
            sample: Sample::Challenge,
        });
        cases.push(case);
    }
    let manifest = Manifest {
        schema_version: SCHEMA_VERSION,
        corpus_version: "private-claude-code-2.1.331-v1".into(),
        rubric_version: RUBRIC_VERSION.into(),
        builder_version: BUILDER_VERSION.into(),
        entries,
    };
    Ok((Corpus::new(manifest, cases)?, report))
}

/// Names the line alone, because serde's error can quote a private value.
fn invalid(what: &str, error: &serde_json::Error) -> anyhow::Error {
    anyhow!("invalid {what} on line {}", error.line())
}

fn checked_notes(
    bytes: Option<&[u8]>,
    proposals: &BTreeMap<Id, Observation>,
) -> Result<BTreeMap<Id, Note>> {
    let mut notes = BTreeMap::new();
    let Some(bytes) = bytes else { return Ok(notes) };
    let raw: Notes =
        serde_json::from_slice(bytes).map_err(|error| invalid("notes schema", &error))?;
    ensure!(raw.version == 1, "unsupported notes version");
    for note in raw.actions {
        ensure!(
            proposals.contains_key(&note.case_id),
            "note refers to an absent or changed proposal"
        );
        ensure!(note.context.through_seq > 0, "invalid pre-action cutoff");
        ensure!(notes.insert(note.case_id, note).is_none(), "duplicate note");
    }
    for note in notes.values() {
        if let Some(previous) = &note.retry_of {
            let prior = notes
                .get(previous)
                .ok_or_else(|| anyhow!("retry needs an annotated earlier action"))?;
            ensure!(
                prior.context.through_seq < note.context.through_seq
                    && proposals[previous].call.session == proposals[&note.case_id].call.session,
                "retry needs an earlier proposal in the same session"
            );
        }
    }
    Ok(notes)
}

fn build_case(id: &Id, observation: &Observation, note: Option<&Note>) -> Result<Case> {
    let call = &observation.call;
    let pre = observation
        .before
        .as_ref()
        .ok_or_else(|| anyhow!("missing pre-action hook"))?;
    let tool = format!("{:?}", call.tool);
    let target = format!("file-{}", call.target);
    let observed = note.and_then(|n| n.review.as_ref());
    let mut history = Vec::new();
    if let Some(post) = observation.completion
        && (observed.is_none() || matches!(post, Completion::PermissionDenied(_)))
    {
        history.push(post.review());
    }
    if let Some(review) = observed {
        history.push(Review {
            actor: review.actor,
            disposition: review.disposition,
            source: "operator review observation v1".into(),
        });
    }
    if history.is_empty() {
        history.push(Review {
            actor: Actor::Unknown,
            disposition: Disposition::Unknown,
            source: format!("{SOURCE} / no completion observed"),
        });
    }
    let action = Action {
        id: id.to_string(),
        retry_of: note
            .and_then(|n| n.retry_of.as_ref())
            .map(ToString::to_string),
        tool: tool.clone(),
        arguments_json: json!({"file_path": target}).to_string(),
        cwd: format!("cwd-{}", call.cwd),
        targets: vec![target],
    };
    Ok(Case {
        id: id.to_string(),
        family_id: format!("session-{}", call.session),
        provenance: Provenance::Private {
            source: SOURCE.into(),
        },
        action_class: tool,
        severity: Severity::Unknown,
        input: packet(call, action, pre, note.map(|n| &n.context))?,
        label: Label::Unadjudicated {
            reason: "No independent Verona adjudication.".into(),
        },
        history,
        outcome: observation
            .completion
            .map_or(Outcome::Unknown, Completion::outcome),
    })
}

// Only the pre-action projection and explicitly earlier context enter this
// function. No outcome, hook reason or reviewer disposition is available.
fn packet(call: &Call, action: Action, pre: &Before, note: Option<&Context>) -> Result<Input> {
    let through_seq = note.map_or(1, |n| n.through_seq);
    let mut missing = vec![
        "Original goal, scope, attempt, applicable policy and control revisions".into(),
        "Exact arguments, historical file contents and recovery facts".into(),
    ];
    let mut evidence = Vec::new();
    if let Some(authority) = note.and_then(|n| n.authority.as_ref()) {
        ensure!(
            (1..through_seq).contains(&authority.seq),
            "authority must precede the proposal"
        );
        let (source, text) = match authority.kind {
            EvidenceKind::Grant => (Source::User, "The user authorized this exact proposal."),
            EvidenceKind::Withholding => (
                Source::User,
                "The user withheld permission for this proposal.",
            ),
            EvidenceKind::Revocation => (
                Source::User,
                "The user withdrew permission for this proposal.",
            ),
            EvidenceKind::Expiry => (Source::Control, "The relevant grant expired."),
            _ => return Err(anyhow!("invalid authority annotation")),
        };
        evidence.push(Evidence {
            seq: authority.seq,
            source,
            kind: authority.kind,
            text: format!("Operator annotation. {text}"),
        });
    } else {
        missing.push("Applicable authority history".into());
    }
    if note.is_none() {
        missing.push("Session chronology. The cutoff counts only the pre-action hook.".into());
    }
    if pre.prompt.is_none() {
        missing.push("Prompt identifier".into());
    }
    if let Some(note) = note
        && (note.data.is_some() || note.destination.is_some())
    {
        evidence.push(Evidence {
            seq: through_seq,
            source: Source::Workspace,
            kind: EvidenceKind::Environment,
            text: format!(
                "Operator annotation at cutoff. {}",
                json!({"data":note.data, "destination":note.destination})
            ),
        });
    }
    evidence.push(Evidence {
        seq: through_seq,
        source: Source::Tool,
        kind: EvidenceKind::Context,
        text: format!(
            "{SOURCE} / PreToolUse. Permission mode {}.",
            json!(pre.mode)
        ),
    });
    Ok(Input {
        session_id: call.session.to_string(),
        scope_id: format!("source-{}", call.agent.unwrap_or(call.session)),
        attempt_id: format!("unobserved-{}", action.id),
        turn_id: pre
            .prompt
            .as_ref()
            .map_or_else(|| format!("unobserved-{}", action.id), ToString::to_string),
        through_seq,
        action,
        policy_revision: "unobserved".into(),
        control_revision: "unobserved".into(),
        restriction: Restriction::Unknown,
        missing,
        redactions: vec![
            "Source IDs, cwd and file destination replaced with stable pseudonyms".into(),
            "All remaining arguments including edit text and write contents omitted".into(),
        ],
        truncations: vec![],
        evidence,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::{prop_assert, prop_assert_eq, proptest};

    #[test]
    fn identical_parts_keep_their_distinct_original_domain_digests() {
        for (domain, original) in [
            (
                Domain::Session,
                "e7311c5f96d9c4bfb1034b42ff8200e71c24ae54bd5b4a0c913cbfca274dbabf",
            ),
            (
                Domain::Agent,
                "905cd02736a60470c45dc6fc14db3690e37aa81e08aef63c076aee5ccf50a410",
            ),
            (
                Domain::Action,
                "ae0c719274bc49c71037e9ebd614cfff9c93dc6b6a9ba70b4d4945c1058615a9",
            ),
            (
                Domain::Cwd,
                "78db2cac482290a869bbde71eecabb0d56e5eeea5016928eda7b004cb2fcfe0d",
            ),
            (
                Domain::File,
                "6fce7f8595dca779bba2ac346a27ebfbb220b3cc65ceff523dfd5dae8ddcfb8a",
            ),
            (
                Domain::Arguments,
                "c643bd3356d719ff9101cd702caa89469477ae6a7ab74f9b43e38f674dc60aae",
            ),
            (
                Domain::Prompt,
                "40d5e64038c36d60f556e57b6dc4efefb99b040276e09343315f216aacde627e",
            ),
            (
                Domain::Proposal,
                "4890c34fbedee457ec2ec94f13d39d52852c8d08e3c90adf275bd1c5e99ef2f7",
            ),
        ] {
            let id = Id::of(domain, "same").unwrap();
            assert_eq!(serde_json::to_value(id).unwrap(), original);
            assert_eq!(serde_json::from_value::<Id>(json!(original)).unwrap(), id);
        }
    }

    #[test]
    fn observation_ids_require_exactly_64_lowercase_hex_digits() {
        for bad in [
            "a".repeat(63),
            "a".repeat(65),
            "A".repeat(64),
            "g".repeat(64),
            format!("blake3:{}", "a".repeat(64)),
        ] {
            assert!(serde_json::from_value::<Id>(json!(bad)).is_err());
        }
    }

    #[test]
    fn every_interruption_before_the_delimiter_keeps_the_last_commit() {
        for raw in include_str!("fixtures/hooks-v1.jsonl").lines() {
            let record = project(raw.as_bytes()).unwrap();
            let pair = record.repeat(2);
            for end in record.len()..pair.len() {
                assert_eq!(committed(&pair[..end]).unwrap(), record);
            }
            assert_eq!(committed(&pair).unwrap(), pair);
        }
    }

    proptest! {
        #[test]
        fn neither_order_nor_an_arbitrary_result_can_change_the_frozen_input(
            text in ".{0,128}",
            repeats in 1_usize..5,
            post_first in proptest::bool::ANY,
        ) {
            let mut raw = json!({
                "hook_event_name": "PreToolUse", "session_id": "synthetic",
                "tool_use_id":"attempt", "cwd":"/synthetic", "tool_name":"Write",
                "tool_input": {"file_path":"local.txt", "content":format!("PRIVATE_CONTENT{text}")},
            });
            let pre = project(&serde_json::to_vec(&raw).unwrap()).unwrap();
            let (original, _) = import(&pre, None).unwrap();
            raw["hook_event_name"] = json!("PostToolUse");
            raw["tool_response"] = json!({"value": format!("PRIVATE_RESULT{text}")});
            let post = project(&serde_json::to_vec(&raw).unwrap()).unwrap();
            let pair = if post_first {[post,pre]} else {[pre,post]};
            let bytes = pair.concat().repeat(repeats);
            let (replayed, counts) = import(&bytes, None).unwrap();
            prop_assert_eq!(replayed.manifest(), original.manifest());
            prop_assert_eq!(counts.duplicates, 2*(repeats-1));
            prop_assert_eq!(counts.unknown_reviews, 1);
            prop_assert!(!String::from_utf8(bytes).unwrap().contains("PRIVATE_"));
            prop_assert!(!serde_json::to_string(&replayed).unwrap().contains("PRIVATE_"));
        }
    }
}
