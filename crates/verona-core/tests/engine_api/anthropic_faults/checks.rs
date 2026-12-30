//! What must hold after a case. Owned by #537.
//!
//! The checks compare what the server got and sent with the journal's rows
//! and objects, read as plain JSON. They take the expected content from the
//! frames that the server sent. They call neither the decoder nor the code
//! that decides about a retry or a failure.

use std::ops::RangeInclusive;
use std::time::Duration;

use serde_json::Value;
use verona_model::{
    event::RawEvent,
    id::{ObjectRef, Seq},
};
use verona_store::objects::ObjectStore;

use super::case::{
    Act, Case, Content, Ending, Frame, MAX_SENDS, Reply, Spot, Turn, When, answer, content, word,
    words,
};
use super::server::Exchange;

/// What a case left behind.
pub(super) struct Evidence<'a> {
    pub(super) case: &'a Case,
    /// How the run ended.
    pub(super) ended: Ending,
    /// Every request, in order. The last is the follow-up's.
    pub(super) exchanges: &'a [Exchange],
    pub(super) rows: &'a [RawEvent],
    pub(super) objects: &'a dyn ObjectStore,
    /// How often the tool ran.
    pub(super) tool_runs: usize,
}

/// What the journal says about one invocation.
struct Invocation {
    id: Value,
    request: String,
    /// Where the journal says that a send is about to happen.
    intended: Vec<Seq>,
    attempts: Vec<Value>,
    output: Option<Value>,
    failure: Option<Value>,
}

