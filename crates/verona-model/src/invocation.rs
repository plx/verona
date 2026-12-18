//! Invocation inputs and invocation records. Owned by #88.
//!
//! Spec 13.1: the working context is not a complete API request. The exact
//! request also depends on the preamble, the model settings, rendering
//! decisions, and the provider protocol, so each model call freezes its
//! input as an [`InvocationInput`].
//!
//! Separate events record dispatch intent, any observed dispatch attempt,
//! and acknowledgments or responses. A prepared request is not evidence
//! that a model received it, and an attempted dispatch may have an unknown
//! acceptance outcome. [`DispatchStatus`] keeps those apart, and
//! [`InvocationRecord`] pairs a frozen input with what is known of its
//! dispatch.

use serde::{Deserialize, Serialize};

use crate::id::{EpochId, InvocationId, ObjectRef, RevisionId, Seq};
use crate::refs::{EntryRef, EventRef, SourceRef};

/// The wire format an adapter lowered an invocation's request in. Spec 13.1.
///
/// An adapter id names an adapter instance, not the format it speaks.
/// Bedrock and Vertex AI serve Claude over Messages, and Azure OpenAI and
/// Open Responses servers speak Responses. The format decides which
/// conversation rules apply when the invocation is replayed, such as when a
/// protocol group is complete. The set is closed, so every match on it names
/// every dialect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireDialect {
    /// Anthropic Messages.
    Messages,
    /// OpenAI Responses.
    Responses,
    /// OpenAI-compatible Chat Completions.
    ChatCompletions,
    /// Google Gemini `GenerateContent`.
    Gemini,
}

/// The frozen input of one model invocation. Spec 13.1.
///
/// The frontier, `observed_through_seq`, says which events were available
/// to the preparation step. It does not claim that every earlier event was
/// selected: `included_source_refs` and the frozen request establish the
/// exact content prepared for dispatch.
///
/// The model, effort, limits, and other request parameters, including the
/// role the model was chosen for and how it was resolved, are in the object
/// that `model_config_ref` names. The record holds no credentials or
/// incidental transport secrets (3.6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvocationInput {
    /// The invocation this input belongs to.
    pub invocation_id: InvocationId,
    /// The context revision the input was materialized from.
    pub context_revision_id: RevisionId,
    /// The epoch whose preamble the input used.
    pub epoch_id: EpochId,
    /// The epoch's preamble.
    pub preamble_ref: ObjectRef,

    /// The last event available to the preparation step.
    pub observed_through_seq: Seq,
    /// The sources of the content the input included.
    pub included_source_refs: Vec<SourceRef>,
    /// The control revision the input was prepared under (12.1).
    pub control_revision_ref: EventRef,

    /// The provider adapter that lowered the request.
    pub adapter_id: String,
    /// The adapter's version. A changed adapter can produce a different
    /// request from the same working context.
    pub adapter_version: String,
    /// The format the adapter declared for the model and lowered the
    /// request in. An input recorded before inputs carried it has none, and
    /// replay falls back to a rule on `adapter_id` (13.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wire_dialect: Option<WireDialect>,
    /// Model, effort, limits, and other request parameters.
    pub model_config_ref: ObjectRef,

    /// The semantic request body.
    pub request_ref: ObjectRef,
    /// Maps output blocks to context entries and source records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_map_ref: Option<ObjectRef>,
    /// Provider-bound content the adapter left out (4.5).
    #[serde(default)]
    pub omitted_bound_content: Vec<EntryRef>,
    /// Where cache breakpoints were placed, when recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_marks: Option<Vec<EntryRef>>,
    /// Anything the provider reports dropping or altering.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_transformations_ref: Option<ObjectRef>,
}

/// What is known about an invocation's dispatch. Spec 13.1 and 13.3.
///
/// The states follow the separate invocation events. Intent is persisted
/// before the network operation starts. After a crash the status stays
/// [`DispatchStatus::Unknown`] rather than claiming that transmission or
/// acceptance is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchStatus {
    /// The input is frozen and nothing has been sent. A request in this
    /// state is labeled as prepared, never as received by a model.
    #[default]
    Prepared,
    /// The harness recorded its intent to send the request.
    DispatchIntended,
    /// A dispatch attempt was observed. Acceptance is not yet known.
    DispatchAttempted,
    /// The provider acknowledged the request.
    Acknowledged,
    /// A response arrived. It establishes the input used for the inference.
    Responded,
    /// The invocation failed with a known error.
    Failed,
    /// Whether the provider accepted the request is not known, for example
    /// after a crash during dispatch.
    Unknown,
}

