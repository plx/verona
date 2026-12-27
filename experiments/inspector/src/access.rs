//! Local host adapter for the accessibility trial (#144).
//!
//! Lipan supplies the committed semantic tree, focus, clipping, IDs and live regions.
//! The client adds persistent domain IDs, full row descriptions, set membership
//! and action dispatch. No names, states or bounds are inferred from the pixels.

use crate::{
    app,
    browser::{Row, View},
    client::{Boundary, Inspector, Msg},
    dialog::CHANGES_ID,
    fixture::Seq,
    view::Geometry,
};
use serde::Serialize;
use std::{cell::RefCell, rc::Rc};
use tui_lipan::{
    automation::{
        AutomationError, AutomationOptions, AutomationSession, AutomationSnapshot, AutomationStep,
        SemanticChecked, SemanticNode, SemanticRole,
    },
    prelude::*,
};

fn tab_id(view: View) -> &'static str {
    match view {
        View::Settings => "view/checkout",
        View::Resolved => "view/resolved",
        View::Journal => "view/journal",
    }
}

#[derive(Clone)]
struct Member {
    row: Row,
    id: String,
    name: String,
    description: String,
}

impl Member {
    fn new(app: &Inspector, row: Row) -> Self {
        let cfg = &app.data.checkout;
        let (name, description) = match row {
            Row::Section(i) => {
                let s = &cfg.sections[i];
                (
                    s.id.to_string(),
                    format!("{} keys, {}, {}", s.keys.len(), s.owner, s.scope),
                )
            }
            Row::Key(i) => {
                let k = &cfg.settings[i];
                (k.key.to_string(), format!("{} · {}", k.kind, k.usage))
            }
            Row::Card(i) => {
                let card = &app.data.session.as_ref().expect("session").cards[i];
                (
                    card.title.to_string(),
                    format!("{} · {}", card.role, card.body),
                )
            }
            Row::Event(n) => {
                let event = app.data.session.as_ref().expect("session").event(n);
                (
                    format!("#{n}   {}", event.summary),
                    format!("{} · {} · v{}", event.kind, event.at, event.version),
                )
            }
        };
        Self {
            row,
            id: row.id(&app.data),
            name,
            description,
        }
    }
}

/// Captured inside the same view pass that produced the actual ListItems.
struct Layout {
    view: &'static str,
    at: Option<Seq>,
    selected: Option<String>,
    expanded: bool,
    modal: bool,
    editing: bool,
    first: usize,
    total: usize,
    visible: Vec<Member>,
    link: Link<Msg>,
}

#[derive(Default, Clone)]
struct Observe(Rc<RefCell<Option<Layout>>>);

impl Boundary for Observe {
    fn rendered(&self, app: &Inspector, ctx: &Context<Inspector>) {
        let s = &ctx.state;
        let page = s.page();
        let geometry = Geometry::new(ctx.viewport(), s.view());
        let first = page.start(geometry.capacity());
        let visible = page
            .rows
            .iter()
            .skip(first)
            .take(geometry.capacity())
            .map(|&r| Member::new(app, r))
            .collect();
        self.0.replace(Some(Layout {
            view: s.view().name(),
            at: s.at(),
            selected: page.selected().map(|r| r.id(&app.data)),
            expanded: page.detail,
            editing: s.edit.is_some(),
            modal: s.dialog.is_some() && !Geometry::tiny(ctx.viewport()),
            first,
            total: page.rows.len(),
            visible,
            link: ctx.link().clone(),
        }));
    }
}

#[derive(Serialize, Debug, PartialEq, Eq, Clone, Copy)]
pub struct Bounds {
    pub x: i16,
    pub y: i16,
    pub width: u16,
    pub height: u16,
}

impl From<Rect> for Bounds {
    fn from(r: Rect) -> Self {
        Self {
            x: r.x,
            y: r.y,
            width: r.w,
            height: r.h,
        }
    }
}

