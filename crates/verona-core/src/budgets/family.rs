//! Account for work done in detached sessions and arbitrate shared provider allowances (#451).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{OpenOptions, TryLockError};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use verona_catalog::model::Catalog;
use verona_config::{lock::FileLock, schema::BUDGETS};
use verona_model::{
    id::{AttemptId, ObjectRef, ScopeId, Seq, SessionId},
    refs::Timestamp,
    session::SessionChildOf,
};
use verona_types::{BilledTokens, Usd};

use super::{Limits, Meter, Metric, Quota, Spend};
use crate::{
    api::ApiError, controls::SettingsError, r#loop::LoopError, roles::RoleError, session::Session,
};

/// Quantities for a session or scope. Cost is rounded once, after combining
/// the charges from each member's own frozen catalog.
#[derive(Debug, Clone, Copy)]
pub(super) struct Totals {
    tokens: Option<BilledTokens>,
    usd: Option<Usd>,
    iterations: u64,
}

impl Default for Totals {
    fn default() -> Self {
        Self {
            tokens: Some(BilledTokens::ZERO),
            usd: Some(Usd::ZERO),
            iterations: 0,
        }
    }
}

impl Totals {
    fn of(s: &Spend) -> Self {
        Self {
            tokens: s.tokens(),
            usd: s.usage.cost_usd,
            iterations: s.iterations,
        }
    }

    fn add(&mut self, other: Self) {
        self.tokens = self
            .tokens
            .zip(other.tokens)
            .map(|(a, b)| a.saturating_add(b));
        self.usd = self.usd.zip(other.usd).and_then(|(a, b)| a.checked_add(b));
        self.iterations = self.iterations.saturating_add(other.iterations);
    }

    pub(super) fn value(self, metric: Metric, age: Duration) -> Option<u64> {
        match metric {
            Metric::Tokens => self.tokens.map(BilledTokens::get),
            Metric::CostMicrousd => self.usd.map(|usd| usd.floor_micro_usd().get()),
            Metric::Iterations => Some(self.iterations),
            Metric::ElapsedMs => Some(u64::try_from(age.as_millis()).unwrap_or(u64::MAX)),
        }
    }
}

pub(super) struct Target {
    pub owner: Option<SessionId>,
    pub scope: Option<ScopeId>,
    pub quota: Quota,
    pub spend: Totals,
    /// Wall-clock time since the scope started, by the session's clock.
    pub age: Duration,
}

#[derive(Debug, Clone)]
struct Node {
    parent: Option<SessionChildOf>,
    children: BTreeMap<SessionId, verona_model::refs::EventRef>,
    attempts: BTreeMap<AttemptId, (ScopeId, Option<AttemptId>)>,
    started: BTreeMap<Option<ScopeId>, Timestamp>,
    totals: BTreeMap<Option<ScopeId>, Totals>,
    unsettled: BTreeSet<Option<ScopeId>>,
}

impl Node {
    fn new(s: &Session, meter: &Meter) -> Self {
        Self {
            parent: s.state().session.parent,
            children: s
                .state()
                .session
                .children
                .iter()
                .map(|(id, (_, at))| (*id, *at))
                .collect(),
            attempts: s
                .state()
                .attempts
                .attempts()
                .map(|a| (a.id, (a.scope_id, a.parent_attempt_id)))
                .collect(),
            started: meter.started.clone(),
            totals: meter
                .spend
                .iter()
                .map(|(sc, sp)| (*sc, Totals::of(sp)))
                .collect(),
            unsettled: meter.unsettled.values().flatten().copied().collect(),
        }
    }

    fn scopes(&self, attempt: Option<AttemptId>) -> Vec<Option<ScopeId>> {
        super::scopes(attempt, |id| self.attempts.get(&id).copied())
    }
}

#[derive(Debug)]
struct Peer {
    session: Session,
    meter: Meter,
    catalog_ref: Option<ObjectRef>,
    catalog: Option<Catalog>,
    node: Option<(Seq, Node)>,
}

impl Peer {
    fn refresh(&mut self, head: Seq) -> Result<(), LoopError> {
        if self.session.head() != head {
            self.session.catch_up()?;
        }
        let version = self.session.state().config.applied().len();
        if self.meter.config_version != Some(version) {
            let settings = self.session.settings()?;
            if self.catalog_ref != settings.catalog_ref {
                self.meter = Meter::default();
                self.catalog = None;
                self.catalog_ref = settings.catalog_ref;
            }
            self.meter.limits = Limits::parse(settings.ambient.get(BUDGETS.name))?;
            self.meter.config_version = Some(version);
        }
        Ok(())
    }

