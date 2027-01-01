//! Single writer and ordered local publication history shared by both dimensions.
mod areas;
mod corridor;
pub(crate) mod local;
mod obstacle;

use nara_ecs::bevy_ecs::{
    entity_disabling::DefaultQueryFilters,
    query::{FilteredAccess, QueryBuilder, QueryData, QueryFilter},
};

use crate::{NavQueryError, NavQueryFilter, OffMeshLinkId, OffMeshLinkPolicy};
pub(crate) use corridor::{ApplyStep, LiveCorridor, SurfaceStepResult, agent_motion};
use hodox::{
    NavChangeSet, NavTransaction, NavWorld, PathOutput, PortalDelta, QueryBudget, QueryScratch,
    SearchOutcome, SurfaceLocation, SurfacePoint, TransactionError,
    identity::{AgentProfile, ObstacleId, OffMeshLinkId as LinkId},
    verim::DVec3,
};
pub use obstacle::NavObstacleIsland;
pub(crate) use obstacle::{Attachment, Carve};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
};

// Pose resolution must see ancestors hidden by any registered disabling component.
pub(crate) fn include_disabled<D: QueryData, F: QueryFilter>(builder: &mut QueryBuilder<D, F>) {
    let mut access = FilteredAccess::default();
    if let Some(filters) = builder.world().get_resource::<DefaultQueryFilters>() {
        for id in filters.disabling_ids() {
            access.access_mut().add_archetypal(id);
        }
    }
    builder.extend_access(access);
}

// Scratch belongs to a worker and dimension. A returned path owns its output,
// so its initial capacity must never reflect a previous query's frontier.
#[derive(Default)]
struct Workspace {
    capacity: usize,
    scratch: QueryScratch,
}
thread_local! {
    static WORKSPACES: std::cell::RefCell<[Workspace; 2]> = Default::default();
}

pub(crate) type Search<T> = Result<T, SearchOutcome>;

impl Workspace {
    fn run<T>(
        elevated: bool,
        mut attempt: impl FnMut(&mut QueryScratch, usize) -> Search<T>,
    ) -> Search<T> {
        const RETAIN: usize = 2048;
        const LIMIT: usize = 1 << 20;
        WORKSPACES.with_borrow_mut(|slots| {
            let slot = &mut slots[usize::from(elevated)];
            let mut output = 32;
            loop {
                let result = if output > RETAIN {
                    attempt(&mut QueryScratch::with_capacity(output * 4, output), output)
                } else {
                    if slot.capacity < output {
                        slot.scratch = QueryScratch::with_capacity(output * 4, output);
                        slot.capacity = output;
                    }
                    attempt(&mut slot.scratch, output)
                };
                match result {
                    Err(SearchOutcome::ScratchTooSmall) if output < LIMIT => output *= 2,
                    other => return other,
                }
            }
        })
    }
}

