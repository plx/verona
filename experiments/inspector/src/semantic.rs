//! Local terminal-independent action boundary, populated by the live layout (#144).

use ratatui::layout::{Position, Rect};
use serde::Serialize;

use crate::browse::{Item, View};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub enum Action {
    Focus,
    Activate,
    ScrollUp,
    ScrollDown,
    Dismiss,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Target {
    Tab(View),
    List,
    Row(Item),
    Detail,
    DialogList,
    Choice(usize),
    DialogText,
    Compare,
    Close,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub enum Role {
    Window,
    Tab,
    List,
    ListItem,
    Document,
    Dialog,
    Button,
    TextInput,
    Status,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
pub struct Cells {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

impl From<Rect> for Cells {
    fn from(r: Rect) -> Self {
        Self {
            x: r.x,
            y: r.y,
            width: r.width,
            height: r.height,
        }
    }
}

impl Cells {
    pub fn rect(self) -> Rect {
        Rect::new(self.x, self.y, self.width, self.height)
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Node {
    pub id: String,
    pub parent: Option<String>,
    pub children: Vec<String>,
    pub role: Role,
    pub name: String,
    pub description: String,
    pub enabled: bool,
    pub focused: bool,
    pub selected: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pressed: Option<bool>,
    pub expanded: Option<bool>,
    pub bounds: Cells,
    pub visible_bounds: Cells,
    pub modal: Option<String>,
    pub actions: Vec<Action>,
    pub position: Option<usize>,
    pub total: Option<usize>,
    #[serde(skip)]
    target: Option<Target>,
}

impl Node {
    pub fn new(id: impl Into<String>, role: Role, name: impl Into<String>, area: Rect) -> Self {
        Self {
            id: id.into(),
            parent: None,
            children: Vec::new(),
            role,
            name: name.into(),
            description: String::new(),
            enabled: true,
            focused: false,
            selected: None,
            pressed: None,
            expanded: None,
            bounds: area.into(),
            visible_bounds: area.into(),
            modal: None,
            actions: Vec::new(),
            position: None,
            total: None,
            target: None,
        }
    }

    pub fn bind(mut self, target: Target, actions: &[Action]) -> Self {
        self.target = Some(target);
        self.actions = actions.to_vec();
        self
    }

    pub fn item(mut self, index: usize, total: usize, selected: bool, focused: bool) -> Self {
        self.position = Some(index + 1);
        self.total = Some(total);
        self.selected = Some(selected);
        self.focused = selected && focused;
        self
    }
}

#[derive(Default, Debug, Clone, Serialize)]
pub struct Tree {
    pub frame: usize,
    pub generation: u64,
    pub view: View,
    pub n: usize,
    pub head: usize,
    pub viewport: Cells,
    pub selection: Option<String>,
    pub announcement: Option<String>,
    pub modal: Option<String>,
    pub nodes: Vec<Node>,
}

impl Tree {
    pub fn new(view: View, n: usize, head: usize, area: Rect, generation: u64) -> Self {
        Self {
            generation,
            view,
            n,
            head,
            viewport: area.into(),
            nodes: vec![Node::new("window", Role::Window, "Verona Inspector", area)],
            ..Self::default()
        }
    }

    /// A modal owns the entire accessible and hit-testable surface. Discard
    /// the occluded tree instead of leaving invisible active descendants.
    pub fn isolate(&mut self, id: &str, name: &str, rect: Rect) -> usize {
        self.nodes.truncate(1);
        self.nodes[0].children.clear();
        self.modal = Some(id.into());
        self.add(0, Node::new(id, Role::Dialog, name, rect))
    }

    pub fn add(&mut self, parent: usize, mut node: Node) -> usize {
        let parent = &mut self.nodes[parent];
        node.parent = Some(parent.id.clone());
        node.modal.clone_from(&self.modal);
        node.visible_bounds = parent
            .visible_bounds
            .rect()
            .intersection(node.bounds.rect())
            .into();
        parent.children.push(node.id.clone());
        let index = self.nodes.len();
        self.nodes.push(node);
        index
    }

    pub fn hit(&self, point: Position) -> Option<&Node> {
        self.nodes.iter().rev().find(|node| {
            node.enabled && node.target.is_some() && node.visible_bounds.rect().contains(point)
        })
    }

    pub fn resolve(&self, request: &ActionRequest) -> Option<Target> {
        if request.generation != self.generation {
            return None;
        }
        self.nodes
            .iter()
            .find(|node| {
                node.id == request.id
                    && node.enabled
                    && !node.visible_bounds.rect().is_empty()
                    && node.actions.contains(&request.action)
            })?
            .target
    }
}

pub struct ActionRequest {
    pub generation: u64,
    pub id: String,
    pub action: Action,
}

pub trait Sink {
    fn publish(&mut self, tree: &Tree);
}

pub struct Noop;

impl Sink for Noop {
    fn publish(&mut self, _: &Tree) {}
}

impl Sink for Vec<Tree> {
    fn publish(&mut self, tree: &Tree) {
        self.push(tree.clone());
    }
}
