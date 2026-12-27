//! Observe effects independently of focus and painted output, and order real replies (#144).

use super::*;
use crate::client::{Boundary, Effect, Msg, Reply, Request};
use crate::fixture::Session;
use std::{cell::RefCell, rc::Rc};

#[derive(Clone, Default)]
struct Reader {
    effects: Rc<RefCell<Vec<Effect>>>,
    outbox: Rc<RefCell<Vec<Reply>>>,
}

impl Boundary for Reader {
    fn effect(&self, e: Effect) {
        self.effects.borrow_mut().push(e);
    }
    fn read(&self, session: &Session, request: Request, link: &Link<Msg>) {
        let reply = Reply {
            request,
            snapshot: session.read(request.at),
        };
        if request.generation == 1 {
            link.send(Msg::Received(reply));
        } else {
            self.outbox.borrow_mut().push(reply);
        }
    }
}
impl Reader {
    fn setup() -> (Ui, Self) {
        let r = Self::default();
        let mut component = inspector(GATE);
        component.boundary = Box::new(r.clone());
        let ui = Ui::mount(component, 96, 28);
        assert_eq!(
            r.take(),
            [Effect::Apply(seq(24)), Effect::Read(request(24, 1))]
        );
        (ui, r)
    }
    fn take(&self) -> Vec<Effect> {
        std::mem::take(&mut *self.effects.borrow_mut())
    }
    fn deliver(&self, ui: &mut Ui, index: usize) {
        ui.0.link()
            .send(Msg::Received(self.outbox.borrow_mut().remove(index)));
        ui.0.pump().unwrap();
    }
}
fn request(n: usize, generation: u64) -> Request {
    Request {
        at: seq(n),
        generation,
    }
}

#[test]
fn inspect_then_apply() {
    let (mut ui, r) = Reader::setup();
    ui.type_text("3");
    assert_eq!(r.take(), [Effect::Navigate(View::Journal)]);
    ui.key(KeyCode::Up);
    ui.type_text(" ");
    ui.focus("detail");
    assert_eq!(ui.selected().as_deref(), Some("event/23"));
    ui.see(&["24/24", "Highlight #23"]);
    assert!(r.take().is_empty());
    ui.enter();
    assert_eq!(
        r.take(),
        [
            Effect::Navigate(View::Resolved),
            Effect::Apply(seq(23)),
            Effect::Read(request(23, 2))
        ]
    );
    ui.see(&["23/24", "Reading history"]);
    ui.absent(&["West gate confirmed"]);
    r.deliver(&mut ui, 0);
    ui.focus("list");
    ui.see(&["23/24", "Historical", "Entrance review complete"]);
    assert!(r.take().is_empty());
}

#[test]
fn u2_out_of_order() {
    let (mut ui, r) = Reader::setup();
    ui.type_text("2");
    ui.jump(11);
    ui.see(&["11/24", "Reading history"]);
    ui.absent(&["West gate confirmed", "R4"]);
    ui.jump(15);
    assert_eq!(
        r.take()
            .into_iter()
            .filter(|e| !matches!(e, Effect::Navigate(_)))
            .collect::<Vec<_>>(),
        [
            Effect::Apply(seq(11)),
            Effect::Read(request(11, 2)),
            Effect::Apply(seq(15)),
            Effect::Read(request(15, 3))
        ]
    );
    ui.type_text("i");
    ui.focus("notes");
    ui.see(&["Loading recorded settings", "15/24"]);
    r.deliver(&mut ui, 1);
    ui.focus("choices");
    ui.see(&["Recorded settings", "15/24", "plan"]);
    assert_eq!(ui.0.state().dialog.as_ref().unwrap().count, 4);
    let before = ui.text();
    r.deliver(&mut ui, 0);
    assert_eq!(ui.text(), before);
    ui.esc();
    ui.focus("list");
    ui.see(&[
        "15/24",
        "R3",
        "Review A1",
        "Entrance B2",
        "North gate",
        "plan",
    ]);
    ui.absent(&["Entrance B1", "R2", "default"]);
    ui.at(15);
    ui.type_text("3");
    assert_eq!(ui.selected().as_deref(), Some("event/15"));
    ui.see(&["Retry gate check", "15/24", "R3", "Entrance B2"]);
}

#[test]
fn returning_to_same_position_still_requires_latest_generation() {
    let (mut ui, r) = Reader::setup();
    ui.type_text("2");
    for n in [11, 15, 11] {
        ui.jump(n)
    }
    for _ in 0..2 {
        r.deliver(&mut ui, 0);
        ui.see(&["11/24", "Reading history"]);
        ui.absent(&[
            "Entrance B1",
            "Entrance B2",
            "North gate",
            "West gate confirmed",
        ]);
        assert!(ui.0.state().page().rows.is_empty());
    }
    r.deliver(&mut ui, 0);
    ui.see(&["11/24", "North gate", "default"]);
    ui.absent(&["plan"]);
}

#[test]
fn diagnostic_back_keeps_the_newly_delivered_history() {
    let (mut ui, reader) = Reader::setup();
    ui.type_text("2");
    ui.jump(15);
    ui.type_text("1");
    ui.filter("audit.east");
    let checkout = ui.0.state().page().place();
    ui.type_text("d");
    ui.enter();
    assert_eq!(ui.selected().as_deref(), Some("key/typo"));
    reader.deliver(&mut ui, 0);
    ui.esc();
    ui.focus("list");
    assert_eq!(ui.0.state().page().place(), checkout);
    assert_eq!(ui.0.state().page().query, "audit.east");
    ui.type_text("2");
    ui.at(15);
    ui.see(&["R3", "Entrance B2", "3 active", "North gate"]);
    assert_eq!(ui.0.state().page().rows.len(), 3);
}

#[test]
fn comparison_tracks_the_accepted_reply_only() {
    let (mut ui, reader) = Reader::setup();
    ui.type_text("2");
    for n in [12, 15, 12] {
        ui.jump(n);
    }
    reader.take();
    ui.type_text("iv");
    ui.focus("notes");
    ui.see(&["Event #11 → #12", "Loading recorded settings"]);
    ui.absent(&["accept-edits", "Added #12", "plan"]);
    let loading = ui.text();
    reader.deliver(&mut ui, 0);
    assert_eq!(ui.text(), loading);
    reader.deliver(&mut ui, 1);
    ui.focus("notes");
    ui.see(&["default → accept-edits", "Added #12"]);
    let ready = ui.text();
    reader.deliver(&mut ui, 0);
    assert_eq!(ui.text(), ready);
    ui.type_text("v");
    ui.focus("choices");
    ui.see(&["Applied layers", "accept-edits"]);
    ui.absent(&["#14", "plan"]);
    ui.esc();
    ui.focus("list");
    ui.at(12);
    assert!(reader.take().is_empty());
}
