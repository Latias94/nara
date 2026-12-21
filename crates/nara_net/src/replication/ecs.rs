use std::{
    any::TypeId,
    collections::{BTreeMap, BTreeSet, HashSet},
    num::NonZeroUsize,
    sync::Arc,
};

use nara_core::Affine3A;
use nara_ecs::{
    ChildOf, Children, Component, Entity, World,
    bevy_ecs::{
        component::ComponentId,
        world::{EntityWorldMut, WorldId},
    },
};
use nara_reflect::Schema;
use nara_scene_data::spatial::{
    OriginExempt, RenderOrder2d, SpatialAffineOverride, Transform, hierarchy_into, is_origin_exempt,
};

use crate::{
    NetComponentId, NetDecodeLimits, NetEntityId, NetError, NetGeneration, NetHandshake, NetPacket,
    NetSessionId, NetTick, codec::decode_packet,
};

use super::{
    ClientReplicator, NetEntityKey, ReplicationApplyOutcome, ReplicationRegistry,
    client::PreparedReplica, snapshot::Replica,
};

// A validated, decoded value is moved into ECS during commit.
type Edit = Box<dyn FnOnce(&mut EntityWorldMut<'_>)>;

pub(super) struct ComponentOps {
    pub(super) encode: super::ecs_server::Encode,
    stage: fn(&[u8]) -> Result<Edit, NetError>,
    component: fn(&World) -> Option<ComponentId>,
    register: fn(&mut World) -> ComponentId,
    origin: OriginComponents,
    remove: fn(&mut EntityWorldMut<'_>),
}

impl ReplicationRegistry {
    pub fn register_ecs<T: Schema + Component>(
        &mut self,
    ) -> Result<crate::NetComponentId, NetError> {
        let id = self.register::<T>()?;
        self.set_ecs(
            id,
            ComponentOps {
                encode: super::ecs_server::encode::<T>,
                stage: |bytes| {
                    let value = T::decode_postcard(bytes)?;
                    Ok(Box::new(move |entity| {
                        entity.insert(value);
                    }))
                },
                component: World::component_id::<T>,
                register: World::register_component::<T>,
                origin: OriginComponents {
                    transform: TypeId::of::<T>() == TypeId::of::<Transform>(),
                    exempt: TypeId::of::<T>() == TypeId::of::<OriginExempt>(),
                },
                remove: |entity| {
                    if entity.contains::<T>() {
                        entity.remove::<T>();
                    }
                },
            },
        );
        Ok(id)
    }
}

#[derive(Default)]
pub struct NetEntityMap {
    incoming: BTreeMap<NetEntityId, (Entity, NetGeneration)>,
    outgoing: BTreeMap<Entity, NetEntityKey>,
}

impl NetEntityMap {
    pub fn get(&self, id: NetEntityId) -> Option<(Entity, NetGeneration)> {
        self.incoming.get(&id).copied()
    }

    pub fn key(&self, entity: Entity) -> Option<NetEntityKey> {
        self.outgoing.get(&entity).copied()
    }

    /// Iterates live replica mappings in ascending network ID order.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = (NetEntityKey, Entity)> + '_ {
        self.incoming
            .iter()
            .map(|(&id, &(entity, generation))| (NetEntityKey { id, generation }, entity))
    }

    pub fn len(&self) -> usize {
        self.incoming.len()
    }

    pub fn is_empty(&self) -> bool {
        self.incoming.is_empty()
    }

    fn insert(&mut self, key: NetEntityKey, entity: Entity) {
        self.incoming.insert(key.id, (entity, key.generation));
        self.outgoing.insert(entity, key);
    }

    fn remove(&mut self, id: NetEntityId) -> Entity {
        let (entity, _) = self
            .incoming
            .remove(&id)
            .expect("prepared entity retirement");
        self.outgoing.remove(&entity);
        entity
    }
}

/// Applies typed replicas at an exclusive ECS boundary. The client owns replica entities and
/// whitelisted components. Application hooks on those components must honor that ownership.
pub struct EcsClientReplicator {
    client: ClientReplicator,
    entities: NetEntityMap,
    promoted_components: BTreeMap<Entity, BTreeSet<NetComponentId>>,
    world: Option<WorldId>,
}

impl EcsClientReplicator {
    pub fn new(
        session: NetSessionId,
        registry: Arc<ReplicationRegistry>,
        limits: NetDecodeLimits,
        history_size: NonZeroUsize,
    ) -> Self {
        Self {
            client: ClientReplicator::new(session, registry, limits, history_size),
            entities: NetEntityMap::default(),
            promoted_components: BTreeMap::new(),
            world: None,
        }
    }

    pub const fn handshake(&self) -> NetHandshake {
        self.client.handshake()
    }

    pub fn accept_handshake(&mut self, peer: &NetHandshake) -> Result<(), NetError> {
        self.client.accept_handshake(peer)
    }

    pub const fn entities(&self) -> &NetEntityMap {
        &self.entities
    }

    pub fn server_tick(&self) -> Option<NetTick> {
        self.client.server_tick()
    }

    pub fn receive(
        &mut self,
        world: &mut World,
        bytes: &[u8],
    ) -> Result<ReplicationApplyOutcome, NetError> {
        let packet = decode_packet(bytes, &self.client.limits)?;
        self.apply(world, &packet)
    }

    pub fn apply(
        &mut self,
        world: &mut World,
        packet: &NetPacket,
    ) -> Result<ReplicationApplyOutcome, NetError> {
        let prepared = self.client.prepare(packet)?;
        let edits = self.stage(world, &prepared)?;
        for promotion in edits.detach {
            if !promotion.retained.is_empty() {
                self.promoted_components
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
        for id in edits.retire {
            let entity = self.entities.remove(id);
            self.promoted_components.remove(&entity);
            if world.entities().contains_spawned(entity) {
                world.despawn(entity);
            }
        }
        for (key, edits) in edits.apply {
            let mut entity = if let Some((entity, _)) = self.entities.get(key.id) {
                world.entity_mut(entity)
            } else {
                let entity = world.spawn_empty();
                self.entities.insert(key, entity.id());
                entity
            };
            let id = entity.id();
            if let Some(retained) = self.promoted_components.get_mut(&id) {
                let row = &prepared.state[&key.id];
                retained.retain(|component| !row.components.contains_key(component));
                if retained.is_empty() {
                    self.promoted_components.remove(&id);
                }
            }
            for edit in edits {
                edit(&mut entity);
            }
        }
        // Required components can be inserted by writes even when they were never in the
        // previous replica. Prune against the actual world after all writes have run.
        for id in edits.prune {
            let row = &prepared.state[&id];
            let (entity, _) = self.entities.get(id).expect("applied replica entity");
            let mut entity = world.entity_mut(entity);
            let retained = self.promoted_components.get(&entity.id());
            for (component, ops) in self.client.registry.ecs_entries() {
                if !row.components.contains_key(&component)
                    && !retained.is_some_and(|ids| ids.contains(&component))
                {
                    (ops.remove)(&mut entity);
                }
            }
        }
        self.world = Some(world.id());
        Ok(self.client.commit(prepared))
    }

    fn stage(&self, world: &World, prepared: &PreparedReplica) -> Result<StagedEdits, NetError> {
        if self.world.is_some_and(|id| id != world.id()) {
            return Err(NetError::InvalidConfig(
                "replication client is bound to a different ECS world",
            ));
        }
        let mut edits = StagedEdits::default();
        for (&id, &(entity, generation)) in &self.entities.incoming {
            if !world.entities().contains_spawned(entity) {
                return Err(NetError::InvalidEntity { id });
            }
            if !prepared
                .state
                .get(&id)
                .is_some_and(|row| row.generation == generation)
            {
                edits.retire.push(id);
            }
        }
        let retired: HashSet<_> = edits
            .retire
            .iter()
            .map(|&id| self.entities.get(id).expect("staged retirement").0)
            .collect();
        for &id in &edits.retire {
            let parent = self.entities.get(id).expect("staged retirement").0;
            if let Some(children) = world.get::<Children>(parent) {
                for &child in children.iter() {
                    if !retired.contains(&child) {
                        let mut promotion = stage_promotion(world, child)?;
                        if let Some(key) = self.entities.key(child) {
                            promotion.retain_local_components(
                                world,
                                &self.client.registry,
                                &prepared.state[&key.id],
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
        for (&id, after) in &prepared.state {
            let before = self
                .client
                .current()
                .and_then(|state| state.get(&id))
                .filter(|row| row.generation == after.generation);
            let entity = before
                .and_then(|_| self.entities.get(id))
                .map(|(entity, _)| entity);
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
            let retained = entity.and_then(|entity| self.promoted_components.get(&entity));
            let retains = |component| {
                retained.is_some_and(|ids| ids.contains(&component))
                    || promotion.is_some_and(|promotion| promotion.retained.contains(&component))
            };
            if before != Some(after) {
                let mut writes = Vec::new();
                for (&component, bytes) in after.components.iter() {
                    if before.and_then(|row| row.components.get(&component)) == Some(bytes) {
                        continue;
                    }
                    let ops = self
                        .client
                        .registry
                        .entry(component)?
                        .ecs
                        .as_ref()
                        .ok_or(NetError::UnknownComponent(component))?;
                    writes.push((ops.stage)(bytes)?);
                    if entity.is_some() {
                        origin.insert(ops.inserted_origin(world, &mut registration_world));
                    }
                }
                for (component, ops) in self.client.registry.ecs_entries() {
                    if !after.components.contains_key(&component) && !retains(component) {
                        origin.remove(ops.origin);
                    }
                }
                edits.prune.push(id);
                edits.apply.push((after.key(id), writes));
            } else {
                // Required components can be reinserted locally even on an empty
                // delta. Only those implicit dependencies belong to that repair.
                let entity = entity.expect("existing replica row");
                let mut repairs = Vec::new();
                for component in after.components.keys() {
                    let Some(ops) = &self.client.registry.entry(*component)?.ecs else {
                        continue;
                    };
                    let Some(info) =
                        (ops.component)(world).and_then(|id| world.components().get_info(id))
                    else {
                        continue;
                    };
                    for required in info.required_components().iter_ids() {
                        if world.entity(entity).contains_id(required)
                            && let Some((_, ops)) =
                                self.client.registry.ecs_entries().find(|(key, ops)| {
                                    !after.components.contains_key(key)
                                        && !retains(*key)
                                        && (ops.component)(world) == Some(required)
                                })
                        {
                            repairs.push(Box::new(ops.remove) as Edit);
                            origin.remove(ops.origin);
                        }
                    }
                }
                if !repairs.is_empty() {
                    edits.apply.push((after.key(id), repairs));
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
struct OriginComponents {
    transform: bool,
    exempt: bool,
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
    retained: Vec<NetComponentId>,
}

impl Promotion {
    fn retain_local_components(
        &mut self,
        world: &World,
        registry: &ReplicationRegistry,
        row: &Replica,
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
            .extend(registry.ecs_entries().filter_map(|(id, ops)| {
                let component = (ops.component)(world)?;
                (!row.components.contains_key(&id) && components.contains(&Some(component)))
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
    retire: Vec<NetEntityId>,
    prune: Vec<NetEntityId>,
    apply: Vec<(NetEntityKey, Vec<Edit>)>,
}