    fn node(&mut self) -> Result<Node, LoopError> {
        if let Some((head, node)) = &self.node
            && *head == self.session.head()
        {
            return Ok(node.clone());
        }
        let catalog = if let Some(catalog) = &self.catalog {
            catalog
        } else {
            let catalog = if let Some(reference) = self.catalog_ref {
                let object = self
                    .session
                    .store()
                    .get(reference.as_digest())
                    .map_err(SettingsError::from)?;
                Catalog::thaw(&object.bytes).map_err(RoleError::from)?
            } else {
                verona_catalog::snapshot::bundled().map_err(RoleError::from)?
            };
            self.catalog.insert(catalog)
        };
        self.meter.refresh(&self.session, catalog)?;
        let node = Node::new(&self.session, &self.meter);
        self.node = Some((self.session.head(), node.clone()));
        Ok(node)
    }
}

fn constraints(
    session: &Session,
    limits: &Limits,
    attempt: Option<AttemptId>,
) -> Vec<(Option<ScopeId>, Quota)> {
    super::scope_chain(session, attempt)
        .into_iter()
        .map(|scope| (scope, limits.quota(scope)))
        .collect()
}

type Lineage = BTreeMap<SessionId, Vec<(Option<ScopeId>, Quota)>>;

#[derive(Debug, Default)]
struct Constraints {
    lineage: Lineage,
    subtree: Option<(SessionId, Option<verona_model::refs::EventRef>)>,
}

#[derive(Debug, Default)]
pub(crate) struct Family {
    peers: BTreeMap<SessionId, Peer>,
    pub(crate) directory: Option<PathBuf>,
    pub(super) root: Option<SessionId>,
    pub(crate) permit: Option<Permit>,
}

impl Family {
    pub(super) fn clear_root(&mut self) {
        self.root = None;
    }
    fn peer(&mut self, local: &Session, id: SessionId) -> Result<Option<&mut Peer>, LoopError> {
        let head = local.env().journal.head(&id).map_err(ApiError::from)?;
        if head == Seq::ZERO {
            return Ok(None); // A reservation can precede publication of the child.
        }
        let peer = self.peers.entry(id).or_insert_with(|| Peer {
            session: Session::empty(local.env().clone(), id),
            meter: Meter::default(),
            catalog_ref: None,
            catalog: None,
            node: None,
        });
        peer.refresh(head)?;
        Ok(Some(peer))
    }

    fn constraints(
        &mut self,
        session: &Session,
        limits: &Limits,
        active: Option<AttemptId>,
    ) -> Result<Constraints, LoopError> {
        self.root = None;
        let local = session.id();
        let mut found = Constraints::default();
        let mut member = (
            local,
            session.state().session.parent,
            constraints(session, limits, active),
        );
        loop {
            let (id, link, quotas) = member;
            if quotas.iter().any(|(_, q)| *q != Quota::default()) {
                found.subtree = Some((id, link.map(|p| p.cause)));
            }
            if quotas.iter().any(|(_, q)| q.has_provider_limit()) {
                self.root = Some(id);
            }
            if found.lineage.insert(id, quotas).is_some() {
                return Err(LoopError::BudgetFamily("cycle in parent links".into()));
            }
            let Some(p) = link else { break };
            let parent = self
                .peer(session, p.parent_session_id)?
                .ok_or_else(|| LoopError::BudgetFamily("missing parent journal".into()))?;
            if parent
                .session
                .state()
                .session
                .children
                .get(&id)
                .map(|(_, cause)| *cause)
                != Some(p.cause)
            {
                return Err(LoopError::BudgetFamily("unlinked child session".into()));
            }
            member = (
                p.parent_session_id,
                parent.session.state().session.parent,
                constraints(&parent.session, &parent.meter.limits, p.parent_attempt_id),
            );
        }
        Ok(found)
    }

