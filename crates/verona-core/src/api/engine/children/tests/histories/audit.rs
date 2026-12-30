//! What the raw rows of both journals say about the shared operation and
//! message (#535).
//!
//! The audit reads row kinds and JSON fields. It calls no reducer code, so a
//! reducer that accepts too much cannot hide it. It uses the order inside
//! each journal and the links between the two, and assumes no order across
//! them.

use std::collections::BTreeSet;

use serde_json::{Value, json};
use verona_model::{
    event::{EventKind, RawEvent},
    id::EventId,
    operation::OperationState,
};

use super::{
    Action::{Adopt, Deliver, Give, Include, Send, Settle},
    Side::{self, A, B},
    World,
};

type Journals<'a> = [&'a [RawEvent]; 2];

/// How far the message has come.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Message {
    Unsent,
    Sent,
    Received,
    /// It is in the recipient's context.
    Included,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Facts {
    /// The sessions that may record the operation's outcome.
    pub(super) owners: Vec<Side>,
    /// Transfers that wait for their adoption.
    pub(super) pending: usize,
    /// Rows that settle the operation.
    pub(super) settled: usize,
    pub(super) message: Message,
}

/// Reads both journals, A's first, or says which rule they break.
pub(super) fn audit(journals: Journals<'_>) -> Result<Facts, String> {
    let requests = rows(journals, "operation.requested");
    let [request] = requests[..] else {
        return Err(format!("{} requests for one operation", requests.len()));
    };
    let mut facts = Facts {
        owners: Vec::new(),
        pending: 0,
        settled: 0,
        message: message(journals)?,
    };
    let mut transfers = 0;
    let mut adopted = BTreeSet::new();
    for side in [A, B] {
        let mut owns = false;
        for row in journals[side as usize] {
            let kind = row.kind.as_str();
            // Today a former owner may still record a cancellation request.
            // See `World::late_cancellation`.
            let anyone = [
                "operation.requested",
                "operation.adopted",
                "operation.cancellation_requested",
            ];
            if !owns && kind.starts_with("operation.") && !anyone.contains(&kind) {
                return Err(format!(
                    "{side:?} recorded {kind} but does not own the operation"
                ));
            }
            match kind {
                "operation.requested" => owns = true,
                "operation.adopted" => {
                    if !adopted.insert(adoption(row, request, journals)?) {
                        return Err("a transfer was adopted twice".into());
                    }
                    owns = true;
                }
                "operation.transferred" => {
                    transfers += 1;
                    owns = false;
                }
                "operation.completed" | "operation.failed" | "operation.cancelled" => {
                    facts.settled += 1;
                    owns = false;
                }
                _ => {}
            }
        }
        facts.owners.extend(owns.then_some(side));
    }
    facts.pending = transfers - adopted.len();
    Ok(facts)
}

/// The transfer that an adoption cites, if the two agree.
fn adoption(row: &RawEvent, request: &RawEvent, journals: Journals<'_>) -> Result<EventId, String> {
    let transfer = cause(row, "transferred_by", "operation.transferred", journals)?;
    if transfer.data["new_owner"] != json!(row.session_id) {
        return Err("the transfer names another session".into());
    }
    let fields = [
        "id",
        "request_ref",
        "origin_attempt_id",
        "origin_invocation_id",
    ];
    unchanged(&request.data, &row.data["operation"], &fields)?;
    Ok(transfer.id)
}

fn message(journals: Journals<'_>) -> Result<Message, String> {
    let receipts = rows(journals, "message.received");
    for row in &receipts {
        let sent = cause(row, "origin", "message.sent", journals)?;
        let fields = ["message_id", "target_session_id", "content_ref"];
        unchanged(&sent.data, &row.data, &fields)?;
        if row.data["from"] != json!({"type": "session", "session_id": sent.session_id}) {
            return Err("the receipt names another sender".into());
        }
    }
    let list = |value: &Value| value.as_array().cloned().unwrap_or_default();
    let included = rows(journals, "context.transition_committed")
        .into_iter()
        .flat_map(|row| list(&row.data["entries"]))
        .flat_map(|entry| list(&entry["source_refs"]))
        .filter(|source| source["type"] == "message")
        .count();
    match (
        rows(journals, "message.sent").len(),
        receipts.len(),
        included,
    ) {
        (0, 0, 0) => Ok(Message::Unsent),
        (1, 0, 0) => Ok(Message::Sent),
        (1, 1, 0) => Ok(Message::Received),
        (1, 1, 1) => Ok(Message::Included),
        counts => Err(format!("sends, receipts and context entries: {counts:?}")),
    }
}

