//! Faults between the engine and Anthropic's Messages API (#537).
//!
//! Each case runs `AgentLoop` with the real `AnthropicClient`, `HttpClient`
//! and stream decoder against a scripted server on loopback. The first answer
//! calls a tool, and the second is text. The case picks one of the two, and
//! decides:
//!
//! - how often the request fails before the model says anything, and how;
//! - where the HTTP chunks of the answer end;
//! - where the server holds the answer back, and for how long;
//! - where the answer ends too early, and how;
//! - when the user interrupts, or switches to plan mode.
//!
//! Then the session is opened again, as after a restart, and a follow-up
//! message is answered. `checks` compares what the server got and sent with
//! the journal.
//!
//! A failure prints its case. To replay it, pass that case to [`run`] in a
//! test of its own.
//!
//! # What the test controls
//!
//! The chunks, the cut and the server's delays, as well as the moment of an
//! interrupt or a mode change. All of Tokio's timers and the session's clock
//! stand still until the test moves them, so a backoff or the idle timeout
//! takes no real time. [`run`] checks that they never move by themselves.
//!
//! # What it doesn't control
//!
//! - The order in which Tokio polls tasks, the branch that a `select!` picks,
//!   and when the kernel delivers bytes.
//! - The random part of a backoff. The test reads the delay in the journal.
//! - An interrupt between two statements of the loop, such as between an
//!   accepted answer and the start of its tool. The network can't reach that
//!   point. The scheduler's own tests cover it.
//!
//! # What it leaves out
//!
//! `Engine` and its driver task, on-disk stores and crashes, several threads,
//! TLS, HTTP/2, proxies, reused connections, connection resets, the timeout
//! for response headers, provider fallback, full rate-limit queues, OAuth,
//! compaction, hosted search, thinking blocks, parallel tool calls, real
//! subprocesses, other providers and the live API.

#![expect(
    clippy::future_not_send,
    reason = "each case runs in one task, which owns the clock's `Cell`"
)]

#[path = "anthropic_faults/case.rs"]
mod case;
#[path = "anthropic_faults/checks.rs"]
mod checks;
#[path = "anthropic_faults/rig.rs"]
mod rig;
#[path = "anthropic_faults/server.rs"]
mod server;

use std::convert::Infallible;

use proptest::prelude::*;
use tokio::{sync::broadcast, task::yield_now};
use verona_content::item::{Item, Role};
use verona_core::interrupt::Steering;
use verona_core::r#loop::{AgentLoop, LoopError, LoopStop};
use verona_core::session::Session;
use verona_provider::http::HttpConfig;
use verona_testkit::simulation::JournalCheck;

use self::case::{Act, At, Case, End, Ending, Part, Refusal, Spot, Turn, Wait, When, answer};
use self::checks::Evidence;
use self::rig::{COOLDOWN, Rig};
use super::*;

/// Runs `case`, a restart and a follow-up message, and checks what they left.
fn run(case: &Case) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .expect("build a runtime");
    runtime.block_on(async {
        let (rig, session) = Rig::new(case.replies()).await;
        let mut agent = rig.start_loop(session);
        let mode = PermissionMode::Bypass;
        let bypass = Control::PermissionMode { mode };
        agent
            .session_mut()
            .set_control(bypass)
            .expect("allow the tool");
        say(&mut agent, "go");
        let ended = run_loop(&rig, &mut agent, case).await;
        if case.ending() == Ending::Raced {
            assert_ne!(ended, Ending::Failed);
        } else {
            assert_eq!(ended, case.ending());
        }

        let mut agent = Box::pin(restart(&rig, agent)).await;
        say(&mut agent, "continue");
        let healthy = Case::healthy(Turn::Second);
        assert_eq!(
            run_loop(&rig, &mut agent, &healthy).await,
            Ending::Completed
        );
        rig.time
            .until("the server to finish", || rig.server.is_idle())
            .await;
        rig.server.check_script();

        let rows = rig.rows(Seq::ZERO);
        let mut check = JournalCheck::default();
        for row in &rows {
            check.observe(row.clone()).expect("the journal is valid");
        }
        assert_eq!(check.state(), agent.session().state());
        Evidence {
            case,
            ended,
            exchanges: &rig.server.exchanges(),
            rows: &rows,
            objects: rig.env.store.as_ref(),
            tool_runs: rig.effects().2,
        }
        .check();
        rig.time.assert_only_moved_here();
    });
}

fn say(agent: &mut AgentLoop, text: &str) {
    let message = Item::text(Role::User, text);
    agent.submit(&message).expect("send a message");
}

