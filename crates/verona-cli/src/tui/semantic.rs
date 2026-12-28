//! Visible controls and the actions of one committed frame (#1635).
//!
//! These are in-process inspection and input semantics. They do not imply
//! integration with an operating system's accessibility services.

use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use verona_config::layer::KeyPath;
use verona_model::id::{EntryId, InvocationId, Seq, SessionId};

use super::{Panel, controls::safe};

/// An identity in the data, never a row number in a filtered viewport.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Item {
    Guide(&'static str),
    Session(SessionId),
    Event(Seq),
    Entry(EntryId),
    Invocation(InvocationId),
    Recorded(super::recorded::Entry),
    Setting(KeyPath),
    Diagnostic(Option<KeyPath>),
    CheckoutError,
    Package(verona_types::resource::ResourceLabel),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Id {
    Window,
    Project,
    Tab(Panel),
    Theme,
    Help,
    Quit,
    Open,
    Back,
    Refresh,
    Journal(super::journal::Control),
    Resolved(super::resolved::Control),
    Host(super::host::Control),
    Live(super::composer::Control),
    Decision(super::decisions::Target, super::decisions::Button),
    Invocation(super::invocation::Control),
    Recorded(super::recorded::Control),
    Filter,
    List,
    Row(Item),
    Detail,
    Dialog,
    Close,
    Draft(super::preview::Control),
    Status,
    Diagnostics,
    CheckoutInfo,
    CheckoutBack,
    OpenSetting(KeyPath),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Role {
    Window,
    Tab,
    List,
    Item,
    Document,
    Button,
    Checkbox,
    TextInput,
    Dialog,
    Status,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Action {
    Focus,
    Activate,
    Toggle,
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
}

pub(super) const NAVIGATION: &[Action] = &[
    Action::Focus,
    Action::Up,
    Action::Down,
    Action::PageUp,
    Action::PageDown,
    Action::Home,
    Action::End,
];

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Request {
    pub generation: u64,
    pub id: Id,
    pub action: Action,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Node {
    pub id: Id,
    pub parent: Option<Id>,
    pub role: Role,
    pub name: String,
    pub bounds: Rect,
    pub focused: bool,
    pub selected: Option<bool>,
    pub checked: Option<bool>,
    /// One-based position and total in the filtered logical list.
    pub position: Option<(usize, usize)>,
    pub actions: &'static [Action],
}

impl Node {
    pub(super) fn new(id: Id, role: Role, name: &str, bounds: Rect) -> Self {
        Self {
            id,
            parent: None,
            role,
            name: safe(name),
            bounds,
            focused: false,
            selected: None,
            checked: None,
            position: None,
            actions: &[],
        }
    }

    pub(super) fn bind(mut self, actions: &'static [Action], focused: bool) -> Self {
        self.actions = actions;
        self.focused = focused;
        self
    }

    pub(super) fn selected(mut self, selected: bool) -> Self {
        self.selected = Some(selected);
        self
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Tree {
    pub generation: u64,
    pub nodes: Vec<Node>,
}

impl Tree {
    pub(super) fn new(generation: u64, area: Rect) -> Self {
        Self {
            generation,
            nodes: vec![Node::new(
                Id::Window,
                Role::Window,
                "Verona Inspector",
                area,
            )],
        }
    }

    pub(super) fn add(&mut self, parent: Id, mut node: Node) {
        let Some(container) = self.node(&parent) else {
            return;
        };
        node.bounds = container.bounds.intersection(node.bounds);
        if !node.bounds.is_empty() {
            node.parent = Some(parent);
            self.nodes.push(node);
        }
    }

    /// A modal completely replaces the interactive and inspectable surface.
    pub(super) fn isolate(&mut self, title: &str, area: Rect) {
        self.nodes.truncate(1);
        self.add(Id::Window, Node::new(Id::Dialog, Role::Dialog, title, area));
    }

    pub(super) fn surface(&self) -> Id {
        if self.node(&Id::Dialog).is_some() {
            Id::Dialog
        } else {
            Id::Window
        }
    }

    pub(super) fn node(&self, id: &Id) -> Option<&Node> {
        self.nodes.iter().find(|n| &n.id == id)
    }

    pub(super) fn accepts(&self, request: &Request) -> bool {
        self.generation == request.generation
            && self
                .node(&request.id)
                .is_some_and(|n| n.actions.contains(&request.action))
    }

    pub(super) fn request(&self, id: Id, action: Action) -> Request {
        Request {
            generation: self.generation,
            id,
            action,
        }
    }

    pub(super) fn pointer(&self, event: MouseEvent) -> Option<Request> {
        let point = (event.column, event.row).into();
        self.nodes.iter().rev().find_map(|node| {
            if !node.bounds.contains(point) {
                return None;
            }
            let action = match event.kind {
                MouseEventKind::Down(MouseButton::Left) => *node.actions.first()?,
                MouseEventKind::ScrollUp => Action::Up,
                MouseEventKind::ScrollDown => Action::Down,
                _ => return None,
            };
            node.actions
                .contains(&action)
                .then(|| self.request(node.id.clone(), action))
        })
    }
}

/// Host output boundary. Publish only after a successful backend write.
pub(super) trait Sink {
    fn publish(&mut self, frame: &Tree);
}

pub(super) struct Noop;

impl Sink for Noop {
    fn publish(&mut self, _: &Tree) {}
}

#[cfg(test)]
impl Sink for Option<Tree> {
    fn publish(&mut self, frame: &Tree) {
        *self = Some(frame.clone());
    }
}