/// Fixed tick, stream sequence, affected identities and directed portal edits.
/// Each world retains its last 1,024 entries in publication order. Sequence numbers
/// start at zero and continue across ticks. Restore a consumer's cursor alongside
/// its world on rollback. If the next sequence predates the retained entries,
/// rebuild from the committed view before consuming further changes.
pub type NavPublication = (u64, u64, NavChangeSet, PortalDelta);
pub(crate) const HISTORY_CAPACITY: usize = 1024;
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
    #[cfg(feature = "rollback")]
    pub source: ProductSource,
    pub dimension: std::marker::PhantomData<V>,
    pub tick: u64,
    pub seq: u64,
    // First sequence in the uninterrupted suffix of obstacle edits and Tier 1 cuts.
    pub carve_start: u64,
    pub log: Arc<VecDeque<NavPublication>>,
}
#[cfg(feature = "rollback")]
type RootPair<V> = (RetainedRoot<V>, RetainedRoot<V>);
// Lineage (grid and source-edge witnesses) is not part of a Hodox snapshot.
// Retain the immutable source with each historical root across asset reloads.
#[cfg(feature = "rollback")]
#[derive(Clone, Debug, Default)]
pub(crate) enum ProductSource {
    #[default]
    Dynamic,
    #[cfg(feature = "2d")]
    Planar(Arc<hodox_cook::CookedBundle2d>),
    #[cfg(feature = "3d")]
    Spatial(Arc<hodox_cook::CookedBundle3d>),
}
#[cfg(feature = "rollback")]
#[derive(Clone, Debug)]
pub(crate) struct RetainedRoot<V> {
    pub root: Arc<hodox::NavSnapshot<V>>,
    pub source: ProductSource,
}
impl<V: SurfacePoint> History<V> {
    pub fn record(
        &mut self,
        publication: hodox::NavPublication,
        before: Arc<hodox::NavSnapshot<V>>,
        after: &NavWorld<V>,
    ) {
        self.record_publication(publication, before, after);
        self.carve_start = self.seq;
    }
    pub fn only_carves_since(&self, seq: u64) -> bool {
        self.carve_start <= seq && seq < self.seq
    }
    fn record_publication(
        &mut self,
        hodox::NavPublication { changes, delta }: hodox::NavPublication,
        _before: Arc<hodox::NavSnapshot<V>>,
        _after: &NavWorld<V>,
    ) {
        #[cfg(feature = "rollback")]
        {
            let roots = Arc::make_mut(&mut self.roots);
            if roots.capacity() < HISTORY_CAPACITY {
                roots.reserve_exact(HISTORY_CAPACITY - roots.len());
            }
            if roots.len() == HISTORY_CAPACITY {
                roots.pop_front();
            }
            roots.push_back((!delta.portals.is_empty()).then(|| {
                (
                    RetainedRoot {
                        root: _before,
                        source: self.source.clone(),
                    },
                    RetainedRoot {
                        root: _after.capture(),
                        source: self.source.clone(),
                    },
                )
            }));
        }
        self.append((self.tick, self.seq, changes, delta));
    }
    pub(crate) fn append(&mut self, entry: NavPublication) {
        let log = Arc::make_mut(&mut self.log);
        if log.capacity() < HISTORY_CAPACITY {
            log.reserve_exact(HISTORY_CAPACITY - log.len());
        }
        if log.len() == HISTORY_CAPACITY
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
/// The exact publication and policy needed to validate a saved logical corridor.
#[cfg(feature = "rollback")]
#[derive(Debug, Clone)]
pub(crate) struct Recipe<V> {
    pub source: ProductSource,
    pub root: Arc<hodox::NavSnapshot<V>>,
    pub profile: AgentProfile,
    pub filter: NavQueryFilter,
}
#[cfg(feature = "rollback")]
impl<V: PartialEq> PartialEq for Recipe<V> {
    fn eq(&self, other: &Self) -> bool {
        self.filter == other.filter && self.profile == other.profile && self.root == other.root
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
                (Some(a), Some(b)) if a != b => {
                    portals.push(PortalChange::Updated(Box::new(*a), *b))
                }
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
        #[cfg(feature = "rollback")]
        let source = self.history.source.clone();
        self.history = previous.history.clone();
        #[cfg(feature = "rollback")]
        {
            self.history.source = source;
        }
        self.history.record(
            hodox::NavPublication {
                changes: NavChangeSet {
                    admission: view.admission_revision(),
                    topology: view.topology_revision(),
                    pose: view.pose_revision(),
                    moved: Vec::new(),
                    tile_keys: keys.into_iter().collect(),
                    links: links.into_iter().collect(),
                },
                delta: PortalDelta {
                    link_policies: policies,
                    portals,
                },
            },
            previous.world.capture(),
            &self.world,
        );
        #[cfg(feature = "rollback")]
        if let Some(Some((before, _))) = Arc::make_mut(&mut self.history.roots).back_mut() {
            before.source = previous.history.source.clone();
        }
    }
    pub fn record_projection_change(&mut self) {
        let view = self.world.view();
        self.history.record(
            hodox::NavPublication {
                changes: NavChangeSet {
                    admission: view.admission_revision(),
                    topology: view.topology_revision(),
                    pose: view.pose_revision(),
                    moved: Vec::new(),
                    tile_keys: Vec::new(),
                    links: Vec::new(),
                },
                delta: PortalDelta::default(),
            },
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
        let base = view.base_face(key)?;
        let mut offset = 0u32;
        for (coord, _) in view.tiles().iter() {
            if *coord == key.tile_key() {
                return offset.checked_add(base.face);
            }
            let tile = &view.tile_package(*coord)?.base;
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
    #[cfg(feature = "3d")]
    pub fn publish_placements(
        &mut self,
        changes: &crate::traversal::MotionChanges<glam::DVec3>,
        placements: impl Iterator<Item = (OffMeshLinkId, hodox::OffMeshLinkDesc<V>, OffMeshLinkPolicy)>,
        moved: &std::collections::BTreeSet<OffMeshLinkId>,
    ) -> Result<(), TransactionError> {
        let mut tx = self.tx();
        let mut dirty = false;
        for (id, desc, policy) in placements {
            if moved.contains(&id) {
                tx.upsert_link(self.ids[&id], desc, policy.into());
                dirty = true;
            }
        }
        for &(id, _) in changes {
            let key = self.ids[&id];
            if !moved.contains(&id)
                && self.world.view().policy(key) != Some(OffMeshLinkPolicy::Closed.into())
            {
                tx.set_link_policy(key, OffMeshLinkPolicy::Closed.into());
                dirty = true;
            }
        }
        if dirty {
            self.commit(tx)?;
        }
        Ok(())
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
        desc: hodox::OffMeshLinkDesc<V>,
        policy: hodox::filter::OffMeshLinkPolicy,
    ) -> Result<(), NavQueryError> {
        let mut tx = self.tx();
        let key = tx
            .create_link(desc, policy)
            .map_err(|_| NavQueryError::LinkLimit)?;
        self.commit(tx)
            .map_err(|_| NavQueryError::InvalidLinkEndpoints)?;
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
        inputs: impl Iterator<Item = hodox::DynamicObstacle<V>>,
    ) -> Result<bool, TransactionError> {
        let radius = self.profile.radius();
        let mut inputs = inputs
            .map(|mut obstacle| {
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
        if inputs.peek().is_none() {
            let mut tx = self.tx();
            for i in first..self.obstacles.len() {
                tx.remove_obstacle(ObstacleId(i as u64));
            }
            let before = self.world.capture();
            let publication = self.world.commit(tx)?;
            self.history
                .record_publication(publication, before, &self.world);
            self.obstacles.truncate(first);
            return Ok(true);
        }
        let tail: Vec<_> = inputs.collect();
        let new_len = first + tail.len();
        let mut tx = self.tx();
        for (offset, obstacle) in tail.iter().enumerate() {
            let i = first + offset;
            if self.obstacles.get(i) != Some(obstacle) {
                tx.upsert_obstacle(ObstacleId(i as u64), obstacle.clone());
            }
        }
        for i in new_len..self.obstacles.len() {
            tx.remove_obstacle(ObstacleId(i as u64));
        }
        let before = self.world.capture();
        let publication = self.world.commit(tx)?;
        self.history
            .record_publication(publication, before, &self.world);
        self.obstacles.truncate(first);
        self.obstacles.extend(tail);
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
        let tick = self.history.tick;
        let before = self.world.capture();
        // Delegate the full tick budget to Hodox in a single call so deferred groups
        // never starve other dirty groups and coupled-group receipts stay intact.
        let report = self.world.step_tier1_carving_at(tick, budget, limits)?;
        if report.publications.is_empty() {
            return Ok(report);
        }
        if report.publications.len() == 1 {
            self.history
                .record_publication(report.publications[0].clone(), before, &self.world);
            return Ok(report);
        }
        #[cfg(not(feature = "rollback"))]
        {
            for publication in &report.publications {
                self.history
                    .record_publication(publication.clone(), before.clone(), &self.world);
            }
            return Ok(report);
        }
        #[cfg(feature = "rollback")]
        {
            let needs_intermediate_roots = report
                .publications
                .iter()
                .filter(|p| !p.delta.portals.is_empty())
                .count()
                > 1
                || report.publications[..report.publications.len() - 1]
                    .iter()
                    .any(|p| !p.delta.portals.is_empty());
            if !needs_intermediate_roots {
                for publication in &report.publications {
                    self.history.record_publication(
                        publication.clone(),
                        before.clone(),
                        &self.world,
                    );
                }
                return Ok(report);
            }
            // Reconstruct clean per-publication intermediate roots without staged overlays
            // by replaying each published group in schedule order on a CoW fork of `before`.
            let deferred_groups: std::collections::BTreeSet<_> =
                report.deferred.iter().map(|f| f.group).collect();
            let mut replay = NavWorld::new();
            replay.restore(&before);
            let seams_map = replay.logical_state().seams;
            let selected: BTreeMap<_, _> = replay
                .view()
                .tiles()
                .keys()
                .filter_map(|&key| Some((key, replay.view().selected_product(key)?.clone())))
                .collect();
            let mut prev = before;
            let last_idx = report.publications.len() - 1;
            for (idx, publication) in report.publications.iter().enumerate() {
                if idx == last_idx {
                    self.history
                        .record_publication(publication.clone(), prev, &self.world);
                    break;
                }
                let mut active_group = None;
                let _ = replay.step_dirty_queue(tick, budget, |input| {
                    if deferred_groups.contains(&input.group) {
                        return hodox::BuildStepResult::Deferred;
                    }
                    if let Some(group) = active_group
                        && group != input.group
                    {
                        return hodox::BuildStepResult::BudgetExhausted;
                    }
                    active_group = Some(input.group);
                    let (island, coord) = input.key;
                    let tile_seams = seams_map.iter().filter_map(|(&(seam_island, _), binding)| {
                        if seam_island != island {
                            return None;
                        }
                        let peer = if binding.tile_a == coord {
                            binding.tile_b
                        } else if binding.tile_b == coord {
                            binding.tile_a
                        } else {
                            return None;
                        };
                        Some((binding, selected.get(&(island, peer))?.as_ref()))
                    });
                    match hodox::carve_dirty_tile(input, tile_seams, limits) {
                        Ok(tile) => hodox::BuildStepResult::Ready(tile),
                        Err(_) => hodox::BuildStepResult::Deferred,
                    }
                });
                let next = replay.capture();
                self.history
                    .record_publication(publication.clone(), prev, &replay);
                prev = next;
            }
            Ok(report)
        }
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
    pub fn sample<T>(&self, mut visit: impl FnMut(&mut QueryScratch) -> Search<T>) -> Search<T> {
        Workspace::run(V::HAS_ELEVATION, |scratch, _| visit(scratch))
    }
    #[cfg(feature = "rollback")]
    pub fn recipe(&self, filter: &NavQueryFilter) -> Recipe<V> {
        Recipe {
            source: self.history.source.clone(),
            root: self.world.capture(),
            profile: self.profile,
            filter: filter.clone(),
        }
    }
    pub fn plan(
        &self,
        start: SurfaceLocation<V>,
        goal: V,
        end: Option<SurfaceLocation<V>>,
        filter: &NavQueryFilter,
        partial: bool,
    ) -> Search<(Planned<V>, bool)> {
        if !goal.xyz().is_finite() || (!partial && end.is_none()) {
            return Err(SearchOutcome::Unreachable);
        }
        let target = end
            .or_else(|| self.nearest(goal, f32::INFINITY, filter))
            .ok_or(SearchOutcome::Unknown)?;
        let view = self.world.view();
        let query = view.query();
        let f = self.filter(filter);
        let request = hodox::PathRequest {
            budget: QueryBudget(u32::MAX),
            partial,
        };
        Workspace::run(V::HAS_ELEVATION, |scratch, n| {
            let mut path = PathOutput::with_capacity(n);
            let outcome = if end.is_none() && !V::HAS_ELEVATION {
                // The convenience partial fallback has no retained goal location.
                query.find_path(start.point, target.point, f, request, scratch, &mut path)
            } else {
                query.find_path_from(start, target, f, request, scratch, &mut path)
            };
            match outcome {
                SearchOutcome::Complete | SearchOutcome::Partial => Ok((
                    Planned {
                        path,
                        #[cfg(feature = "rollback")]
                        recipe: self.recipe(filter),
                    },
                    end.is_none() || outcome == SearchOutcome::Partial,
                )),
                evidence => Err(evidence),
            }
        })
    }
    pub fn pull(
        &self,
        corridor: &hodox::PathCorridor,
        #[cfg(feature = "rollback")] recipe: &Option<Recipe<V>>,
    ) -> Option<Planned<V>> {
        let view = self.world.view();
        Workspace::run(V::HAS_ELEVATION, |scratch, n| {
            let mut path = PathOutput::with_capacity(n);
            match view.query().pull_funnel(
                corridor,
                QueryBudget(u32::MAX),
                scratch,
                &mut path.steps,
            ) {
                SearchOutcome::Complete => {
                    path.corridor = corridor.clone();
                    Ok(Planned {
                        path,
                        #[cfg(feature = "rollback")]
                        recipe: recipe.clone().ok_or(SearchOutcome::Invalidated)?,
                    })
                }
                evidence => Err(evidence),
            }
        })
        .ok()
    }
    pub fn marker(&self, key: LinkId, start: V) -> Option<(OffMeshLinkId, bool, crate::NavAreaId)> {
        let id = *self.ids.lookup().reverse.get(&key)?;
        let view = self.world.view();
        let link = view.link(key)?;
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

#[test]
fn output_starts_small_after_an_oversize_query() {
    Workspace::run(true, |_, n| {
        if n < 4096 {
            Err(SearchOutcome::ScratchTooSmall)
        } else {
            Ok(())
        }
    })
    .unwrap();
    assert_eq!(Workspace::run(true, |_, n| Ok(n)), Ok(32));
    WORKSPACES.with_borrow(|slots| assert!(slots[1].capacity < 4096));
}