#[derive(Serialize, Debug)]
pub struct Node {
    pub id: String,
    pub native_id: String,
    pub parent: Option<String>,
    pub children: Vec<String>,
    pub role: String,
    pub name: String,
    pub description: Option<String>,
    pub value: Option<String>,
    pub enabled: bool,
    pub focused: bool,
    pub selected: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checked: Option<bool>,
    pub expanded: Option<bool>,
    pub bounds: Bounds,
    pub visible_bounds: Bounds,
    pub visible: bool,
    pub modal_owner: Option<String>,
    /// Verbs accepted by the local ID-based adapter for this generation.
    pub actions: Vec<Action>,
    /// Further widget operations in the native Lipan tree, gated by modal ownership.
    pub native_actions: Vec<String>,
    pub position: Option<usize>,
    pub total: Option<usize>,
    pub live: String,
}

#[derive(Serialize, Debug)]
pub struct Tree {
    pub generation: u64,
    pub viewport: Bounds,
    pub view: &'static str,
    pub at: Option<Seq>,
    pub selected: Option<String>,
    pub nodes: Vec<Node>,
}

impl Tree {
    fn project(snap: &AutomationSnapshot, layout: &Layout) -> Self {
        let mut tree = Self {
            generation: snap.generation,
            viewport: snap.viewport.into(),
            view: layout.view,
            at: layout.at,
            selected: layout.selected.clone(),
            nodes: vec![],
        };
        tree.walk(&snap.semantics.root, layout, None, None, 0);
        tree
    }
    fn walk(
        &mut self,
        n: &SemanticNode,
        layout: &Layout,
        parent: Option<&str>,
        owner: Option<&str>,
        index: usize,
    ) -> String {
        let member = if n.role == SemanticRole::ListItem && parent == Some("list") {
            layout.visible.get(index)
        } else {
            None
        };
        let native_id = format!("lipan/{:x}", n.id.raw());
        let id = if n.role == SemanticRole::Application {
            "application".to_owned()
        } else if n.role == SemanticRole::Status {
            "announcement".to_owned()
        } else if n.role == SemanticRole::Tab && parent == Some("nav") {
            tab_id(View::ALL[index]).to_owned()
        } else if let Some(m) = member {
            m.id.clone()
        } else if let Some(key) = &n.automation_id {
            key.as_ref().to_owned()
        } else {
            native_id.clone()
        };
        let owner = if n.modal || id == "dialog" {
            Some(id.as_str())
        } else {
            owner
        };
        let enabled = n.enabled && (!layout.modal || owner.is_some());
        let mut actions = vec![];
        let mut native_actions = vec![];
        if enabled && n.in_view && !n.covered && (!layout.editing || id == "input") {
            native_actions.extend(n.actions.iter().map(|a| format!("{a:?}")));
            if id == CHANGES_ID {
                actions.push(Action::Toggle);
            } else if member.is_some() {
                actions.extend([Action::Select, Action::Activate]);
            } else if id == "list" || (id == "detail" && layout.selected.is_some()) {
                actions.push(Action::Focus);
            } else if n.role == SemanticRole::Tab && parent == Some("nav") {
                actions.push(Action::Activate);
            }
        }
        let node = Node {
            id: id.clone(),
            native_id,
            parent: parent.map(str::to_owned),
            children: vec![],
            role: format!("{:?}", n.role),
            name: member
                .map(|m| m.name.clone())
                .or_else(|| n.name.clone())
                .unwrap_or_default(),
            value: n.value.as_ref().and_then(|v| v.text.clone()),
            description: member
                .map(|m| m.description.clone())
                .or_else(|| n.description.clone()),
            enabled,
            focused: n.focused,
            selected: n.selected,
            checked: match n.checked {
                Some(SemanticChecked::True) => Some(true),
                Some(SemanticChecked::False) => Some(false),
                // Mixed and future states are not binary.
                _ => None,
            },
            expanded: member
                .map(|_| n.selected == Some(true) && layout.expanded)
                .or(n.expanded),
            bounds: n.bounds.into(),
            visible_bounds: n.clipped_bounds.into(),
            visible: n.in_view,
            modal_owner: owner.map(str::to_owned),
            actions,
            native_actions,
            live: format!("{:?}", n.live),
            position: member.map(|_| layout.first + index + 1),
            total: member
                .map(|_| layout.total)
                .or_else(|| (id == "list").then_some(layout.total)),
        };
        let i = self.nodes.len();
        self.nodes.push(node);
        let children = n
            .children
            .iter()
            .enumerate()
            .map(|(k, child)| self.walk(child, layout, Some(&id), owner, k))
            .collect();
        self.nodes[i].children = children;
        id
    }
}

