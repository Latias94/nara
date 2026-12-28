//! Single writer and ordered local publication history shared by both dimensions.
use crate::{NavQueryError, NavQueryFilter, OffMeshLinkId, OffMeshLinkPolicy};
use hodox::{
    NavChangeSet, NavTransaction, NavWorld, PathOutput, PortalDelta, QueryBudget, QueryScratch,
    SearchOutcome, SurfaceLocation, SurfacePoint, TransactionError,
    identity::{AgentProfile, ObstacleId, OffMeshLinkId as LinkId},
    verim::DVec3,
};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
};

thread_local! {
    static SEARCH: std::cell::RefCell<(usize, QueryScratch)> =
        std::cell::RefCell::new((32, QueryScratch::with_capacity(128, 32)));
}

/// Fixed tick, stream sequence, affected identities and directed portal edits.
/// Each world retains its last 1,024 entries in publication order. Sequence numbers
/// start at zero and continue across ticks. Restore a consumer's cursor alongside
/// its world on rollback. If the next sequence predates the retained entries,
/// rebuild from the committed view before consuming further changes.
pub type NavPublication = (u64, u64, NavChangeSet, PortalDelta);
#[cfg(any(feature = "3d", feature = "scene-runtime"))]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Retirement {
    Retired,
    StaleOwner,
    Failed,
}
#[derive(Debug, Default, Clone)]
pub(crate) struct History<V> {
    #[cfg(feature = "rollback")]
    pub window_digest: [u8; 32],
    #[cfg(feature = "rollback")]
    pub roots: Arc<VecDeque<Option<RootPair<V>>>>,
    pub dimension: std::marker::PhantomData<V>,
    pub tick: u64,
    pub seq: u64,
    pub log: Arc<VecDeque<NavPublication>>,
}
#[cfg(feature = "rollback")]
type RootPair<V> = (Arc<hodox::NavSnapshot<V>>, Arc<hodox::NavSnapshot<V>>);
impl<V: SurfacePoint> History<V> {
    pub fn record(
        &mut self,
        (changes, delta): (NavChangeSet, PortalDelta),
        _before: Arc<hodox::NavSnapshot<V>>,
        _after: &NavWorld<V>,
    ) {
        #[cfg(feature = "rollback")]
        {
            let roots = Arc::make_mut(&mut self.roots);
            if roots.len() == 1024 {
                roots.pop_front();
            }
            roots.push_back((!delta.1.is_empty()).then(|| (_before, _after.capture())));
        }
        self.append((self.tick, self.seq, changes, delta));
    }
    pub(crate) fn append(&mut self, entry: NavPublication) {
        let log = Arc::make_mut(&mut self.log);
        if log.len() == 1024
            && let Some(_old) = log.pop_front()
        {
            #[cfg(feature = "rollback")]
            crate::rollback::toggle_publication(&mut self.window_digest, &_old);
        }
        #[cfg(feature = "rollback")]
        crate::rollback::toggle_publication(&mut self.window_digest, &entry);
        log.push_back(entry);
        self.seq += 1;
    }
}
#[derive(Debug, Clone)]
pub(crate) struct PolicyEdit<V> {
    pub(crate) tick: u64,
    pub(crate) before: Arc<hodox::NavSnapshot<V>>,
    pub(crate) after: Arc<hodox::NavSnapshot<V>>,
    pub(crate) key: LinkId,
    pub(crate) previous: hodox::filter::OffMeshLinkPolicy,
}
/// Derive both indices in registration order. Mutations invalidate the entire index.
#[derive(Debug, Default, Clone)]
pub(crate) struct LinkRegistry {
    forward: Arc<BTreeMap<OffMeshLinkId, LinkId>>,
    index: std::sync::OnceLock<Arc<LinkIndex>>,
}
#[derive(Debug, Default, Clone)]
struct LinkIndex {
    reverse: BTreeMap<LinkId, OffMeshLinkId>,
    #[cfg(feature = "rollback")]
    ordinals: BTreeMap<OffMeshLinkId, usize>,
}
impl std::ops::Deref for LinkRegistry {
    type Target = BTreeMap<OffMeshLinkId, LinkId>;
    fn deref(&self) -> &Self::Target {
        &self.forward
    }
}
impl std::ops::DerefMut for LinkRegistry {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.index.take();
        Arc::make_mut(&mut self.forward)
    }
}
impl FromIterator<(OffMeshLinkId, LinkId)> for LinkRegistry {
    fn from_iter<I: IntoIterator<Item = (OffMeshLinkId, LinkId)>>(iter: I) -> Self {
        Self {
            forward: Arc::new(iter.into_iter().collect()),
            index: Default::default(),
        }
    }
}
impl LinkRegistry {
    fn lookup(&self) -> &LinkIndex {
        self.index.get_or_init(|| {
            let mut index = LinkIndex::default();
            for (&id, &key) in self.forward.iter() {
                #[cfg(feature = "rollback")]
                index.ordinals.insert(id, index.reverse.len());
                index.reverse.insert(key, id);
            }
            Arc::new(index)
        })
    }
    #[cfg(feature = "rollback")]
    pub fn ordinal(&self, id: OffMeshLinkId) -> Option<usize> {
        self.lookup().ordinals.get(&id).copied()
    }
}
#[derive(Debug)]
pub(crate) struct Runtime<V: SurfacePoint> {
    pub world: NavWorld<V>,
    pub history: History<V>,
    pub ids: LinkRegistry,
    pub profile: AgentProfile,
    pub(crate) obstacles: Vec<hodox::DynamicObstacle<V>>,
    pub(crate) policy_edit: Option<PolicyEdit<V>>,
}
impl<V: SurfacePoint> Default for Runtime<V> {
    fn default() -> Self {
        Self {
            world: NavWorld::new(),
            history: History::default(),
            ids: LinkRegistry::default(),
            profile: AgentProfile::humanoid_default(),
            obstacles: Vec::new(),
            policy_edit: None,
        }
    }
}
// Cloning a host checkpoint forks publication authority, never the tile data.
impl<V: SurfacePoint> Clone for Runtime<V> {
    fn clone(&self) -> Self {
        let mut world = NavWorld::new();
        world.restore(&self.world.capture());
        Self {
            world,
            history: self.history.clone(),
            ids: self.ids.clone(),
            profile: self.profile,
            obstacles: self.obstacles.clone(),
            policy_edit: self.policy_edit.clone(),
        }
    }
}
impl From<OffMeshLinkPolicy> for hodox::filter::OffMeshLinkPolicy {
    fn from(value: OffMeshLinkPolicy) -> Self {
        match value {
            OffMeshLinkPolicy::Open => Self::Open,
            OffMeshLinkPolicy::Closed => Self::Closed,
            OffMeshLinkPolicy::DrainOnly => Self::DrainOnly,
        }
    }
}
pub(crate) struct Planned<V> {
    pub path: PathOutput<V>,
    #[cfg(feature = "rollback")]
    pub recipe: Recipe<V>,
}
/// Re-run the original request against its immutable root, then consume the
/// recorded prefix. The private funnel dependencies never cross the wire.
#[cfg(feature = "rollback")]
#[derive(Debug, Clone)]
pub(crate) struct Recipe<V> {
    pub root: Arc<hodox::NavSnapshot<V>>,
    pub profile: AgentProfile,
    pub start: SurfaceLocation<V>,
    pub goal: V,
    pub end: Option<SurfaceLocation<V>>,
    pub filter: NavQueryFilter,
    pub partial: bool,
}
#[cfg(feature = "rollback")]
impl<V: PartialEq> PartialEq for Recipe<V> {
    fn eq(&self, other: &Self) -> bool {
        self.start == other.start
            && self.goal == other.goal
            && self.end == other.end
            && self.filter == other.filter
            && self.partial == other.partial
            && self.profile == other.profile
            && self.root == other.root
    }
}
impl<V: SurfacePoint> Runtime<V> {
    #[cfg(feature = "rollback")]
    pub fn restore(&mut self, checkpoint: &Self) {
        // Clone also forks the world's transaction and provisional authority.
        *self = checkpoint.clone();
    }
    pub fn mounted(
        world: NavWorld<V>,
        profile: AgentProfile,
        ids: impl Iterator<Item = (OffMeshLinkId, LinkId)>,
    ) -> Self {
        Self {
            world,
            profile,
            ids: ids.collect(),
            ..Self::default()
        }
    }
    // A cooked mount supplies an already committed root. Publish the difference
    // from the outgoing world, including withdrawals on asset replacement.
    pub fn record_mount(&mut self, previous: &Self) {
        use hodox::PortalChange;
        use std::collections::BTreeSet;
        let old = previous.world.view();
        let view = self.world.view();
        let before = old.regional_graph().portals();
        let after = view.regional_graph().portals();
        let mut portals = Vec::new();
        for id in before.keys().chain(after.keys()).collect::<BTreeSet<_>>() {
            match (before.get(id), after.get(id)) {
                (Some(a), Some(b)) if a != b => portals.push(PortalChange::Updated(*a, *b)),
                (Some(a), None) => portals.push(PortalChange::Removed(*a)),
                (None, Some(b)) => portals.push(PortalChange::Added(*b)),
                _ => {}
            }
        }
        let keys = old
            .tiles()
            .iter()
            .chain(view.tiles().iter())
            .map(|(k, _)| *k)
            .collect::<BTreeSet<_>>();
        let links = previous
            .ids
            .values()
            .chain(self.ids.values())
            .copied()
            .collect::<BTreeSet<_>>();
        let policies = links
            .iter()
            .filter_map(|&id| {
                let current = view.policy(id);
                (old.policy(id) != current).then_some((
                    id,
                    current.unwrap_or(hodox::filter::OffMeshLinkPolicy::Closed),
                ))
            })
            .collect();
        self.history = previous.history.clone();
        self.history.record(
            (
                NavChangeSet {
                    admission: view.admission_revision(),
                    topology: view.topology_revision(),
                    pose: view.pose_revision(),
                    moved: Vec::new(),
                    tiles: keys.iter().filter(|k| k.0.0 == 0).map(|k| k.1).collect(),
                    tile_keys: keys.into_iter().collect(),
                    links: links.into_iter().collect(),
                },
                PortalDelta(policies, portals),
            ),
            previous.world.capture(),
            &self.world,
        );
    }
    pub fn record_projection_change(&mut self) {
        let view = self.world.view();
        self.history.record(
            (
                NavChangeSet {
                    admission: view.admission_revision(),
                    topology: view.topology_revision(),
                    pose: view.pose_revision(),
                    moved: Vec::new(),
                    tile_keys: Vec::new(),
                    tiles: Vec::new(),
                    links: Vec::new(),
                },
                PortalDelta(Vec::new(), Vec::new()),
            ),
            self.world.capture(),
            &self.world,
        );
    }
    pub fn tx(&self) -> NavTransaction<V> {
        self.world.begin_transaction_at(self.history.tick)
    }
    pub fn commit(&mut self, tx: NavTransaction<V>) -> Result<(), TransactionError> {
        let before = self.world.capture();
        let publication = self.world.commit(tx)?;
        self.history.record(publication, before, &self.world);
        Ok(())
    }
    #[cfg(any(feature = "3d", feature = "scene-runtime"))]
    pub fn retire(
        &mut self,
        coord: hodox::identity::TileCoord,
        owner: hodox::TileOwner,
    ) -> Retirement {
        if self.world.view().tile_owner(coord) != Some(owner) {
            return Retirement::StaleOwner;
        }
        let mut tx = self.tx();
        tx.retire_tile(coord, owner);
        if self.commit(tx).is_ok() {
            Retirement::Retired
        } else {
            Retirement::Failed
        }
    }
    #[cfg(any(feature = "3d", feature = "scene-runtime"))]
    pub fn stage(
        &mut self,
        tx: NavTransaction<V>,
        coords: impl Iterator<Item = hodox::identity::TileCoord>,
        owner: hodox::TileOwner,
    ) -> Result<(), TransactionError> {
        let token = self.world.publish_provisional(tx)?;
        let candidate = self
            .world
            .provisional_view()
            .ok_or(TransactionError::StaleToken)?;
        if coords
            .into_iter()
            .any(|coord| candidate.tile_owner(coord) != Some(owner))
        {
            self.world.cancel_provisional(&token)?;
            return Err(TransactionError::StaleToken);
        }
        Ok(())
    }
    #[cfg(any(feature = "3d", feature = "scene-runtime"))]
    pub fn decide(&mut self, accept: bool) -> Result<(), TransactionError> {
        // Restoring a snapshot issues new authority. Only the matching activation
        // may obtain it, after the host gate has made its decision.
        let token = self
            .world
            .provisional_token()
            .ok_or(TransactionError::StaleToken)?;
        if accept {
            let before = self.world.capture();
            self.history.record(
                self.world.finalize_provisional(&token)?,
                before,
                &self.world,
            );
        } else {
            self.world.cancel_provisional(&token)?;
        }
        Ok(())
    }
    /// Host triangle numbers follow the bundle's canonical tile order.
    pub fn face_index(&self, key: hodox::identity::SurfaceKey) -> Option<u32> {
        let view = self.world.view();
        let mut offset = 0u32;
        for (coord, tile) in view.tiles().iter() {
            if *coord == key.tile_key() {
                return offset.checked_add(tile.resolve_face(key)?);
            }
            offset = offset.checked_add(u32::try_from(tile.triangles().len()).ok()?)?;
        }
        None
    }
    pub fn valid_since(&self, corridor: &hodox::PathCorridor, seq: u64) -> bool {
        if seq == self.history.seq {
            return !corridor.is_empty();
        }
        let Some(count) = self.history.seq.checked_sub(seq) else {
            return false;
        };
        let log = &self.history.log;
        if count > log.len() as u64 {
            return false;
        }
        let view = self.world.view();
        log.range(log.len() - count as usize..)
            .all(|(_, _, changes, _)| corridor.validate(changes, &view))
    }
    pub fn filter(&self, f: &NavQueryFilter) -> hodox::filter::NavQueryFilter {
        f.hodox(self.profile)
    }
    pub fn set_policy(&mut self, id: OffMeshLinkId, policy: OffMeshLinkPolicy) -> bool {
        let Some(&key) = self.ids.get(&id) else {
            return false;
        };
        if self.world.view().policy(key) == Some(policy.into()) {
            return true;
        }
        let Some(previous) = self.world.view().policy(key) else {
            return false;
        };
        let before = self.world.capture();
        let tick = self.history.tick;
        let mut tx = self.tx();
        tx.set_link_policy(key, policy.into());
        if self.commit(tx).is_err() {
            return false;
        }
        // Coalesce a same-tick undo only if no other writer touched either root.
        // Consumers still see both admission deltas in order.
        if let Some(edit) = self.policy_edit.take()
            && edit.tick == tick
            && edit.key == key
            && edit.previous == policy.into()
            && Arc::ptr_eq(&before, &edit.after)
        {
            self.world.restore(&edit.before);
            let publication = Arc::make_mut(&mut self.history.log)
                .back_mut()
                .expect("just published");
            #[cfg(feature = "rollback")]
            crate::rollback::toggle_publication(&mut self.history.window_digest, publication);
            publication.2.admission = self.world.view().admission_revision();
            #[cfg(feature = "rollback")]
            crate::rollback::toggle_publication(&mut self.history.window_digest, publication);
        } else {
            self.policy_edit = Some(PolicyEdit {
                tick,
                key,
                previous,
                before,
                after: self.world.capture(),
            });
        }
        true
    }
    pub fn insert(
        &mut self,
        id: OffMeshLinkId,
        edit: impl FnOnce(&mut NavTransaction<V>, LinkId),
    ) -> Result<(), NavQueryError> {
        let before = self.world.capture();
        let key = self
            .world
            .allocate_link_id()
            .ok_or(NavQueryError::LinkLimit)?;
        let mut tx = self.tx();
        edit(&mut tx, key);
        if self.commit(tx).is_err() {
            self.world.restore(&before);
            return Err(NavQueryError::InvalidLinkEndpoints);
        }
        self.ids.insert(id, key);
        Ok(())
    }
    pub fn remove(&mut self, id: OffMeshLinkId) -> bool {
        let Some(&key) = self.ids.get(&id) else {
            return false;
        };
        let mut tx = self.tx();
        tx.remove_link(key);
        if self.commit(tx).is_err() {
            return false;
        }
        self.ids.remove(&id);
        true
    }
    pub fn replace_obstacles(
        &mut self,
        bounds: impl Iterator<Item = (V, V)>,
    ) -> Result<bool, TransactionError> {
        let radius = self.profile.radius();
        let mut inputs = bounds
            .map(|(min, max)| {
                let mut obstacle = hodox::DynamicObstacle::new(
                    V::from_xyz(snap(min.xyz(), f64::floor)),
                    V::from_xyz(snap(max.xyz(), f64::ceil)),
                );
                // Round the effective footprint outward too. The profile radius may be non-dyadic.
                obstacle.padding = (radius * 256.).ceil() / 256. - radius;
                obstacle
            })
            .peekable();
        // A settled obstacle set needs neither a transaction nor a new buffer.
        let mut first = 0;
        while let Some(next) = inputs.peek()
            && self.obstacles.get(first) == Some(next)
        {
            first += 1;
            inputs.next();
        }
        if first == self.obstacles.len() && inputs.peek().is_none() {
            return Ok(false);
        }
        let obstacles: Vec<_> = self.obstacles[..first]
            .iter()
            .copied()
            .chain(inputs)
            .collect();
        let mut tx = self.tx();
        for (i, &obstacle) in obstacles.iter().enumerate() {
            if self.obstacles.get(i) != Some(&obstacle) {
                tx.upsert_obstacle(ObstacleId(i as u64), obstacle);
            }
        }
        for i in obstacles.len()..self.obstacles.len() {
            tx.remove_obstacle(ObstacleId(i as u64));
        }
        self.commit(tx)?;
        self.obstacles = obstacles;
        Ok(true)
    }
    pub fn carve(&mut self, budget: usize) -> Result<hodox::StepCarveReport, TransactionError> {
        self.carve_with_limits(budget, Default::default())
    }
    pub fn carve_with_limits(
        &mut self,
        budget: usize,
        limits: hodox::CarveBudget,
    ) -> Result<hodox::StepCarveReport, TransactionError> {
        let before = self.world.capture();
        let report = self
            .world
            .step_tier1_carving_at(self.history.tick, budget, limits)?;
        for p in &report.publications {
            self.history.record(
                (p.changes.clone(), p.delta.clone()),
                before.clone(),
                &self.world,
            );
        }
        Ok(report)
    }
    pub fn nearest(&self, point: V, snap: f32, f: &NavQueryFilter) -> Option<SurfaceLocation<V>> {
        if snap.is_nan() || snap < 0. || !point.xyz().is_finite() {
            return None;
        }
        let radius = f64::from(snap.min(f32::MAX));
        let extent = V::from_xyz(DVec3::splat(radius));
        let hit = self
            .world
            .view()
            .query()
            .nearest_surface(point, extent, self.filter(f))?;
        (hit.distance_squared <= radius * radius).then_some(SurfaceLocation {
            key: hit.key,
            point: hit.point,
        })
    }
    pub fn endpoint(&self, point: V, snap: f32, f: &NavQueryFilter) -> Option<SurfaceLocation<V>> {
        let hit = self.nearest(point, snap, f)?;
        if f.area_mask != crate::NavAreaMask::ALL
            && hit.point != point
            && let Some(all) = self.nearest(point, snap, &NavQueryFilter::default())
            && (all.point.xyz() - point.xyz()).length_squared()
                < (hit.point.xyz() - point.xyz()).length_squared()
        {
            return None;
        }
        Some(hit)
    }
    pub fn plan(
        &self,
        start: SurfaceLocation<V>,
        goal: V,
        end: Option<SurfaceLocation<V>>,
        filter: &NavQueryFilter,
        partial: bool,
    ) -> Option<(Planned<V>, bool)> {
        if !goal.xyz().is_finite() || (!partial && end.is_none()) {
            return None;
        }
        let target = end.or_else(|| self.nearest(goal, f32::INFINITY, filter))?;
        let view = self.world.view();
        let query = view.query();
        let f = self.filter(filter);
        let request = hodox::PathRequest {
            budget: QueryBudget(u32::MAX),
            partial,
        };
        SEARCH.with_borrow_mut(|(n, scratch)| {
            loop {
                let mut path = PathOutput::with_capacity(*n);
                let outcome = if end.is_none() && !V::HAS_ELEVATION {
                    // The convenience partial fallback has no retained goal location.
                    query.find_path(start.point, target.point, f, request, scratch, &mut path)
                } else {
                    query.find_path_from(start, target, f, request, scratch, &mut path)
                };
                match outcome {
                    SearchOutcome::ScratchTooSmall if *n < 1 << 20 => {
                        *n *= 2;
                        *scratch = QueryScratch::with_capacity(*n * 4, *n);
                    }
                    SearchOutcome::Complete | SearchOutcome::Partial => {
                        return Some((
                            Planned {
                                path,
                                #[cfg(feature = "rollback")]
                                recipe: Recipe {
                                    root: self.world.capture(),
                                    profile: self.profile,
                                    start,
                                    goal,
                                    end,
                                    filter: filter.clone(),
                                    partial,
                                },
                            },
                            end.is_none() || outcome == SearchOutcome::Partial,
                        ));
                    }
                    _ => return None,
                }
            }
        })
    }
    pub fn pull(
        &self,
        corridor: &hodox::PathCorridor,
        #[cfg(feature = "rollback")] recipe: &Option<Recipe<V>>,
    ) -> Option<Planned<V>> {
        let view = self.world.view();
        SEARCH.with_borrow_mut(|(n, scratch)| {
            loop {
                let mut path = PathOutput::with_capacity(*n);
                match view.query().pull_funnel(
                    corridor,
                    QueryBudget(u32::MAX),
                    scratch,
                    &mut path.steps,
                ) {
                    SearchOutcome::Complete => {
                        path.corridor = corridor.clone();
                        return Some(Planned {
                            path,
                            #[cfg(feature = "rollback")]
                            recipe: recipe.clone()?,
                        });
                    }
                    SearchOutcome::ScratchTooSmall if *n < 1 << 20 => {
                        *n *= 2;
                        *scratch = QueryScratch::with_capacity(*n * 4, *n);
                    }
                    _ => return None,
                }
            }
        })
    }
    pub fn marker(&self, key: LinkId, start: V) -> Option<(OffMeshLinkId, bool, crate::NavAreaId)> {
        let id = *self.ids.lookup().reverse.get(&key)?;
        let link = *self.world.view().link(key)?;
        Some((
            id,
            link.points[1] == start,
            crate::NavAreaId(link.desc.area.index() as u8),
        ))
    }
}
fn snap(v: DVec3, round: fn(f64) -> f64) -> DVec3 {
    DVec3::new(round(v.x * 256.), round(v.y * 256.), round(v.z * 256.)) / 256.
}