/// Lets everything arrive that is late for the run, and opens the session
/// again. Neither may change anything.
async fn restart(rig: &Rig, stopped: AgentLoop) -> AgentLoop {
    let effects = rig.effects();
    let live = stopped.session().state().clone();
    let server = &rig.server;
    if server.last(|sent| sent.holding) {
        let closed = || server.last(|sent| sent.closed);
        rig.time
            .until("the client to close the connection", closed)
            .await;
        server.release();
    }
    rig.time
        .until("the server to finish", || server.is_idle())
        .await;
    rig.time.advance(COOLDOWN).await;
    rig.clock.advance(COOLDOWN);
    drop(stopped);

    let reader = SessionReader::open(&rig.env, rig.session).expect("open the session to read it");
    let state = reader.offload(SessionReader::state).await;
    assert_eq!(state.expect("read the state"), live);
    let transcript = reader.offload(move |reader| reader.transcript(Seq::ZERO, effects.0));
    transcript.await.expect("read the transcript");
    let session = Session::open(rig.env.clone(), rig.session).expect("open the session again");
    assert_eq!(*session.state(), live);
    let agent = rig.start_loop(session);
    rig.time.advance(Duration::ZERO).await;
    assert_eq!(
        rig.effects(),
        effects,
        "the journal's head, the requests and the tool's runs"
    );
    agent
}

/// Runs the loop until it stops, while the user and the clock do what `case`
/// says.
async fn run_loop(rig: &Rig, agent: &mut AgentLoop, case: &Case) -> Ending {
    let user = User {
        rig,
        case,
        steering: agent.steering(),
        live: agent.subscribe(),
    };
    // Both run in this task, the loop first. So whenever `user` sees a row or
    // an event, the loop already waits for what comes next.
    tokio::select! {
        biased;
        outcome = agent.run() => match outcome {
            Ok(outcome) if outcome.stop == LoopStop::EndTurn => Ending::Completed,
            Ok(outcome) if outcome.stop == LoopStop::Interrupted => Ending::Interrupted,
            Err(LoopError::Invocation { .. }) => Ending::Failed,
            other => panic!("the run ended with {other:?}"),
        },
        never = user.watch() => match never {},
    }
}

/// The user and the clock during one run. They react to the journal, the live
/// events and the server, not to the case, so that a retry that the case
/// doesn't expect goes on and fails a check instead of getting stuck.
struct User<'a> {
    rig: &'a Rig,
    case: &'a Case,
    steering: Steering,
    live: broadcast::Receiver<ClientEvent>,
}

impl User<'_> {
    async fn watch(mut self) -> Infallible {
        // The live events that the client gets before the server holds back.
        let whole = self.case.hold.map_or(0, |hold| hold.at.whole_frames());
        let frames = answer(1, self.case.calls());
        let expected = frames[..whole]
            .iter()
            .filter(|frame| frame.is_shown())
            .count();
        let mut shown = 0;
        let mut held = false;
        let mut seen = self.rig.head();
        let mut waits = 0;
        loop {
            while let Ok(event) = self.live.try_recv() {
                match event {
                    ClientEvent::Ephemeral(_) => shown += 1,
                    // The start or the end of an invocation.
                    ClientEvent::Durable(_) => shown = 0,
                    ClientEvent::Rejected(rejection) => panic!("{rejection:?}"),
                }
            }
            let before = std::mem::replace(&mut seen, self.rig.head());
            if before != seen
                && let Some(delay) = self.backoff_after(before)
            {
                self.wait_out(waits, delay).await;
                waits += 1;
            }
            if !held && shown >= expected && self.rig.server.last(|sent| sent.holding) {
                held = true;
                self.wait_held().await;
            }
            self.rig.time.step("the run to end").await;
        }
    }

    /// The wait before a retry, if the journal has a new one.
    fn backoff_after(&self, seen: Seq) -> Option<Duration> {
        self.rig.rows(seen).iter().find_map(|row| {
            let attempt = row.data["progress"].get("attempt_ref")?;
            checks::backoff(&checks::json(self.rig.env.store.as_ref(), attempt))
        })
    }

    /// Does what the case asks for at this moment. Returns whether that was
    /// an interrupt.
    async fn act(&self, now: When) -> bool {
        match self.case.act {
            Act::Interrupt(when) if when == now => {
                self.interrupt().await;
                true
            }
            Act::Plan(when) if when == now => {
                let mode = PermissionMode::Plan;
                let plan = self
                    .steering
                    .set_control(Control::PermissionMode { mode }, None);
                let time = &self.rig.time;
                let plan = time.finish("the run to take the mode", plan).await;
                plan.expect("the mode is recorded");
                false
            }
            Act::Nothing | Act::Interrupt(_) | Act::Plan(_) => false,
        }
    }

    async fn wait_out(&self, wait: usize, delay: Duration) {
        if self.act(When::Backoff(wait)).await {
            return;
        }
        // Tokio's timers are exact to a millisecond.
        let tick = Duration::from_millis(1);
        let head = self.rig.head();
        self.rig.time.advance(delay.saturating_sub(tick)).await;
        assert_eq!(
            self.rig.head(),
            head,
            "the engine did not wait for all of {delay:?}"
        );
        self.rig.time.advance(2 * tick).await;
    }

    async fn wait_held(&self) {
        if self.act(When::Held).await {
            return;
        }
        match self.case.hold.expect("the case has a hold").wait {
            Wait::Secs(secs) => self.rig.time.advance(Duration::from_secs(secs)).await,
            Wait::Forever => {
                // The client reads the last chunks in its own time, and each
                // starts the timeout again. There are fewer than 200.
                let idle = HttpConfig::default()
                    .idle_timeout
                    .expect("a default idle timeout");
                for _ in 0..200 {
                    self.rig.time.advance(idle + Duration::from_secs(1)).await;
                }
                panic!("the engine still waits for the answer");
            }
        }
        self.rig.server.release();
        if let Act::Interrupt(When::Released { polls }) = self.case.act {
            for _ in 0..polls {
                yield_now().await;
            }
            self.interrupt().await;
        }
    }

    async fn interrupt(&self) {
        let interrupted = self.steering.interrupt(None);
        let time = &self.rig.time;
        let interrupted = time.finish("the run to take the interrupt", interrupted);
        interrupted.await.expect("the interrupt is recorded");
    }
}