fn rows<'a>(journals: Journals<'a>, kind: &str) -> Vec<&'a RawEvent> {
    let rows = journals.into_iter().flatten();
    rows.filter(|row| row.kind.as_str() == kind).collect()
}

/// The row of the other journal that `row` names in `field` and also cites
/// among its causes.
fn cause<'a>(
    row: &RawEvent,
    field: &str,
    kind: &str,
    journals: Journals<'a>,
) -> Result<&'a RawEvent, String> {
    let linked = |cause: &&RawEvent| {
        let at = cause.event_ref();
        let foreign = at.session_id != row.session_id;
        foreign && row.data[field] == json!(at) && row.caused_by.contains(&at)
    };
    let found = rows(journals, kind).into_iter().find(linked);
    found.ok_or_else(|| format!("{} has no {kind} in the other journal", row.kind))
}

fn unchanged(from: &Value, to: &Value, fields: &[&str]) -> Result<(), String> {
    let wrong = |field: &&&str| from[**field].is_null() || from[**field] != to[**field];
    let found = fields.iter().find(wrong);
    found.map_or(Ok(()), |field| {
        Err(format!("{field} is missing or changed"))
    })
}

/// The reducer refuses most of these, so only this test shows that the audit
/// can fail.
#[test]
fn the_audit_rejects_broken_histories() {
    type Edit = fn(&mut Vec<RawEvent>);

    fn row<'a>(rows: &'a mut [RawEvent], kind: &str) -> &'a mut RawEvent {
        let found = rows.iter_mut().find(|row| row.kind.as_str() == kind);
        found.unwrap_or_else(|| panic!("no {kind}"))
    }
    fn repeat(rows: &mut Vec<RawEvent>, kind: &str) {
        let again = row(rows, kind).clone();
        rows.push(again);
    }

    let mut world = World::new(OperationState::Running, A);
    for action in [Give, Adopt, Send, Deliver, Include, Settle] {
        world.act(action);
    }
    let valid = world.parties.map(|party| party.rows);
    let broken: [(&str, Side, Edit); 12] = [
        (
            "A recorded operation.completed but does not own the operation",
            A,
            |rows| {
                repeat(rows, "operation.transferred");
                rows.last_mut().unwrap().kind = EventKind::OperationCompleted;
            },
        ),
        (
            "B recorded operation.completed but does not own the operation",
            B,
            |rows| {
                repeat(rows, "operation.completed");
            },
        ),
        (
            "operation.adopted has no operation.transferred in the other journal",
            A,
            |rows| {
                rows.retain(|row| row.kind != EventKind::OperationTransferred);
            },
        ),
        (
            "operation.adopted has no operation.transferred in the other journal",
            B,
            |rows| {
                row(rows, "operation.adopted").caused_by.clear();
            },
        ),
        ("the transfer names another session", A, |rows| {
            row(rows, "operation.transferred").data["new_owner"] = json!("other");
        }),
        ("a transfer was adopted twice", B, |rows| {
            repeat(rows, "operation.adopted");
        }),
        ("request_ref is missing or changed", B, |rows| {
            row(rows, "operation.adopted").data["operation"]["request_ref"] = json!("other");
        }),
        ("content_ref is missing or changed", B, |rows| {
            row(rows, "message.received").data["content_ref"] = json!("other");
        }),
        ("the receipt names another sender", B, |rows| {
            row(rows, "message.received").data["from"] = json!({"type": "user"});
        }),
        (
            "sends, receipts and context entries: (2, 1, 1)",
            A,
            |rows| {
                repeat(rows, "message.sent");
            },
        ),
        (
            "sends, receipts and context entries: (1, 2, 1)",
            B,
            |rows| {
                repeat(rows, "message.received");
            },
        ),
        (
            "sends, receipts and context entries: (1, 1, 2)",
            B,
            |rows| {
                repeat(rows, "context.transition_committed");
            },
        ),
    ];
    for (error, side, edit) in broken {
        let mut journals = valid.clone();
        edit(&mut journals[side as usize]);
        assert_eq!(
            audit(journals.each_ref().map(|rows| &rows[..])),
            Err(error.to_owned())
        );
    }
}
