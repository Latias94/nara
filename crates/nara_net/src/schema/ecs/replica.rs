//! Stage every fallible edit, including spatial promotion, before ECS publication.
use super::*;
use crate::rooms::VerifiedCut;
use nara_core::Affine3A;
use nara_ecs::{ChildOf, Children};
use nara_scene_data::spatial::{
    RenderOrder2d, SpatialAffineOverride, hierarchy_into, is_origin_exempt,
};
use reelback_core::{QuarantineTable, ScopeEpochTracker};
use std::{collections::HashSet, sync::Arc};

#[derive(Component)]
pub struct QuarantinedReplica;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ProjectionChanges {
    pub spawned: Vec<EntityKey>,
    pub updated: Vec<EntityKey>,
    pub despawned: Vec<EntityKey>,
}

#[derive(Default)]
struct Row {
    components: BTreeMap<ComponentId, Vec<u32>>,
    revisions: BTreeMap<ComponentId, u64>,
    spawn_gen: u64,
}
type Rows = BTreeMap<EntityKey, Row>;

/// A single peer and scope's current materialized view. Never a rollback history.
/// With a retained window, hosts must filter QuarantinedReplica from gameplay,
/// collision and extraction and reclaim only after all external references expire.
pub struct ReplicaScope {
    registry: Arc<EcsProjections>,
    scope: ScopeId,
    retain_exits: bool,
    world: Option<WorldId>,
    tick: Option<CompletedTick>,