impl Evidence<'_> {
    pub(super) fn check(&self) {
        let invocations = self.invocations();
        let faulty = usize::from(self.case.turn == Turn::Second);
        let mut requests = (1..).zip(self.exchanges);
        // The requests whose answers belong in the context.
        let mut kept = Vec::new();
        for (index, invocation) in invocations.iter().enumerate() {
            let sends: Vec<_> = requests.by_ref().take(invocation.intended.len()).collect();
            assert_eq!(
                sends.len(),
                invocation.intended.len(),
                "an intended send is missing"
            );
            assert_eq!(
                sends.len(),
                invocation.attempts.len(),
                "a send has no recorded result"
            );
            // An interrupt that lost the race can still stop the run after
            // the whole answer.
            let lost = self.case.ending() == Ending::Raced && invocation.output.is_some();
            let (ended, refusals) = if index == faulty {
                let ended = if lost { Ending::Completed } else { self.ended };
                (ended, self.case.before.len())
            } else {
                (Ending::Completed, 0)
            };
            for (k, &(n, sent)) in sends.iter().enumerate() {
                assert_eq!(
                    sent.body, invocation.request,
                    "request {n} is not the frozen one"
                );
                assert!(
                    invocation.intended[k] <= sent.journal,
                    "request {n} left before the journal said so"
                );
                let refused = k < refusals;
                self.check_attempt(
                    n,
                    sent,
                    k,
                    (!refused).then_some(ended),
                    &invocation.attempts[k],
                );
            }
            let (n, sent) = *sends.last().expect("an invocation sends its request");
            if self.check_end(invocation, n, sent, ended) {
                kept.push(n);
            }
            self.check_entry(invocation, n, kept.contains(&n));
        }
        assert!(
            requests.next().is_none(),
            "the journal doesn't know of a request"
        );
        for (n, sent) in (1..).zip(self.exchanges) {
            self.check_request(n, sent, &kept);
        }
        self.check_tool();
    }

    fn json(&self, reference: &Value) -> Value {
        json(self.objects, reference)
    }

    fn invocations(&self) -> Vec<Invocation> {
        let mut found: Vec<Invocation> = Vec::new();
        for row in self.rows {
            if row.kind.as_str() == "invocation.prepared" {
                found.push(Invocation {
                    id: row.data["invocation_id"].clone(),
                    request: text(self.objects, &row.data["request_ref"]),
                    intended: Vec::new(),
                    attempts: Vec::new(),
                    output: None,
                    failure: None,
                });
            }
            let step = &row.data["progress"];
            let Some(kind) = step["type"].as_str() else {
                continue;
            };
            let last = found.last_mut().expect("a request is prepared first");
            assert_eq!(
                last.id, row.data["invocation_id"],
                "two invocations overlap"
            );
            assert!(
                last.output.is_none() && last.failure.is_none(),
                "{kind} follows the end of its invocation"
            );
            match kind {
                "dispatch_intended" => last.intended.push(row.seq),
                "dispatch_attempted" => last.attempts.push(self.json(&step["attempt_ref"])),
                "acknowledged" => {}
                "output_received" => last.output = Some(self.json(&step["output_ref"])),
                "failed" => last.failure = Some(self.json(&step["error_ref"])),
                other => panic!("unexpected step {other}"),
            }
        }
        found
    }

    /// Checks the record of send `k` of an invocation, which was request `n`.
    /// `ended` is `None` for a send that the case refuses.
    fn check_attempt(
        &self,
        n: usize,
        sent: &Exchange,
        k: usize,
        ended: Option<Ending>,
        attempt: &Value,
    ) {
        let outcome = &attempt["outcome"];
        let expected = match ended {
            None if k + 1 < MAX_SENDS => "retry_scheduled",
            Some(Ending::Completed) => "succeeded",
            None | Some(Ending::Failed | Ending::Interrupted | Ending::Raced) => "gave_up",
        };
        assert_eq!(outcome["type"], expected, "send {n}: {outcome}");
        if expected == "succeeded" {
            return;
        }
        // The provider's id for a send that got headers. An interrupt is
        // nothing that the provider reported.
        let error = self.json(&outcome["error_ref"]);
        let reported =
            !matches!(sent.reply, Some(Reply::NoResponse)) && ended != Some(Ending::Interrupted);
        let id = reported.then(|| format!("req_{n}"));
        assert_eq!(
            error["request_id"].as_str(),
            id.as_deref(),
            "send {n}: {error}"
        );
        if expected == "retry_scheduled" {
            let delay = backoff(attempt).expect("a delay").as_millis();
            match sent.reply {
                Some(Reply::Status(_, Some(hint))) => assert_eq!(
                    delay,
                    u128::from(hint),
                    "the wait that the server asked for"
                ),
                Some(Reply::Status(_, None) | Reply::NoResponse | Reply::Answer { .. }) | None => {
                    assert!(delay >= 500 << k, "{delay} ms before retry {}", k + 1);
                }
            }
        }
    }

    /// Checks how an invocation ended, where `n` was its last request.
    /// Returns whether its answer belongs in the context.
    fn check_end(&self, invocation: &Invocation, n: usize, sent: &Exchange, ended: Ending) -> bool {
        let call = matches!(sent.reply, Some(Reply::Answer { call: true, .. }));
        let frames = answer(n, call);
        if ended == Ending::Completed {
            let length: usize = frames.iter().map(|frame| frame.bytes.len()).sum();
            assert_eq!(
                sent.sent, length,
                "request {n} completed on part of an answer"
            );
            let output = invocation
                .output
                .as_ref()
                .expect("the invocation completed");
            assert_eq!(decoded(n, output), content(&frames));
            return true;
        }
        assert!(
            invocation.output.is_none(),
            "request {n} counts as answered"
        );
        let failure = invocation.failure.as_ref().expect("the invocation failed");
        let interrupted = ended == Ending::Interrupted;
        assert_eq!(failure["interrupted"] == true, interrupted, "{failure}");
        let partial = decoded(n, &failure["partial"]);
        let arrived = self
            .arrived(sent.reply, &frames)
            .map(|k| content(&frames[..k]));
        let arrived: Vec<Content> = arrived.collect();
        assert!(
            arrived.contains(&partial),
            "{partial:?} is none of {arrived:?}"
        );
        // The engine keeps an interrupted answer only for a finished tool
        // call, with the text before it.
        interrupted && partial.is_some_and(|blocks| matches!(blocks[..], [_, (_, true)]))
    }

    /// How many whole frames the client had when the answer ended. An
    /// interrupt that raced with the answer leaves several possibilities.
    fn arrived(&self, reply: Option<Reply>, frames: &[Frame]) -> RangeInclusive<usize> {
        let Some(Reply::Answer { hold, cut, .. }) = reply else {
            return 0..=0;
        };
        let end = cut.map_or(frames.len(), |cut| cut.at.frame.min(frames.len()));
        let held = hold.map_or(end, Spot::whole_frames);
        match self.case.act {
            Act::Interrupt(When::Released { .. }) => held..=end,
            Act::Interrupt(_) => held..=held,
            Act::Nothing | Act::Plan(_) if self.case.times_out() => held..=held,
            Act::Nothing | Act::Plan(_) => end..=end,
        }
    }

    /// The context names the invocation as the source of its own words, once.
    fn check_entry(&self, invocation: &Invocation, n: usize, kept: bool) {
        let entries = self
            .rows
            .iter()
            .filter_map(|row| row.data["entries"].as_array());
        let sourced: Vec<String> = entries
            .flatten()
            .filter(|entry| entry["source_refs"][0]["invocation_id"] == invocation.id)
            .map(|entry| self.json(&entry["content_ref"]).to_string())
            .collect();
        assert_eq!(sourced.len(), usize::from(kept), "entries from request {n}");
        for text in sourced {
            self.check_words(&text, &[n]);
        }
    }

    /// `text` holds every word of the answers to `kept`, and no other.
    fn check_words(&self, text: &str, kept: &[usize]) {
        for (n, sent) in (1..).zip(self.exchanges) {
            let Some(Reply::Answer { call, .. }) = sent.reply else {
                continue;
            };
            for word in (0..words(call)).map(|k| word(n, k)) {
                assert_eq!(text.contains(&word), kept.contains(&n), "{word} in {text}");
            }
        }
    }

    fn check_request(&self, n: usize, sent: &Exchange, kept: &[usize]) {
        assert!(
            sent.head.starts_with("POST /v1/messages HTTP/1.1\r\n"),
            "{}",
            sent.head
        );
        assert!(
            sent.head.contains("\r\nx-api-key: fake-key\r\n"),
            "{}",
            sent.head
        );
        assert!(
            sent.head.contains("\r\nanthropic-version: "),
            "{}",
            sent.head
        );
        let earlier: Vec<usize> = kept.iter().copied().filter(|&k| k < n).collect();
        self.check_words(&sent.body, &earlier);
        // Each tool call has its result in the next message.
        let body: Value = serde_json::from_str(&sent.body).expect("a JSON request");
        let mut open = Vec::new();
        for message in body["messages"].as_array().expect("messages") {
            let blocks = message["content"].as_array().expect("blocks");
            let ids = |kind: &str, key: &str| -> Vec<Value> {
                let blocks = blocks.iter().filter(|block| block["type"] == kind);
                blocks.map(|block| block[key].clone()).collect()
            };
            assert_eq!(ids("tool_result", "tool_use_id"), open, "request {n}");
            open = ids("tool_use", "id");
            for result in blocks.iter().filter(|block| block["type"] == "tool_result") {
                assert_eq!(result["is_error"] == true, self.tool_runs == 0, "{result}");
            }
        }
        assert!(open.is_empty(), "request {n} leaves a call open");
    }

    /// The tool runs once if its call arrived whole, nobody interrupted the
    /// answer, and the mode still allows it.
    fn check_tool(&self) {
        let allowed = match self.case.turn {
            Turn::First => {
                self.ended == Ending::Completed && !matches!(self.case.act, Act::Plan(_))
            }
            Turn::Second => true,
        };
        assert_eq!(self.tool_runs, usize::from(allowed), "the tool's runs");
        let mut kinds = self.rows.iter().map(|row| row.kind.as_str());
        if kinds.any(|kind| kind == "control.cancellation_requested") {
            assert!(
                !kinds.any(|kind| kind == "operation.started"),
                "started after an interrupt"
            );
        }
    }
}