/// The combinations that every run covers, whatever the random cases are.
#[test]
fn each_kind_of_fault_leaves_a_consistent_journal() {
    use {Act::*, End::*, Part::*, Refusal::*, When::*};

    // The first case needs a chunk that ends inside a character.
    let frames = answer(1, true);
    let body: String = frames.iter().map(|frame| &*frame.bytes).collect();
    let ends = server::chunk_ends(&frames, case::Split::Every(4));
    assert!(ends.iter().any(|&end| !body.is_char_boundary(end)));

    let first = || Case::healthy(Turn::First);
    let second = || Case::healthy(Turn::Second);
    let early = |part, end| {
        let at = At { frame: 1, part };
        Cut(case::Cut { at, end })
    };
    // Before a frame of the answer. In the first answer, frame 1 is
    // `message_start`, the text is in frames 2 to 6, the tool call is in 7 to
    // 10, and frame 12 is `message_stop`.
    let before = |frame| Spot::Body(At { frame, part: Start });
    let inside = |frame| {
        Spot::Body(At {
            frame,
            part: Middle,
        })
    };
    let soon = Wait::Secs(0);
    for (name, case) in [
        ("chunks end inside frames and characters", first().split(4)),
        (
            "the connection drops inside a character",
            first().cut(3, Middle, Dropped),
        ),
        (
            "the body ends inside the tool call",
            first().cut(9, Start, Clean),
        ),
        (
            "the provider reports an error after the text",
            first().cut(7, Start, ErrorEvent),
        ),
        (
            "only the last blank line is missing",
            first().cut(12, NoBlankLine, Clean),
        ),
        (
            "the connection drops after message_stop",
            first().cut(13, Start, Dropped),
        ),
        (
            "nothing but a ping arrives, twice",
            first().refused(&[early(Start, Clean), early(Start, Dropped)]),
        ),
        (
            "refused with a hint, then without one",
            first().refused(&[Status(429, Some(1500)), Status(500, None)]),
        ),
        (
            "three sends fail",
            first().refused(&[NoResponse, Status(529, None), early(Middle, Dropped)]),
        ),
        (
            "the second request is retried",
            second().refused(&[NoResponse, Status(529, None)]),
        ),
        (
            "the answer pauses",
            first().hold(inside(5), Wait::Secs(119)),
        ),
        (
            "the answer pauses for too long",
            first().hold(inside(5), Wait::Forever),
        ),
        (
            "interrupted before the headers",
            first().hold(Spot::Headers, soon).act(Interrupt(Held)),
        ),
        (
            "interrupted between the text and the tool call",
            first().hold(before(7), soon).act(Interrupt(Held)),
        ),
        (
            "interrupted after the tool call",
            first().hold(before(11), soon).act(Interrupt(Held)),
        ),
        (
            "interrupted in the second answer",
            second().hold(inside(3), soon).act(Interrupt(Held)),
        ),
        (
            "interrupted before a retry",
            first()
                .refused(&[Status(500, None)])
                .act(Interrupt(Backoff(0))),
        ),
        (
            "plan mode during the answer",
            first().hold(before(9), soon).act(Plan(Held)),
        ),
        (
            "plan mode before a retry",
            first().refused(&[Status(529, None)]).act(Plan(Backoff(0))),
        ),
    ] {
        println!("{name}: {case:?}");
        run(&case);
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 32,
        max_shrink_iters: 256,
        // A stuck case takes up to `rig::LIMIT` for each step.
        max_shrink_time: 30_000,
        // The printed case is enough to replay it.
        failure_persistence: None,
        ..ProptestConfig::default()
    })]
    #[test]
    fn random_faults_leave_a_consistent_journal(case in case::cases()) {
        run(&case);
    }
}