    current: Rows,
    handles: BTreeMap<EntityKey, Entity>,
    keys: BTreeMap<Entity, EntityKey>,
    slots: IdentitySlots<(u32, u64)>,
    quarantine: QuarantineTable,
    promoted: BTreeMap<Entity, BTreeSet<ComponentId>>,
}
impl ReplicaScope {
    pub fn new(registry: Arc<EcsProjections>, scope: ScopeId, retain_exits: bool) -> Self {
        Self {
            registry,
            scope,
            retain_exits,
            world: None,
            tick: None,

            current: BTreeMap::new(),
            handles: BTreeMap::new(),
            keys: BTreeMap::new(),
            slots: Default::default(),
            quarantine: QuarantineTable::new(),
            promoted: BTreeMap::new(),
        }
    }
    pub fn tick(&self) -> Option<CompletedTick> {
        self.tick
    }
    pub fn entity(&self, key: EntityKey) -> Option<Entity> {
        self.current.get(&key)?;
        self.handles.get(&key).copied()
    }
    pub fn iter(&self) -> impl ExactSizeIterator<Item = (EntityKey, Entity)> + '_ {
        self.current.keys().map(|&k| (k, self.handle(k)))
    }
    pub fn key(&self, entity: Entity) -> Option<EntityKey> {
        self.keys
            .get(&entity)
            .copied()
            .filter(|k| self.current.contains_key(k))
    }
    fn handle(&self, key: EntityKey) -> Entity {
        *self.handles.get(&key).expect("bound replica")
    }

    /// Only complete, structurally confirmed cuts may change the world. A failed
    /// application leaves the previous view intact and permits same-tick retry.
    pub fn apply(
        &mut self,
        world: &mut World,
        parts: &[AuthorityCutV1],
        epochs: &ScopeEpochTracker,
    ) -> Result<ProjectionChanges, NetError> {
        self.apply_verified(world, VerifiedCut::verify(parts, epochs)?)
    }
    pub fn apply_verified(
        &mut self,
        world: &mut World,
        verified: VerifiedCut<'_>,
    ) -> Result<ProjectionChanges, NetError> {
        let complete = verified.parts();
        let first = &complete[0];
        if first.scope != self.scope || self.tick.is_some_and(|t| t >= first.tick) {
            return Err(NetError::Malformed("stale or incomplete cut"));
        }
        self.slots.check(
            first.required_structural_epoch,
            first.members.iter().copied(),
        )?;
        let mut rows = Rows::new();
        for &key in &first.members {
            rows.insert(key, Row::default());
        }
        for e in complete.iter().flat_map(|p| &p.entries) {
            let presence = self.registry.validate(e.component, &e.words)?;
            let key = e.entity;
            let identity = (key.spawn_incarnation, e.spawn_gen);
            if e.view != ViewMask::ALL
                || e.revision == 0
                || self
                    .slots
                    .generations
                    .get(&key.network_id)
                    .is_some_and(|&last| {
                        identity < last || identity == last && !self.current.contains_key(&key)
                    })
            {
                return Err(NetError::Malformed(
                    "partial view or stale replica generation",
                ));
            }
            let row = rows
                .get_mut(&key)
                .ok_or(NetError::Malformed("unexpected member"))?;
            row.spawn_gen = e.spawn_gen;
            row.revisions.insert(e.component, e.revision);
            if let ComponentPresence::Present(payload) = presence {
                row.components.insert(e.component, payload.to_vec());
            }
            if let Some(prev) = self
                .current
                .get(&key)
                .filter(|r| r.spawn_gen == e.spawn_gen)
            {
                let rev = prev.revisions[&e.component];
                if rev > e.revision
                    || (rev == e.revision
                        && prev.components.get(&e.component) != row.components.get(&e.component))
                {
                    return Err(NetError::Malformed(
                        "stale or conflicting component revision",
                    ));
                }
            }
        }
        if rows
            .values()
            .any(|r| r.revisions.len() != self.registry.ops.len())
        {
            return Err(NetError::Malformed("incomplete projection"));
        }
        let mut changes = ProjectionChanges::default();
        for (&key, row) in &rows {
            match self.current.get(&key) {
                None => changes.spawned.push(key),
                Some(old) if old.components != row.components || old.spawn_gen != row.spawn_gen => {
                    changes.updated.push(key)
                }
                _ => {}
            }
        }
        changes.despawned.extend(
            self.current
                .keys()
                .filter(|k| !rows.contains_key(*k))
                .copied(),
        );
        let retire = if self.retain_exits {
            vec![]
        } else {
            changes.despawned.clone()
        };
        let edits = self.stage(world, &rows, &retire)?;
        if self.retain_exits {
            for &k in &changes.despawned {
                self.quarantine.quarantine_on_exit(k, first.tick);
                world.entity_mut(self.handle(k)).insert(QuarantinedReplica);
            }
        }
        self.commit(world, &rows, edits);
        for (&k, row) in &rows {
            self.slots
                .generations
                .insert(k.network_id, (k.spawn_incarnation, row.spawn_gen));
        }
        self.tick = Some(first.tick);
        self.world = Some(world.id());

        self.current = rows;
        Ok(changes)
    }

    /// The scope confirmation watermark may advance independently of the room.
    pub fn retirement_ack(&self, epochs: &ScopeEpochTracker) -> RetirementAck {
        RetirementAck {
            through: self.tick,
            previous: self.slots.floor,
            confirmed: epochs.epoch(self.scope),
            oldest_exit: self
                .quarantine
                .iter()
                .map(|(_, entry)| entry.exit_tick)
                .min(),
        }
    }
    pub fn settle_epoch(
        &mut self,
        barrier: RetirementBarrier,
        epochs: &ScopeEpochTracker,
    ) -> Result<(), NetError> {
        barrier.check(self.retirement_ack(epochs))?;
        self.slots
            .settle(barrier.epoch, self.current.keys().copied())
    }
    /// Use the minimum of committed and the oldest still referenced tick.
    pub fn reclaim(
        &mut self,
        world: &mut World,
        safe_before: CompletedTick,
    ) -> Result<Vec<EntityKey>, NetError> {
        let mut pending = self.quarantine.clone();
        let retire = pending.reclaim_committed(safe_before);
        let edits = self.stage(world, &self.current, &retire)?;
        self.commit_retirements(world, edits.detach, &retire);
        self.quarantine = pending;
        Ok(retire)
    }

    fn commit_retirements(
        &mut self,
        world: &mut World,
        detach: Vec<Promotion>,
        retire: &[EntityKey],
    ) {
        for promotion in detach {
            if !promotion.retained.is_empty() {
                self.promoted
                    .entry(promotion.entity)
                    .or_default()
                    .extend(promotion.retained);
            }
            let mut child = world.entity_mut(promotion.entity);
            if let Some(transform) = promotion.transform {
                child.insert(transform).remove::<SpatialAffineOverride>();
            }
            if let Some(order) = promotion.render_order {
                child.insert(order);
            }
            if promotion.exempt {
                child.insert(OriginExempt);
            }
            child.remove::<ChildOf>();
        }
        for key in retire {
            let entity = self.handles.remove(key).expect("validated replica");
            self.keys.remove(&entity);
            self.promoted.remove(&entity);
            if world.entities().contains_spawned(entity) {
                world.despawn(entity);
            }
        }
    }

    fn commit(&mut self, world: &mut World, rows: &Rows, edits: StagedEdits) {
        self.commit_retirements(world, edits.detach, &edits.retire);
        for (key, writes) in edits.apply {
            let id = if let Some(&id) = self.handles.get(&key) {
                id
            } else {
                let id = world.spawn_empty().id();
                self.handles.insert(key, id);
                assert!(
                    self.keys.insert(id, key).is_none(),
                    "freshly allocated replica"
                );
                id
            };
            if let Some(retained) = self.promoted.get_mut(&id) {
                retained.retain(|c| !rows[&key].components.contains_key(c));
            }
            let mut entity = world.entity_mut(id);
            if self.quarantine.cancel_on_reentry(key) {
                entity.remove::<QuarantinedReplica>();
            }
            for write in writes {
                write(&mut entity);
            }
        }
        // A required component may have been inserted implicitly during a write.
        for key in edits.prune {
            let mut entity = world.entity_mut(self.handle(key));
            let retained = self.promoted.get(&entity.id());
            for (component, ops) in &self.registry.ops {
                if !rows[&key].components.contains_key(component)
                    && !retained.is_some_and(|ids| ids.contains(component))
                {
                    (ops.remove)(&mut entity);
                }
            }
        }
    }

    fn stage(
        &self,
        world: &World,
        rows: &Rows,
        retire: &[EntityKey],
    ) -> Result<StagedEdits, NetError> {
        if self.world.is_some_and(|id| world.id() != id)
            || self
                .current
                .keys()
                .copied()
                .chain(self.quarantine.iter().map(|(k, _)| k))
                .any(|key| !world.entities().contains_spawned(self.handle(key)))
        {
            return Err(NetError::InvalidConfig("missing replica or wrong world"));
        }
        let mut edits = StagedEdits {
            retire: retire.to_vec(),
            ..Default::default()
        };
        let retired: HashSet<_> = retire.iter().map(|k| self.handle(*k)).collect();
        for k in retire {
            if let Some(children) = world.get::<Children>(self.handle(*k)) {
                for &child in children.iter() {
                    if !retired.contains(&child) {
                        let mut promotion = stage_promotion(world, child)?;
                        if let Some(key) = self.keys.get(&child).copied() {
                            promotion.retain_local_components(
                                world,
                                &self.registry,
                                rows.get(&key),
                            );
                        }
                        edits.detach.push(promotion);
                    }
                }
            }
        }
        edits
            .detach
            .sort_unstable_by_key(|promotion| promotion.entity);
        let mut projected_domains = BTreeMap::new();
        for promotion in &edits.detach {
            let entity = promotion.entity;
            let mut origin = OriginComponents::read(world, entity);
            origin.transform |= promotion.transform.is_some();
            origin.exempt |= promotion.exempt;
            projected_domains.insert(entity, origin);
        }
        let mut registration_world = None;
        for (&id, after) in rows {
            let before = self
                .current
                .get(&id)
                .filter(|v| v.spawn_gen == after.spawn_gen);
            let entity = self.handles.get(&id).copied();
            let mut origin = entity
                .map(|entity| {
                    projected_domains
                        .get(&entity)
                        .copied()
                        .unwrap_or_else(|| OriginComponents::read(world, entity))
                })
                .unwrap_or_default();
            let original = origin;
            let promotion = entity.and_then(|entity| {
                edits
                    .detach
                    .binary_search_by_key(&entity, |promotion| promotion.entity)
                    .ok()
                    .map(|index| &edits.detach[index])
            });
            let retained = entity.and_then(|entity| self.promoted.get(&entity));
            let retains = |component| {
                retained.is_some_and(|ids| ids.contains(&component))
                    || promotion.is_some_and(|promotion| promotion.retained.contains(&component))
            };
            if before.is_none_or(|r| r.components != after.components) {
                let mut writes = Vec::new();
                for (&component, bytes) in after.components.iter() {
                    if before.and_then(|row| row.components.get(&component)) == Some(bytes) {
                        continue;
                    }
                    let ops = &self.registry.ops[&component];
                    writes.push((ops.stage)(bytes)?);
                    if entity.is_some() {
                        origin.insert(ops.inserted_origin(world, &mut registration_world));
                    }
                }
                for (&component, ops) in &self.registry.ops {
                    if !after.components.contains_key(&component) && !retains(component) {
                        origin.remove(ops.origin);
                    }
                }
                edits.prune.push(id);
                edits.apply.push((id, writes));
            } else {
                // Required components can be reinserted locally even on an empty
                // delta. Only those implicit dependencies belong to that repair.
                let entity = entity.expect("existing replica row");
                let mut repairs = Vec::new();
                for component in after.components.keys() {
                    let ops = &self.registry.ops[component];
                    let Some(info) =
                        (ops.component)(world).and_then(|id| world.components().get_info(id))
                    else {
                        continue;
                    };
                    for required in info.required_components().iter_ids() {
                        if world.entity(entity).contains_id(required)
                            && let Some((_, ops)) = self.registry.ops.iter().find(|(key, ops)| {
                                !after.components.contains_key(*key)
                                    && !retains(**key)
                                    && (ops.component)(world) == Some(required)
                            })
                        {
                            repairs.push(Box::new(ops.remove) as Edit);
                            origin.remove(ops.origin);
                        }
                    }
                }
                if !repairs.is_empty() {
                    edits.apply.push((id, repairs));
                }
            }
            if let Some(entity) = entity
                && (origin != original || promotion.is_some())
            {
                projected_domains.insert(entity, origin);
            }
        }
        validate_staged_domains(world, &retired, &edits.detach, &projected_domains)?;
        Ok(edits)
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct OriginComponents {
    pub(super) transform: bool,
    pub(super) exempt: bool,
}

impl OriginComponents {
    fn read(world: &World, entity: Entity) -> Self {
        Self {
            transform: world.get::<Transform>(entity).is_some(),
            exempt: world.get::<OriginExempt>(entity).is_some(),
        }
    }

    fn insert(&mut self, inserted: Self) {
        self.transform |= inserted.transform;
        self.exempt |= inserted.exempt;
    }

    fn remove(&mut self, removed: Self) {
        self.transform &= !removed.transform;
        self.exempt &= !removed.exempt;
    }
}

impl ComponentOps {
    fn inserted_origin(
        &self,
        world: &World,
        registration_world: &mut Option<World>,
    ) -> OriginComponents {
        let (world, id) = if let Some(id) = (self.component)(world) {
            (world, id)
        } else {
            let scratch = registration_world.get_or_insert_with(World::new);
            let id = (self.register)(scratch);
            (&*scratch, id)
        };
        let required = world
            .components()
            .get_info(id)
            .unwrap()
            .required_components();
        OriginComponents {
            transform: self.origin.transform
                || world
                    .component_id::<Transform>()
                    .is_some_and(|id| required.iter_ids().any(|required| required == id)),
            exempt: self.origin.exempt
                || world
                    .component_id::<OriginExempt>()
                    .is_some_and(|id| required.iter_ids().any(|required| required == id)),
        }
    }
}

fn validate_staged_domains(
    world: &World,
    retired: &HashSet<Entity>,
    detach: &[Promotion],
    domains: &BTreeMap<Entity, OriginComponents>,
) -> Result<(), NetError> {
    let origin = |entity| {
        domains
            .get(&entity)
            .copied()
            .unwrap_or_else(|| OriginComponents::read(world, entity))
    };
    let parent = |entity| {
        if detach
            .binary_search_by_key(&entity, |promotion| promotion.entity)
            .is_ok()
        {
            None
        } else {
            world.get::<ChildOf>(entity).map(ChildOf::parent)
        }
    };
    let mut branches: Vec<_> = domains.keys().copied().collect();
    let mut visited = HashSet::new();
    let mut ancestry = HashSet::new();
    while let Some(entity) = branches.pop() {
        if retired.contains(&entity) || !visited.insert(entity) {
            continue;
        }
        if origin(entity).exempt {
            ancestry.clear();
            let mut movable = false;
            let mut cursor = parent(entity);
            while let Some(ancestor) = cursor {
                if !ancestry.insert(ancestor) {
                    return Err(NetError::ReplicaPromotion {
                        entity,
                        reason: "invalid staged hierarchy",
                    });
                }
                let ancestor_domain = origin(ancestor);
                if ancestor_domain.exempt {
                    movable = false;
                } else {
                    movable |= ancestor_domain.transform;
                }
                cursor = parent(ancestor);
            }
            if movable {
                return Err(NetError::ReplicaPromotion {
                    entity,
                    reason: "invalid staged origin domain",
                });
            }
        }
        if let Some(children) = world.get::<Children>(entity) {
            branches.extend(children.iter().copied());
        }
    }
    Ok(())
}

struct Promotion {
    entity: Entity,
    transform: Option<Transform>,
    render_order: Option<RenderOrder2d>,
    exempt: bool,
    retained: Vec<ComponentId>,
}

impl Promotion {
    fn retain_local_components(
        &mut self,
        world: &World,
        registry: &EcsProjections,
        row: Option<&Row>,
    ) {
        let components = [
            self.transform
                .and_then(|_| world.component_id::<Transform>()),
            self.render_order
                .and_then(|_| world.component_id::<RenderOrder2d>()),
            self.exempt
                .then(|| world.component_id::<OriginExempt>())
                .flatten(),
        ];
        self.retained
            .extend(registry.ops.iter().filter_map(|(&id, ops)| {
                let component = (ops.component)(world)?;
                (!row.is_some_and(|r| r.components.contains_key(&id))
                    && components.contains(&Some(component)))
                .then_some(id)
            }));
    }
}

fn stage_promotion(world: &World, entity: Entity) -> Result<Promotion, NetError> {
    let error = |reason| NetError::ReplicaPromotion { entity, reason };
    let mut path = Vec::new();
    if !hierarchy_into(world, entity, &mut path) {
        return Err(error("invalid hierarchy"));
    }
    let mut affine = Affine3A::IDENTITY.as_daffine3();
    let mut sub_order = 0.0;
    for &ancestor in path.iter().rev() {
        if let Some(local) = world.get::<Transform>(ancestor) {
            if !local.translation.is_finite()
                || !local.rotation.is_finite()
                || !local.scale.is_finite()
            {
                return Err(error("non-finite local transform"));
            }
            affine *= world
                .get::<SpatialAffineOverride>(ancestor)
                .map_or_else(|| local.affine().as_daffine3(), |exact| exact.0);
        }
        if let Some(order) = world.get::<RenderOrder2d>(ancestor) {
            if !order.sub_order.is_finite()
                || order.y_sort_offset.is_some_and(|value| !value.is_finite())
            {
                return Err(error("non-finite render order"));
            }
            sub_order += order.sub_order;
        }
    }
    let local = Transform::try_from_affine(affine.as_affine3a())
        .ok_or_else(|| error("world pose is not representable as TRS"))?;
    let recomposed = local.affine().as_daffine3();
    let basis_matches = affine
        .matrix3
        .to_cols_array()
        .into_iter()
        .zip(recomposed.matrix3.to_cols_array())
        .all(|(expected, actual)| {
            expected.is_finite()
                && actual.is_finite()
                && (expected - actual).abs() <= 1e-5 * expected.abs().max(actual.abs()).max(1.0)
        });
    if !basis_matches || !affine.translation.abs_diff_eq(recomposed.translation, 1e-3) {
        return Err(error("root-local TRS loses world pose precision"));
    }
    if !sub_order.is_finite() {
        return Err(error("non-finite accumulated render order"));
    }
    let mut render_order = world.get::<RenderOrder2d>(entity).copied();
    if render_order.is_some() || sub_order != 0.0 {
        render_order.get_or_insert_default().sub_order = sub_order;
    }
    let transform =
        (world.get::<Transform>(entity).is_some() || local != Transform::IDENTITY).then_some(local);
    Ok(Promotion {
        entity,
        transform,
        render_order,
        exempt: is_origin_exempt(world, entity),
        retained: Vec::new(),
    })
}

#[derive(Default)]
struct StagedEdits {
    detach: Vec<Promotion>,
    retire: Vec<EntityKey>,
    prune: Vec<EntityKey>,
    apply: Vec<(EntityKey, Vec<Edit>)>,
}
#[cfg(test)]
mod retirement_tests {
    use super::*;
    use reelback_core::ScopeEpochTracker;
    use std::sync::Arc;

    #[test]
    fn full_identity_tables_recover_together_after_reclaim() {
        let mut source = ProjectionSource::default();
        let registry = Arc::new(EcsProjections::default());
        let mut eager = ReplicaScope::new(registry.clone(), ScopeId::DEFAULT, false);
        let mut retained = ReplicaScope::new(registry, ScopeId::DEFAULT, true);
        let mut epochs = ScopeEpochTracker::new();
        let epoch = epochs.bump(ScopeId::DEFAULT);
        let key = |i| EntityKey::try_from_raw(i, 1).unwrap();
        for i in 1..=IDENTITY_SLOTS as u64 {
            let id = key(i).network_id;
            source.slots.generations.insert(id, 1);
            eager.slots.generations.insert(id, (1, 1));
            retained.slots.generations.insert(id, (1, 1));
        }
        let next = key(IDENTITY_SLOTS as u64 + 1);
        retained
            .quarantine
            .quarantine_on_exit(key(1), CompletedTick(2));
        let ack = eager.retirement_ack(&epochs);
        assert!(
            source
                .settle_epoch(epoch, &[ack, retained.retirement_ack(&epochs)])
                .is_err()
        );
        assert!(source.slots.check(0, [next].into_iter()).is_err());
        for replica in [&eager, &retained] {
            assert!(replica.slots.check(0, [next].into_iter()).is_err());
        }
        assert_eq!(
            retained.quarantine.reclaim_committed(CompletedTick(3)),
            [key(1)]
        );
        let barrier = source
            .settle_epoch(epoch, &[ack, retained.retirement_ack(&epochs)])
            .unwrap();
        source.slots.check(epoch, [next].into_iter()).unwrap();
        for replica in [&mut eager, &mut retained] {
            replica.settle_epoch(barrier, &epochs).unwrap();
            replica.slots.check(epoch, [next].into_iter()).unwrap();
        }
    }
}