/// The object that a journal row names.
pub(super) fn json(objects: &dyn ObjectStore, reference: &Value) -> Value {
    serde_json::from_str(&text(objects, reference)).expect("a JSON object")
}

fn text(objects: &dyn ObjectStore, reference: &Value) -> String {
    let reference: ObjectRef = serde_json::from_value(reference.clone()).expect("a reference");
    let object = objects.get(reference.as_digest());
    let object = object.expect("a journaled object is stored");
    String::from_utf8(object.bytes).expect("a text object")
}

/// The wait that a recorded send leads to, if the engine is to retry it.
pub(super) fn backoff(attempt: &Value) -> Option<Duration> {
    let outcome = &attempt["outcome"];
    (outcome["type"] == "retry_scheduled")
        .then(|| serde_json::from_value(outcome["delay"].clone()).expect("a wait has a length"))
}

/// The content of a decoded answer to request `n`, as [`content`] gives it.
fn decoded(n: usize, response: &Value) -> Content {
    if response.is_null() {
        return None;
    }
    assert_eq!(
        response["response_id"],
        format!("msg_{n}"),
        "the output of another request"
    );
    let open = response["incomplete"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let blocks = response["blocks"].as_array().cloned().unwrap_or_default();
    let text = |block: &Value| match (&block["text"], &block["arguments"]) {
        (Value::String(text), _) | (_, Value::String(text)) => text.clone(),
        (_, Value::Object(arguments)) if arguments.is_empty() => String::new(),
        (_, arguments) => arguments.to_string(),
    };
    let blocks = (0..).zip(&blocks);
    Some(
        blocks
            .map(|(i, block)| (text(block), !open.contains(&Value::from(i))))
            .collect(),
    )
}