impl DispatchStatus {
    /// True for the statuses that confirm a model received the input: the
    /// provider acknowledged it or responded to it.
    ///
    /// This describes one status only. A later failure replaces the status
    /// but not the confirmation, so ask [`InvocationRecord::model_received`]
    /// whether an invocation's input was ever received.
    #[must_use]
    pub const fn confirms_receipt(self) -> bool {
        matches!(self, Self::Acknowledged | Self::Responded)
    }
}

/// One step in an invocation's dispatch, as recorded by an event. Spec 13.1
/// and 3.3.
///
/// Model output is recorded against the invocation input that produced it,
/// even if the current head has changed before the output is accepted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InvocationProgress {
    /// The harness is about to send the request.
    DispatchIntended,
    /// A dispatch attempt was observed.
    DispatchAttempted {
        /// The transport outcome and retry decision, when recorded.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attempt_ref: Option<ObjectRef>,
    },
    /// The provider acknowledged the request.
    Acknowledged,
    /// The model's output, as an immutable object.
    OutputReceived {
        /// The completed output.
        output_ref: ObjectRef,
    },
    /// The invocation failed with a known error.
    Failed {
        /// The error, as an immutable object.
        error_ref: ObjectRef,
    },
    /// Acceptance can no longer be determined.
    OutcomeUnknown,
}

impl InvocationProgress {
    /// The dispatch status this step leaves the invocation in.
    #[must_use]
    pub const fn status(&self) -> DispatchStatus {
        match self {
            Self::DispatchIntended => DispatchStatus::DispatchIntended,
            Self::DispatchAttempted { .. } => DispatchStatus::DispatchAttempted,
            Self::Acknowledged => DispatchStatus::Acknowledged,
            Self::OutputReceived { .. } => DispatchStatus::Responded,
            Self::Failed { .. } => DispatchStatus::Failed,
            Self::OutcomeUnknown => DispatchStatus::Unknown,
        }
    }
}

/// The payload of an invocation progress event. Spec 13.1.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvocationProgressed {
    /// The invocation the step belongs to.
    pub invocation_id: InvocationId,
    /// The step.
    pub progress: InvocationProgress,
}

/// A frozen input and what is known of its dispatch. Spec 13.1 and 13.3.
///
/// ```
/// use verona_model::invocation::{DispatchStatus, InvocationProgress, InvocationRecord};
/// # use verona_model::id::{IdGen, ObjectRef, Seq, SequentialIdGen};
/// # use verona_model::invocation::InvocationInput;
/// # use verona_model::refs::EventRef;
/// # let ids = SequentialIdGen::new();
/// # let input = InvocationInput {
/// #     invocation_id: ids.next_id(),
/// #     context_revision_id: ids.next_id(),
/// #     epoch_id: ids.next_id(),
/// #     preamble_ref: ObjectRef::of(b"preamble"),
/// #     observed_through_seq: Seq::new(200),
/// #     included_source_refs: vec![],
/// #     control_revision_ref: EventRef { session_id: ids.next_id(), event_id: ids.next_id() },
/// #     adapter_id: "anthropic".into(),
/// #     adapter_version: "1".into(),
/// #     wire_dialect: None,
/// #     model_config_ref: ObjectRef::of(b"config"),
/// #     request_ref: ObjectRef::of(b"request"),
/// #     source_map_ref: None,
/// #     omitted_bound_content: vec![],
/// #     cache_marks: None,
/// #     reported_transformations_ref: None,
/// # };
///
/// let mut record = InvocationRecord::prepared(input);
/// assert!(!record.model_received());
///
/// record.record(&InvocationProgress::DispatchIntended);
/// record.record(&InvocationProgress::Acknowledged);
/// assert!(record.model_received());
///
/// // The stream breaks after the provider accepted the request. The
/// // record still knows the input was received.
/// record.record(&InvocationProgress::Failed { error_ref: ObjectRef::of(b"reset") });
/// assert_eq!(record.status, DispatchStatus::Failed);
/// assert!(record.model_received());
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvocationRecord {
    /// The frozen input.
    pub input: InvocationInput,
    /// The latest dispatch status.
    pub status: DispatchStatus,
    /// True once the provider acknowledged or answered the request. A later
    /// failure or unknown outcome does not clear it, so acceptance evidence
    /// survives whatever happens after it.
    #[serde(default)]
    pub accepted: bool,
    /// Observed transport attempts with detail objects, in dispatch order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub transport_attempts: Vec<ObjectRef>,
    /// The model's output, once received.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_ref: Option<ObjectRef>,
    /// The error, if the invocation failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_ref: Option<ObjectRef>,
}

