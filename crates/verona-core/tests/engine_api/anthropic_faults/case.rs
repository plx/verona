//! The generated cases, and the answers they break. Owned by #537.

use proptest::{prelude::*, sample::Index};

/// One run of two model requests, and what goes wrong in it. The server
/// answers the first request with text and a tool call, and the second, which
/// returns the tool's result, with text.
///
/// Its waits are plain numbers and not `Duration`s, so that a printed case
/// reads like the code that builds it.
#[derive(Debug, Clone)]
pub(super) struct Case {
    /// The request that the rest applies to.
    pub(super) turn: Turn,
    /// Sends of that request that fail before the model says anything. The
    /// engine sends it at most [`MAX_SENDS`] times.
    pub(super) before: Vec<Refusal>,
    pub(super) split: Split,
    pub(super) hold: Option<Hold>,
    /// Without one, the answer arrives whole.
    pub(super) cut: Option<Cut>,
    pub(super) act: Act,
}

/// The engine's limit on the sends of one invocation.
pub(super) const MAX_SENDS: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Turn {
    First,
    Second,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum Refusal {
    /// The server closes the connection without an answer.
    NoResponse,
    /// An error status, and the wait in milliseconds that the server asks for.
    Status(u16, Option<u64>),
    /// The answer ends before `message_start` is whole.
    Cut(Cut),
}

/// Where the HTTP chunks of an answer end.
#[derive(Debug, Clone, Copy)]
pub(super) enum Split {
    /// After each frame.
    Frames,
    /// After this many bytes, wherever that is.
    Every(usize),
}

/// The server stops sending at `at`, and goes on when the test says so.
#[derive(Debug, Clone, Copy)]
pub(super) struct Hold {
    pub(super) at: Spot,
    pub(super) wait: Wait,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum Spot {
    /// Before the response's headers.
    Headers,
    Body(At),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Wait {
    /// Less than the client's idle timeout.
    Secs(u64),
    /// Until the client gives up.
    Forever,
}

/// Where an answer ends, and how.
#[derive(Debug, Clone, Copy)]
pub(super) struct Cut {
    pub(super) at: At,
    pub(super) end: End,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum End {
    /// The connection closes in the middle of the HTTP body.
    Dropped,
    /// The HTTP body ends as it should, too early.
    Clean,
    /// The provider reports an error in the stream.
    ErrorEvent,
}

/// A place in an answer: a frame, by its position, and how much of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct At {
    pub(super) frame: usize,
    pub(super) part: Part,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Part {
    Start,
    Middle,
    /// All but the blank line that ends the frame.
    NoBlankLine,
}

/// What the user does while the request is under way.
#[derive(Debug, Clone, Copy)]
pub(super) enum Act {
    Nothing,
    Interrupt(When),
    /// Switch to plan mode, in which the tool may not run.
    Plan(When),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum When {
    /// While the server holds the answer back.
    Held,
    /// In the wait after this refusal, counted from zero.
    Backoff(usize),
    /// This many polls after the server went on. The end of the answer and
    /// the interrupt race, so either may win.
    Released { polls: u8 },
}

/// How the faulty request ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Ending {
    Completed,
    Failed,
    Interrupted,
    /// The interrupt raced with the end of the answer.
    Raced,
}

/// What the server does with one request.
#[derive(Debug, Clone, Copy)]
pub(super) enum Reply {
    NoResponse,
    Status(u16, Option<u64>),
    Answer {
        /// Whether the answer calls the tool.
        call: bool,
        split: Split,
        hold: Option<Spot>,
        cut: Option<Cut>,
    },
}

impl Case {
    /// Nothing goes wrong.
    pub(super) const fn healthy(turn: Turn) -> Self {
        Self {
            turn,
            before: Vec::new(),
            split: Split::Frames,
            hold: None,
            cut: None,
            act: Act::Nothing,
        }
    }

    pub(super) fn refused(mut self, before: &[Refusal]) -> Self {
        self.before = before.to_vec();
        self
    }

    pub(super) const fn split(mut self, bytes: usize) -> Self {
        self.split = Split::Every(bytes);
        self
    }

    pub(super) const fn cut(mut self, frame: usize, part: Part, end: End) -> Self {
        let at = At { frame, part };
        self.cut = Some(Cut { at, end });
        self
    }

    pub(super) const fn hold(mut self, at: Spot, wait: Wait) -> Self {
        self.hold = Some(Hold { at, wait });
        self
    }

    pub(super) const fn act(mut self, act: Act) -> Self {
        self.act = act;
        self
    }

    /// Whether the answer to the faulty request calls the tool.
    pub(super) fn calls(&self) -> bool {
        self.turn == Turn::First
    }

    /// Whether the server holds the answer until the client's idle timeout.
    pub(super) fn times_out(&self) -> bool {
        self.hold.is_some_and(|hold| hold.wait == Wait::Forever)
    }

    pub(super) fn ending(&self) -> Ending {
        let frames = answer(1, self.calls()).len();
        let fails = self.before.len() == MAX_SENDS
            || self.times_out()
            || self.cut.is_some_and(|cut| cut.at.frame < frames);
        match self.act {
            Act::Interrupt(When::Released { .. }) => Ending::Raced,
            Act::Interrupt(_) => Ending::Interrupted,
            Act::Nothing | Act::Plan(_) if fails => Ending::Failed,
            Act::Nothing | Act::Plan(_) => Ending::Completed,
        }
    }

    /// The server's part, one reply for each request that must arrive. The
    /// last one answers a follow-up message, after the run and a restart.
    pub(super) fn replies(&self) -> Vec<Reply> {
        let answer = |hold, cut| Reply::Answer {
            call: self.calls(),
            split: self.split,
            hold,
            cut,
        };
        let healthy = |call| Reply::Answer {
            call,
            split: Split::Frames,
            hold: None,
            cut: None,
        };
        let mut replies = Vec::new();
        if self.turn == Turn::Second {
            replies.push(healthy(true));
        }
        replies.extend(self.before.iter().map(|refusal| match *refusal {
            Refusal::NoResponse => Reply::NoResponse,
            Refusal::Status(code, wait) => Reply::Status(code, wait),
            Refusal::Cut(cut) => answer(None, Some(cut)),
        }));
        if self.before.len() < MAX_SENDS && !matches!(self.act, Act::Interrupt(When::Backoff(_))) {
            replies.push(answer(self.hold.map(|hold| hold.at), self.cut));
        }
        if self.turn == Turn::First && self.ending() == Ending::Completed {
            replies.push(healthy(false));
        }
        replies.push(healthy(false));
        replies
    }
}

/// One server-sent event of an answer.
pub(super) struct Frame {
    pub(super) bytes: String,
    adds: Adds,
}

/// What a frame adds to the decoded answer.
enum Adds {
    /// A `ping` or `message_stop`, which changes no content.
    Nothing,
    Start,
    Block,
    Words(String),
    CloseBlock,
    Usage,
}

impl Frame {
    fn new(data: &serde_json::Value, adds: Adds) -> Self {
        let name = data["type"].as_str().expect("an event has a type");
        Self {
            bytes: format!("event: {name}\ndata: {data}\n\n"),
            adds,
        }
    }

    /// Whether a client sees a live event for this frame.
    pub(super) fn is_shown(&self) -> bool {
        !matches!(self.adds, Adds::Nothing)
    }
}

/// A word that appears in the answer to request `n` and nowhere else.
pub(super) fn word(n: usize, k: usize) -> String {
    format!("word-{n}-{k}")
}

/// The number of words in an answer: two in its text, one in its tool call.
pub(super) const fn words(call: bool) -> usize {
    if call { 3 } else { 2 }
}

/// The answer to request `n`.
pub(super) fn answer(n: usize, call: bool) -> Vec<Frame> {
    use serde_json::json;
    let block = |index: usize, content: serde_json::Value| {
        Frame::new(
            &json!({"type":"content_block_start", "index":index, "content_block":content}),
            Adds::Block,
        )
    };
    let delta = |index: usize, kind: &str, field: &str, text: String| {
        Frame::new(
            &json!({"type":"content_block_delta", "index":index, "delta":{"type":kind, field:text}}),
            Adds::Words(text),
        )
    };
    let close = |index: usize| {
        Frame::new(
            &json!({"type":"content_block_stop", "index":index}),
            Adds::CloseBlock,
        )
    };
    let ping = || Frame::new(&json!({"type":"ping"}), Adds::Nothing);
    let mut frames = vec![
        ping(),
        Frame::new(
            &json!({"type":"message_start", "message":{
                "id":format!("msg_{n}"), "type":"message", "role":"assistant", "content":[],
                "model":"fixture-model", "usage":{"input_tokens":25, "output_tokens":1}}}),
            Adds::Start,
        ),
        block(0, json!({"type":"text", "text":""})),
        delta(0, "text_delta", "text", format!("日本語 {} ", word(n, 0))),
        ping(),
        delta(0, "text_delta", "text", word(n, 1)),
        close(0),
    ];
    if call {
        let arguments = json!({"note": word(n, 2)}).to_string();
        let (head, tail) = arguments.split_at(arguments.len() / 2);
        frames.extend([
            block(
                1,
                json!({"type":"tool_use", "id":format!("toolu_{n}"), "name":"mark", "input":{}}),
            ),
            delta(1, "input_json_delta", "partial_json", head.into()),
            delta(1, "input_json_delta", "partial_json", tail.into()),
            close(1),
        ]);
    }
    let reason = if call { "tool_use" } else { "end_turn" };
    frames.extend([
        Frame::new(
            &json!({"type":"message_delta", "delta":{"stop_reason":reason, "stop_sequence":null},
                "usage":{"output_tokens":15}}),
            Adds::Usage,
        ),
        Frame::new(&json!({"type":"message_stop"}), Adds::Nothing),
    ]);
    frames
}

/// The decoded content of some leading frames of an answer: for each block,
/// its text or its arguments, and whether it is finished. `None` before
/// `message_start`.
pub(super) type Content = Option<Vec<(String, bool)>>;

pub(super) fn content(frames: &[Frame]) -> Content {
    let mut started = false;
    let mut blocks: Vec<(String, bool)> = Vec::new();
    for frame in frames {
        match (&frame.adds, blocks.last_mut()) {
            (Adds::Start, _) => started = true,
            (Adds::Block, _) => blocks.push((String::new(), false)),
            (Adds::Words(more), Some((text, _))) => text.push_str(more),
            (Adds::CloseBlock, Some((_, finished))) => *finished = true,
            (Adds::Nothing | Adds::Usage, _) => {}
            (Adds::Words(_) | Adds::CloseBlock, None) => unreachable!("no block is open"),
        }
    }
    started.then_some(blocks)
}

impl Spot {
    /// How many frames of the answer are whole before this place.
    pub(super) fn whole_frames(self) -> usize {
        match self {
            Self::Headers => 0,
            Self::Body(at) => at.frame,
        }
    }
}

impl At {
    /// How many bytes of the answer come before this place. A frame past the
    /// last one is the answer's end.
    pub(super) fn offset(self, frames: &[Frame]) -> usize {
        let before = frames.iter().take(self.frame).map(|f| f.bytes.len());
        let inside = frames.get(self.frame).map_or(0, |frame| match self.part {
            Part::Start => 0,
            // Inside a character, if the frame has one of several bytes.
            Part::Middle => (1..frame.bytes.len())
                .find(|&byte| !frame.bytes.is_char_boundary(byte))
                .unwrap_or(frame.bytes.len() / 2),
            Part::NoBlankLine => frame.bytes.len() - 1,
        });
        before.sum::<usize>() + inside
    }
}

/// The first frame after `message_start`. From there on the engine doesn't
/// send the request again.
const AFTER_START: usize = 2;

fn part() -> impl Strategy<Value = Part> {
    prop::sample::select(vec![Part::Start, Part::Middle, Part::NoBlankLine])
}

fn end() -> impl Strategy<Value = End> {
    prop::sample::select(vec![End::Dropped, End::Clean, End::ErrorEvent])
}

/// An `error` event is a frame of its own, so it can't follow part of one.
fn cut(mut at: At, end: End) -> Cut {
    if end == End::ErrorEvent {
        at.part = Part::Start;
    }
    Cut { at, end }
}

fn refusal() -> impl Strategy<Value = Refusal> {
    let code = prop::sample::select(vec![429, 500, 529]);
    // The engine reads the wait only from these two, and gives up if it is
    // longer than a minute.
    let busy = prop::sample::select(vec![429, 529]);
    prop_oneof![
        Just(Refusal::NoResponse),
        code.prop_map(|code| Refusal::Status(code, None)),
        (busy, 2..=60_000u64).prop_map(|(code, wait)| Refusal::Status(code, Some(wait))),
        (0..AFTER_START, part(), end())
            .prop_map(|(frame, part, end)| Refusal::Cut(cut(At { frame, part }, end))),
    ]
}

/// Random cases. Each makes sense as it is built, so none is thrown away.
pub(super) fn cases() -> impl Strategy<Value = Case> {
    let before = prop_oneof![
        6 => prop::collection::vec(refusal(), 0..MAX_SENDS),
        1 => prop::collection::vec(refusal(), MAX_SENDS),
    ];
    let split = prop_oneof![Just(Split::Frames), (1..400usize).prop_map(Split::Every)];
    let place = || {
        let frame = AFTER_START..=answer(1, true).len();
        (frame, part()).prop_map(|(frame, part)| At { frame, part })
    };
    let wait = prop_oneof![
        3 => prop::sample::select(vec![0, 1, 119]).prop_map(Wait::Secs),
        1 => Just(Wait::Forever),
    ];
    (
        prop::sample::select(vec![Turn::First, Turn::Second]),
        before,
        split,
        (place(), place()),
        prop::option::weighted(0.7, (prop::bool::weighted(0.2), wait)),
        prop::option::of(end()),
        prop::option::weighted(0.6, (any::<bool>(), any::<Index>(), 0..=8u8)),
    )
        .prop_map(|(turn, before, split, (a, b), hold, end, act)| {
            let mut case = Case {
                before,
                split,
                ..Case::healthy(turn)
            };
            if case.before.len() < MAX_SENDS {
                // The client reads nothing after the last frame, so a hold
                // comes before its end.
                let frames = answer(1, case.calls()).len();
                let last = At {
                    frame: frames - 1,
                    part: Part::NoBlankLine,
                };
                case.hold = hold.map(|(headers, wait)| Hold {
                    // The timeout for the headers is a different one.
                    at: if headers && wait != Wait::Forever {
                        Spot::Headers
                    } else {
                        Spot::Body(a.min(b).min(last))
                    },
                    wait,
                });
                case.cut = end.map(|end| cut(a.max(b), end));
            }
            if let Some((interrupt, choice, polls)) = act {
                case.add_act(interrupt, choice, polls);
            }
            case
        })
}

impl Case {
    /// Adds an act at one of the moments that the case has, if any.
    fn add_act(&mut self, interrupt: bool, choice: Index, polls: u8) {
        let waits = self.before.len().min(MAX_SENDS - 1);
        let mut moments: Vec<When> = (0..waits).map(When::Backoff).collect();
        if self.hold.is_some() {
            moments.push(When::Held);
            // After the first answer, the winner of the race decides whether
            // another request follows. The server's script can't depend on
            // that, so only the second answer races.
            if interrupt && self.turn == Turn::Second && !self.times_out() {
                moments.push(When::Released { polls });
            }
        }
        if moments.is_empty() {
            return;
        }
        let when = moments[choice.index(moments.len())];
        if !interrupt {
            self.act = Act::Plan(when);
            return;
        }
        self.act = Act::Interrupt(when);
        match when {
            When::Held => {}
            When::Released { .. } => self.cut = None,
            When::Backoff(wait) => {
                self.before.truncate(wait + 1);
                self.hold = None;
                self.cut = None;
            }
        }
    }
}