    pub(super) fn targets(
        &mut self,
        session: &Session,
        meter: &mut Meter,
        catalog: &Catalog,
        active: Option<AttemptId>,
    ) -> Result<Vec<Target>, LoopError> {
        let local = session.id();
        let Constraints { lineage, subtree } = self.constraints(session, &meter.limits, active)?;
        // A removed ancestor limit can leave a durable child control to clear.
        // Unlimited families need no sibling journals or provider usage objects.
        let mut targets = vec![];
        for (id, scopes) in &lineage {
            for (scope, quota) in scopes.iter().filter(|(_, q)| *q == Quota::default()) {
                targets.push(Target {
                    owner: (*id != local).then_some(*id),
                    scope: *scope,
                    quota: *quota,
                    spend: Totals::default(),
                    age: Duration::ZERO,
                });
            }
        }
        let Some((root, root_cause)) = subtree else {
            return Ok(targets);
        };
        meter.refresh(session, catalog)?;
        let mut nodes = BTreeMap::from([(local, Node::new(session, meter))]);
        // Read the actual parent/child links, including archived children. A
        // duplicate link must never charge one session in two subtrees.
        let mut stack = vec![(root, root_cause)];
        let mut order = Vec::new();
        let mut added = BTreeSet::new();
        while let Some((id, cause)) = stack.pop() {
            if !added.insert(id) {
                return Err(LoopError::BudgetFamily(
                    "repeated child in session tree".into(),
                ));
            }
            if id != local {
                let Some(peer) = self.peer(session, id)? else {
                    continue;
                };
                nodes.insert(id, peer.node()?);
            }
            let n = &nodes[&id];
            if n.parent.map(|p| p.cause) != cause {
                return Err(LoopError::BudgetFamily(
                    "child creation cause does not match its parent".into(),
                ));
            }
            stack.extend(n.children.iter().map(|(id, at)| (*id, Some(*at))));
            order.push(id);
        }
        if !added.contains(&local) {
            return Err(LoopError::BudgetFamily("unlinked child session".into()));
        }
        let now = session.env().clock.now();
        for id in order.into_iter().rev() {
            let mut n = nodes.remove(&id).ok_or_else(|| {
                LoopError::BudgetFamily("visited session missing from the session tree".into())
            })?;
            // With the dispatch lease held, any unresolved dispatch predates
            // this owner. Until recovery records its outcome, billing is unknown.
            if self.permit.is_some() {
                for sc in &n.unsettled {
                    let t = n.totals.entry(*sc).or_default();
                    t.usd = None;
                    t.tokens = None;
                }
            }
            if let Some(scopes) = lineage.get(&id) {
                for &(scope, quota) in scopes.iter().filter(|(_, q)| *q != Quota::default()) {
                    let start = n.started.get(&scope).copied().unwrap_or(now);
                    targets.push(Target {
                        owner: (id != local).then_some(id),
                        scope,
                        quota,
                        spend: n.totals.get(&scope).copied().unwrap_or_default(),
                        age: now.saturating_duration_since(start),
                    });
                }
            }
            if let Some(p) = n.parent
                && id != root
            {
                let total = n.totals.get(&None).copied().unwrap_or_default();
                let parent = nodes.get_mut(&p.parent_session_id).ok_or_else(|| {
                    LoopError::BudgetFamily("parent session missing from the session tree".into())
                })?;
                for scope in parent.scopes(p.parent_attempt_id) {
                    parent.totals.entry(scope).or_default().add(total);
                }
            }
        }
        Ok(targets)
    }

    pub(super) fn lock(&self) -> Option<Gate> {
        self.root.map(|root| Gate {
            root,
            directory: self.directory.clone(),
        })
    }
}

pub(super) struct Gate {
    pub(super) root: SessionId,
    directory: Option<PathBuf>,
}

#[derive(Debug)]
pub(crate) enum Permit {
    Disk {
        _lock: FileLock,
    },
    Memory {
        _guard: tokio::sync::OwnedMutexGuard<()>,
    },
}

// In-memory embeddings share a gate by the globally unique root ID.
type Locks = BTreeMap<SessionId, Weak<tokio::sync::Mutex<()>>>;
static LOCKS: OnceLock<Mutex<Locks>> = OnceLock::new();

impl Gate {
    pub(super) async fn acquire(self) -> Result<Permit, LoopError> {
        if let Some(dir) = self.directory {
            let file = OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(dir.join(format!("{}.budget-lock", self.root)))
                .map_err(LoopError::BudgetLock)?;
            loop {
                match file.try_lock() {
                    Ok(()) => {
                        return Ok(Permit::Disk {
                            _lock: FileLock::new(file),
                        });
                    }
                    Err(TryLockError::Error(e)) => return Err(LoopError::BudgetLock(e)),
                    Err(TryLockError::WouldBlock) => {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }
            }
        }
        let lock = {
            let mut cache = LOCKS
                .get_or_init(Mutex::default)
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache.retain(|_, v| v.strong_count() > 0);
            if let Some(lock) = cache.get(&self.root).and_then(Weak::upgrade) {
                lock
            } else {
                let lock = Arc::new(tokio::sync::Mutex::new(()));
                cache.insert(self.root, Arc::downgrade(&lock));
                lock
            }
        };
        Ok(Permit::Memory {
            _guard: lock.lock_owned().await,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;

    use verona_model::id::{IdGen, SequentialIdGen};

    use super::*;

    #[tokio::test]
    async fn an_inherited_descriptor_cannot_delay_the_next_dispatch() {
        let dir = tempfile::tempdir().unwrap();
        let root = SequentialIdGen::new().next_id();
        let gate = Gate {
            root,
            directory: Some(dir.path().to_owned()),
        };
        let permit = gate.acquire().await.unwrap();
        let Permit::Disk { _lock: lock } = &permit else {
            panic!("expected a file lock");
        };
        // Model a launch between fork and exec without depending on its timing.
        let inherited = lock.file().try_clone().unwrap();
        let next = File::open(dir.path().join(format!("{root}.budget-lock"))).unwrap();
        assert!(matches!(next.try_lock(), Err(TryLockError::WouldBlock)));
        drop(permit);
        next.try_lock().unwrap();
        drop(inherited);
    }
}
