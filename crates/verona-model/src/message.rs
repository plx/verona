//! Incoming and outgoing message records. Owned by #88.
//!
//! Spec 12.3 keeps three facts about a message separate:
//!
//! 1. It was durably received: [`MessageReceived`].
//! 2. It appeared in a particular invocation input: [`MessagePresented`].
//! 3. It was answered, incorporated, superseded, or dismissed:
//!    [`MessageHandled`].
//!
//! A single `delivered` flag cannot represent them. Messages from outside the
//! model loop are entries anchored to the session (4.6), carried across
//! every fold, rewind, unwind, and new epoch until a disposition is
//! recorded. Recording one removes what the user or another agent said from
//! the model's view, so it is a proposal decided under the session's
//! approval mode (section 7).
//!
//! Spec 14.2 gives the cross-session protocol: the sender commits
//! [`MessageSent`] with a stable message id, and the receiver commits
//! [`MessageReceived`] naming that id and its originating event.

use serde::{Deserialize, Serialize};

use crate::id::{AttemptId, InvocationId, MessageId, ObjectRef, ProposalId, SessionId};
use crate::refs::{ActorRef, EntryRef, EventRef};

/// The record that a message was durably received. Spec 12.3 and 14.2.
///
/// The target attempt is routing context. Its closure is not grounds to
/// erase the message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageReceived {
    /// The message's identity. For a message from another session it is the
    /// id the sender chose, so repeated transport delivery can be
    /// deduplicated.
    pub message_id: MessageId,
    /// Who sent it: the user, another session, or an outside party.
    pub from: ActorRef,
    /// The session the message is addressed to.
    pub target_session_id: SessionId,
    /// The attempt the message is addressed to, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_attempt_id: Option<AttemptId>,
    /// The event that originated the message, such as the sender's
    /// `message.sent`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<EventRef>,
    /// The message this one replies to, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_reply_to: Option<MessageId>,
    /// The message content, as an immutable object.
    pub content_ref: ObjectRef,
}

/// The record that a message was sent to another session. Spec 14.2.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageSent {
    /// The stable id the receiver will record.
    pub message_id: MessageId,
    /// The session the message is addressed to.
    pub target_session_id: SessionId,
    /// The attempt in the target session the message is addressed to, if
    /// any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_attempt_id: Option<AttemptId>,
    /// The message this one replies to, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_reply_to: Option<MessageId>,
    /// The message content, as an immutable object.
    pub content_ref: ObjectRef,
}

/// The record that a message appeared in an invocation input. Spec 12.3.
///
/// A pending message selected for the model is committed as an entry before
/// the next invocation starts, and the invocation's input names it among its
/// included sources (13.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessagePresented {
    /// The message that was presented.
    pub message_id: MessageId,
    /// The invocation whose input included it.
    pub invocation_id: InvocationId,
    /// The context entry that carried it.
    pub entry: EntryRef,
}

/// How a message was handled. Spec 4.6 and 12.3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageDisposition {
    /// The message was answered.
    Answered,
    /// What the message asked for has been taken into the work, for
    /// example into a goal or a stated fact.
    Incorporated,
    /// A later message replaced it.
    Superseded,
    /// It was explicitly dismissed.
    Dismissed,
}

/// The record that a message was handled. Spec 4.6 and 12.3.
///
/// After this, the message's anchored entry may leave the live context
/// without a carried copy. The disposition was proposed and decided under
/// the session's approval mode, and `proposal_id` names that proposal.
///
/// ```
/// use verona_model::message::{MessageDisposition, MessageHandled};
/// # use verona_model::id::{IdGen, SequentialIdGen};
/// # let ids = SequentialIdGen::new();
///
/// let handled = MessageHandled {
///     message_id: ids.next_id(),
///     disposition: MessageDisposition::Incorporated,
///     proposal_id: ids.next_id(),
/// };
/// let json = serde_json::to_value(&handled).unwrap();
/// assert_eq!(json["disposition"], "incorporated");
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageHandled {
    /// The message that was handled.
    pub message_id: MessageId,
    /// How it was handled.
    pub disposition: MessageDisposition,
    /// The disposition proposal that was accepted.
    pub proposal_id: ProposalId,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id::{EntryId, EventId, IdGen, SequentialIdGen};

    fn round_trip<T>(value: &T) -> serde_json::Value
    where
        T: Serialize + for<'de> Deserialize<'de> + PartialEq + std::fmt::Debug,
    {
        let json = serde_json::to_value(value).unwrap();
        let back: T = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(&back, value);
        json
    }

    #[test]
    fn received_round_trips_with_and_without_routing() {
        let ids = SequentialIdGen::new();
        let sender: SessionId = ids.next_id();
        let target: SessionId = ids.next_id();
        let message_id: MessageId = ids.next_id();

        let from_user = MessageReceived {
            message_id,
            from: ActorRef::User,
            target_session_id: target,
            target_attempt_id: None,
            origin: None,
            in_reply_to: None,
            content_ref: ObjectRef::of(b"do not touch the tests"),
        };
        let json = round_trip(&from_user);
        assert_eq!(json["from"]["type"], "user");
        for absent in ["target_attempt_id", "origin", "in_reply_to"] {
            assert!(json.get(absent).is_none(), "{absent}");
        }

        let from_child = MessageReceived {
            message_id: ids.next_id(),
            from: ActorRef::Session { session_id: sender },
            target_attempt_id: Some(ids.next_id()),
            origin: Some(EventRef {
                session_id: sender,
                event_id: ids.next_id::<EventId>(),
            }),
            in_reply_to: Some(message_id),
            ..from_user
        };
        round_trip(&from_child);
    }

    #[test]
    fn sent_round_trips() {
        let ids = SequentialIdGen::new();
        round_trip(&MessageSent {
            message_id: ids.next_id(),
            target_session_id: ids.next_id(),
            target_attempt_id: Some(ids.next_id()),
            in_reply_to: Some(ids.next_id()),
            content_ref: ObjectRef::of(b"result"),
        });
    }

    #[test]
    fn presented_round_trips() {
        let ids = SequentialIdGen::new();
        let session_id: SessionId = ids.next_id();
        round_trip(&MessagePresented {
            message_id: ids.next_id(),
            invocation_id: ids.next_id(),
            entry: EntryRef {
                session_id,
                entry_id: ids.next_id::<EntryId>(),
            },
        });
    }

    #[test]
    fn every_disposition_has_its_spec_name() {
        let ids = SequentialIdGen::new();
        for (disposition, name) in [
            (MessageDisposition::Answered, "answered"),
            (MessageDisposition::Incorporated, "incorporated"),
            (MessageDisposition::Superseded, "superseded"),
            (MessageDisposition::Dismissed, "dismissed"),
        ] {
            assert_eq!(round_trip(&disposition), name);
            let json = round_trip(&MessageHandled {
                message_id: ids.next_id(),
                disposition,
                proposal_id: ids.next_id(),
            });
            assert_eq!(json["disposition"], name);
        }
        assert!(serde_json::from_str::<MessageDisposition>(r#""delivered""#).is_err());
    }
}