/// Both hosts consume one coherent generation. A disconnected host can skip projection.
pub trait Sink {
    fn publish(&mut self, tree: impl FnOnce() -> Tree);
}
pub struct Disconnected;
impl Sink for Disconnected {
    fn publish(&mut self, _: impl FnOnce() -> Tree) {}
}
impl Sink for Vec<Tree> {
    fn publish(&mut self, tree: impl FnOnce() -> Tree) {
        self.push(tree())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub enum Action {
    Toggle,
    Focus,
    Select,
    Activate,
}

pub struct Adapter {
    pub session: AutomationSession<Inspector>,
    observe: Observe,
}

impl Adapter {
    pub fn new(mut root: Inspector, w: u16, h: u16) -> std::result::Result<Self, AutomationError> {
        let observe = Observe::default();
        root.boundary = Box::new(observe.clone());
        let session = AutomationSession::with_app(
            app(),
            root,
            (),
            AutomationOptions::default().viewport(w, h),
        )?;
        Ok(Self { session, observe })
    }
    pub fn publish(&self, sink: &mut impl Sink) {
        sink.publish(|| {
            let layout = self.observe.0.borrow();
            Tree::project(
                self.session.snapshot(),
                layout.as_ref().expect("mounted view"),
            )
        })
    }
    pub fn tree(&self) -> Tree {
        let mut capture = vec![];
        self.publish(&mut capture);
        capture.pop().expect("one snapshot")
    }

    /// A request references an advertised node and its committed generation.
    /// Enqueue the exact messages ordinary widget callbacks enqueue. Never fall back to an index.
    pub fn request(
        &mut self,
        generation: u64,
        id: &str,
        action: Action,
    ) -> std::result::Result<bool, AutomationError> {
        let tree = self.tree();
        if generation != tree.generation {
            return Ok(false);
        }
        let Some(node) = tree.nodes.iter().find(|n| n.id == id) else {
            return Ok(false);
        };
        if !node.actions.contains(&action) {
            return Ok(false);
        }
        {
            let current = self.observe.0.borrow();
            let layout = current.as_ref().expect("mounted view");
            let msg = match action {
                Action::Toggle => Msg::ToggleChanges,
                Action::Focus if id == "detail" || id == "list" => Msg::Focus(id == "detail"),
                Action::Activate if node.parent.as_deref() == Some("nav") => {
                    let Some(view) = View::ALL.into_iter().find(|&v| tab_id(v) == id) else {
                        return Ok(false);
                    };
                    Msg::Open(view)
                }
                Action::Activate | Action::Select => {
                    let Some(member) = layout.visible.iter().find(|m| m.id == id) else {
                        return Ok(false);
                    };
                    if action == Action::Select {
                        Msg::Select(member.row)
                    } else {
                        Msg::Activate(member.row)
                    }
                }
                Action::Focus => return Ok(false),
            };
            layout.link.send(msg);
        }
        self.session.drain_ready()?;
        Ok(true)
    }
    pub fn step(&mut self, step: AutomationStep) -> std::result::Result<(), AutomationError> {
        self.session.execute(step)?;
        Ok(())
    }
}