impl InvocationRecord {
    /// A record for an input that has been prepared and not sent.
    #[must_use]
    pub const fn prepared(input: InvocationInput) -> Self {
        Self {
            input,
            status: DispatchStatus::Prepared,
            accepted: false,
            transport_attempts: Vec::new(),
            output_ref: None,
            error_ref: None,
        }
    }

    /// The invocation's id.
    #[must_use]
    pub const fn invocation_id(&self) -> InvocationId {
        self.input.invocation_id
    }

    /// True when a model is known to have received this input: the
    /// provider acknowledged or answered it at some point, even if the
    /// invocation failed afterwards. A prepared request is never labeled as
    /// received (invariant 15 in spec 18.1).
    #[must_use]
    pub const fn model_received(&self) -> bool {
        self.accepted
    }

    /// Records one dispatch step: sets the status, remembers a confirmed
    /// receipt, and keeps any output or error the step carries.
    pub fn record(&mut self, progress: &InvocationProgress) {
        self.status = progress.status();
        if self.status.confirms_receipt() {
            self.accepted = true;
        }
        match progress {
            InvocationProgress::OutputReceived { output_ref } => {
                self.output_ref = Some(*output_ref);
            }
            InvocationProgress::Failed { error_ref } => self.error_ref = Some(*error_ref),
            InvocationProgress::DispatchAttempted { attempt_ref } => {
                self.transport_attempts.extend(*attempt_ref);
            }
            InvocationProgress::DispatchIntended
            | InvocationProgress::Acknowledged
            | InvocationProgress::OutcomeUnknown => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id::{EntryId, EventId, IdGen, SequentialIdGen, SessionId};

    fn round_trip<T>(value: &T) -> serde_json::Value
    where
        T: Serialize + for<'de> Deserialize<'de> + PartialEq + std::fmt::Debug,
    {
        let json = serde_json::to_value(value).unwrap();
        let back: T = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(&back, value);
        json
    }

    fn input(ids: &SequentialIdGen) -> InvocationInput {
        let session_id: SessionId = ids.next_id();
        let entry = |ids: &SequentialIdGen| EntryRef {
            session_id,
            entry_id: ids.next_id::<EntryId>(),
        };
        InvocationInput {
            invocation_id: ids.next_id(),
            context_revision_id: ids.next_id(),
            epoch_id: ids.next_id(),
            preamble_ref: ObjectRef::of(b"preamble"),
            observed_through_seq: Seq::new(200),
            included_source_refs: vec![
                SourceRef::Entry { entry: entry(ids) },
                SourceRef::Message {
                    message_id: ids.next_id(),
                },
            ],
            control_revision_ref: EventRef {
                session_id,
                event_id: ids.next_id::<EventId>(),
            },
            adapter_id: "anthropic-messages".into(),
            adapter_version: "0.1.0".into(),
            wire_dialect: Some(WireDialect::Messages),
            model_config_ref: ObjectRef::of(br#"{"model":"claude-opus-5-5"}"#),
            request_ref: ObjectRef::of(b"request"),
            source_map_ref: Some(ObjectRef::of(b"map")),
            omitted_bound_content: vec![entry(ids)],
            cache_marks: Some(vec![entry(ids), entry(ids)]),
            reported_transformations_ref: Some(ObjectRef::of(b"none")),
        }
    }

    #[test]
    fn input_round_trips_in_full_and_minimal_forms() {
        let ids = SequentialIdGen::new();
        let full = input(&ids);
        let json = round_trip(&full);
        assert_eq!(json["observed_through_seq"], 200);
        assert_eq!(json["wire_dialect"], "messages");

        let minimal = InvocationInput {
            wire_dialect: None,
            source_map_ref: None,
            omitted_bound_content: vec![],
            cache_marks: None,
            reported_transformations_ref: None,
            ..full
        };
        let json = round_trip(&minimal);
        for absent in [
            "wire_dialect",
            "source_map_ref",
            "cache_marks",
            "reported_transformations_ref",
        ] {
            assert!(json.get(absent).is_none(), "{absent}");
        }
        assert_eq!(json["omitted_bound_content"], serde_json::json!([]));
    }

    #[test]
    fn wire_dialects_have_their_names() {
        for (dialect, name) in [
            (WireDialect::Messages, "messages"),
            (WireDialect::Responses, "responses"),
            (WireDialect::ChatCompletions, "chat_completions"),
            (WireDialect::Gemini, "gemini"),
        ] {
            assert_eq!(round_trip(&dialect), name);
        }
        assert!(serde_json::from_str::<WireDialect>(r#""openai""#).is_err());
    }

    #[test]
    fn an_input_recorded_without_a_dialect_reads_back_byte_for_byte() {
        // Written by the harness before inputs recorded their dialect.
        let old = concat!(
            r#"{"invocation_id":"inv_00000000000170008000000000000001","#,
            r#""context_revision_id":"rev_00000000000270008000000000000002","#,
            r#""epoch_id":"epo_00000000000370008000000000000003","#,
            r#""preamble_ref":"blake3:944dea60a5facd39a314c69539aaf4b01a620146655ea3ec9077370669b4b5e5","#,
            r#""observed_through_seq":200,"included_source_refs":[],"#,
            r#""control_revision_ref":{"session_id":"ses_00000000000070008000000000000000","#,
            r#""event_id":"evt_00000000000670008000000000000006"},"#,
            r#""adapter_id":"azure.r.d","adapter_version":"1","#,
            r#""model_config_ref":"blake3:cc970cfc567a4b5f652c54d5a6127697acfa01c9a1858f7531b6677eabcf5b9a","#,
            r#""request_ref":"blake3:154b69cbf0aaa75b1d1af2d159ed0593c3449a125287ed064c23bfd7cad0a0f9","#,
            r#""omitted_bound_content":[]}"#,
        );
        let input: InvocationInput = serde_json::from_str(old).unwrap();
        assert_eq!(input.wire_dialect, None);
        assert_eq!(serde_json::to_string(&input).unwrap(), old);
        let record = InvocationRecord::prepared(input);
        let json = serde_json::to_string(&record).unwrap();
        assert!(json.contains(old), "{json}");
        let back: InvocationRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(back, record);
    }

    #[test]
    fn empty_cache_marks_differ_from_unrecorded_ones() {
        let ids = SequentialIdGen::new();
        let none_placed = InvocationInput {
            cache_marks: Some(vec![]),
            ..input(&ids)
        };
        let json = round_trip(&none_placed);
        assert_eq!(json["cache_marks"], serde_json::json!([]));
    }

    #[test]
    fn dispatch_statuses_have_their_names() {
        for (status, name, received) in [
            (DispatchStatus::Prepared, "prepared", false),
            (DispatchStatus::DispatchIntended, "dispatch_intended", false),
            (
                DispatchStatus::DispatchAttempted,
                "dispatch_attempted",
                false,
            ),
            (DispatchStatus::Acknowledged, "acknowledged", true),
            (DispatchStatus::Responded, "responded", true),
            (DispatchStatus::Failed, "failed", false),
            (DispatchStatus::Unknown, "unknown", false),
        ] {
            assert_eq!(round_trip(&status), name);
            assert_eq!(status.confirms_receipt(), received, "{name}");
        }
    }

    #[test]
    fn historical_dispatches_without_attempt_objects_remain_readable() {
        let old = serde_json::json!({"type":"dispatch_attempted"});
        let step: InvocationProgress = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(round_trip(&step), old);
        let mut record = InvocationRecord::prepared(input(&SequentialIdGen::new()));
        record.record(&step);
        assert_eq!(record.status, DispatchStatus::DispatchAttempted);
        assert_eq!(record.transport_attempts, []);
        assert!(round_trip(&record).get("transport_attempts").is_none());
    }

    proptest::proptest! {
        #[test]
        fn dispatch_history_retains_observed_references_in_order(
            observations in proptest::collection::vec(proptest::option::of(proptest::prelude::any::<u64>()), 0..64)
        ) {
            let mut record = InvocationRecord::prepared(input(&SequentialIdGen::new()));
            let mut expected = Vec::new();
            for sample in observations {
                let attempt_ref = sample.map(|value| ObjectRef::of(&value.to_le_bytes()));
                record.record(&InvocationProgress::DispatchIntended);
                record.record(&InvocationProgress::DispatchAttempted { attempt_ref });
                expected.extend(attempt_ref);
            }
            record.record(&InvocationProgress::OutcomeUnknown);
            proptest::prop_assert_eq!(&record.transport_attempts, &expected);
            proptest::prop_assert!(!record.model_received());
            round_trip(&record);
        }
    }

    #[test]
    fn progress_round_trips_and_maps_to_status() {
        let ids = SequentialIdGen::new();
        let invocation_id: InvocationId = ids.next_id();
        for progress in [
            InvocationProgress::DispatchIntended,
            InvocationProgress::DispatchAttempted { attempt_ref: None },
            InvocationProgress::Acknowledged,
            InvocationProgress::OutputReceived {
                output_ref: ObjectRef::of(b"out"),
            },
            InvocationProgress::Failed {
                error_ref: ObjectRef::of(b"429"),
            },
            InvocationProgress::OutcomeUnknown,
        ] {
            round_trip(&InvocationProgressed {
                invocation_id,
                progress: progress.clone(),
            });
            let mut record = InvocationRecord::prepared(input(&ids));
            record.record(&progress);
            assert_eq!(record.status, progress.status());
            round_trip(&record);
        }
        let json = round_trip(&InvocationProgress::OutcomeUnknown);
        assert_eq!(json, serde_json::json!({ "type": "outcome_unknown" }));
    }

    #[test]
    fn a_crash_after_intent_stays_unknown() {
        let ids = SequentialIdGen::new();
        let mut record = InvocationRecord::prepared(input(&ids));
        assert_eq!(record.invocation_id(), record.input.invocation_id);
        record.record(&InvocationProgress::DispatchIntended);
        record.record(&InvocationProgress::OutcomeUnknown);
        assert_eq!(record.status, DispatchStatus::Unknown);
        assert!(!record.model_received());
        assert_eq!(record.output_ref, None);

        record.record(&InvocationProgress::Failed {
            error_ref: ObjectRef::of(b"timeout"),
        });
        assert_eq!(record.error_ref, Some(ObjectRef::of(b"timeout")));
        let json = round_trip(&record);
        assert!(json.get("output_ref").is_none());
    }

    #[test]
    fn a_failure_after_acceptance_keeps_the_acceptance() {
        let ids = SequentialIdGen::new();
        for accepted_by in [
            InvocationProgress::Acknowledged,
            InvocationProgress::OutputReceived {
                output_ref: ObjectRef::of(b"partial"),
            },
        ] {
            for later in [
                InvocationProgress::Failed {
                    error_ref: ObjectRef::of(b"stream reset"),
                },
                InvocationProgress::OutcomeUnknown,
            ] {
                let mut record = InvocationRecord::prepared(input(&ids));
                record.record(&InvocationProgress::DispatchAttempted { attempt_ref: None });
                assert!(!record.model_received());
                record.record(&accepted_by);
                record.record(&later);
                assert_eq!(record.status, later.status());
                assert!(record.model_received(), "{accepted_by:?} then {later:?}");
                let json = round_trip(&record);
                assert_eq!(json["accepted"], true);
            }
        }
    }

    #[test]
    fn a_record_without_the_accepted_field_reads_as_not_accepted() {
        let ids = SequentialIdGen::new();
        let record = InvocationRecord::prepared(input(&ids));
        let mut json = serde_json::to_value(&record).unwrap();
        json.as_object_mut().unwrap().remove("accepted");
        let back: InvocationRecord = serde_json::from_value(json).unwrap();
        assert!(!back.model_received());
    }
}
