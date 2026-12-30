//! Complete ECS projections for Mode B. The room owns compression and ACK history.
use super::{ComponentPresence, NetProjectionRegistry};
use crate::{
    NetError,
    rooms::{AuthorityCutV1, AuthorityEntry, RecoveryPlan},
};
use nara_ecs::{
    Component, Entity, World,
    bevy_ecs::{
        component::ComponentId as LocalId,
        world::{EntityWorldMut, WorldId},
    },
};
use nara_scene_data::spatial::{OriginExempt, Transform};
use reelback_core::{
    CompletedTick, EntityKey, NetworkEntityId, ScopeId, ServerRoom,
    wire::{
        ComponentId, ComponentSchema, FieldKind, SchemaTable, ViewMask, validate_component_words,
    },
};
use std::{
    any::TypeId,
    collections::{BTreeMap, BTreeSet},
};

mod replica;
use replica::OriginComponents;
pub use replica::{ProjectionChanges, QuarantinedReplica, ReplicaScope};

type Edit = Box<dyn FnOnce(&mut EntityWorldMut<'_>)>;
type Encode = dyn Fn(&World, Entity, &mut [u32]) -> Result<(), NetError> + Send + Sync;
type Decode = dyn Fn(&[u32]) -> Result<Edit, NetError> + Send + Sync;
struct ComponentOps {
    encode: Box<Encode>,
    stage: Box<Decode>,
    component: fn(&World) -> Option<LocalId>,
    register: fn(&mut World) -> LocalId,
    origin: OriginComponents,
    remove: fn(&mut EntityWorldMut<'_>),
}

/// A complete projection has one fixed-width record per registered component,
/// including absent components. Partial observer updates use apply_shadow_for_view.
#[derive(Default)]
pub struct EcsProjections {
    registry: NetProjectionRegistry,
    ops: BTreeMap<ComponentId, ComponentOps>,
}
impl EcsProjections {
    pub fn table(&self) -> &SchemaTable {
        self.registry.table()
    }

    /// Field zero is the presence bit. The codecs see only the payload words.
    /// Only register data components. The host owns relationships and lifecycle.
    pub fn bind<T: Component>(
        &mut self,
        schema: ComponentSchema,
        encode: impl Fn(&T, &mut [u32]) -> Result<(), NetError> + Send + Sync + 'static,
        decode: impl Fn(&[u32]) -> Result<T, NetError> + Send + Sync + 'static,
    ) -> Result<ComponentId, NetError> {
        if schema
            .fields()
            .first()
            .is_none_or(|f| f.kind != FieldKind::Bool)
            || schema.fields().iter().any(|f| f.view_mask != ViewMask::ALL)
            || self.ops.contains_key(&schema.id())
            || self.ops.keys().any(|&id| {
                self.registry
                    .projection(id)
                    .is_some_and(|p| p.type_id == TypeId::of::<T>())
            })
            || [
                TypeId::of::<nara_ecs::ChildOf>(),
                TypeId::of::<nara_ecs::Children>(),
                TypeId::of::<QuarantinedReplica>(),
            ]
            .contains(&TypeId::of::<T>())
        {
            return Err(NetError::InvalidConfig(
                "invalid ECS projection or duplicate binding",
            ));
        }
        validate_component_words(&schema, &vec![0; schema.word_count()]).map_err(|_| {
            NetError::InvalidConfig("ECS schema cannot encode the all-zero removal sentinel")
        })?;
        let id = self.registry.register::<T>(schema, ViewMask::ALL)?;
        self.ops.insert(
            id,
            ComponentOps {
                encode: Box::new(move |world, entity, words| {
                    if let Some(value) = world.get::<T>(entity) {
                        words[0] = 1;
                        encode(value, &mut words[1..])?;
                    }
                    Ok(())
                }),
                stage: Box::new(move |payload| {
                    let value = decode(payload)?;
                    Ok(Box::new(move |entity| {
                        entity.insert(value);
                    }))
                }),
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

    fn validate<'a>(
        &self,
        id: ComponentId,
        words: &'a [u32],
    ) -> Result<ComponentPresence<'a>, NetError> {
        let schema = self
            .table()
            .get(id)
            .ok_or(NetError::Malformed("unknown ECS projection"))?;
        validate_component_words(schema, words)
            .map_err(|_| NetError::Malformed("invalid projection words"))?;
        ComponentPresence::decode(words, schema.word_count() - 1)
    }
}

fn empty_cut(tick: CompletedTick, scope: ScopeId, epoch: u32) -> AuthorityCutV1 {
    AuthorityCutV1 {
        scope,
        tick,
        required_structural_epoch: epoch,
        part_index: 0,
        expected_parts: 1,
        members: vec![],
        entries: vec![],
    }
}

/// A room can permanently reuse slots by increasing incarnation. A host using
/// fresh IDs instead can settle a structural epoch across all connections.
pub const IDENTITY_SLOTS: usize = 65_536;

/// Bind a publication to the latest settled room identity epoch. A bare tick is
/// always epoch zero and is rejected once an epoch has been retired.
#[derive(Clone, Copy, Debug)]
pub struct ProjectionTick {
    pub tick: CompletedTick,
    pub epoch: u32,
}
impl From<CompletedTick> for ProjectionTick {
    fn from(tick: CompletedTick) -> Self {
        Self { tick, epoch: 0 }
    }
}
#[derive(Default)]
struct IdentitySlots<T> {
    floor: u32,
    generations: BTreeMap<NetworkEntityId, T>,
}
impl<T> IdentitySlots<T> {
    fn check(&self, epoch: u32, members: impl Iterator<Item = EntityKey>) -> Result<(), NetError> {
        if epoch != self.floor {
            return Err(NetError::Malformed("unsettled identity epoch"));
        }
        let actual = self.generations.len()
            + members
                .filter(|k| !self.generations.contains_key(&k.network_id))
                .count();
        if actual > IDENTITY_SLOTS {
            return Err(NetError::BudgetExceeded {
                kind: "network identity slots",
                actual,
                limit: IDENTITY_SLOTS,
            });
        }
        Ok(())
    }
    fn settle(
        &mut self,
        epoch: u32,
        retained: impl Iterator<Item = EntityKey>,
    ) -> Result<(), NetError> {
        if epoch <= self.floor {
            return Err(NetError::InvalidConfig("non-advancing structural epoch"));
        }
        let keep: BTreeSet<_> = retained.map(|k| k.network_id).collect();
        self.generations.retain(|id, _| keep.contains(id));
        self.floor = epoch;
        Ok(())
    }
}

/// Publish a global entity set once per tick, before AOI filtering. Keep one
/// publisher per room. Reusing a retired ID requires a new incarnation.
#[derive(Default)]
pub struct ProjectionSource {
    last: Option<(WorldId, ProjectionTick)>,
    live: BTreeSet<EntityKey>,
    slots: IdentitySlots<u32>,
}
/// A scope's acknowledgement of a room-wide retirement proposal. The host
/// collects one from every participating connection at the same published tick.
#[derive(Clone, Copy, Debug)]
pub struct RetirementAck {
    through: Option<CompletedTick>,
    previous: u32,
    confirmed: u32,
    oldest_exit: Option<CompletedTick>,
}

/// Commit this barrier on each replica before delivering the next publication.
#[derive(Clone, Copy, Debug)]
pub struct RetirementBarrier {
    through: Option<CompletedTick>,
    previous: u32,
    epoch: u32,
}
impl RetirementBarrier {
    fn check(self, ack: RetirementAck) -> Result<(), NetError> {
        if ack.previous != self.previous
            || ack.through != self.through
            || ack.confirmed < self.epoch
        {
            return Err(NetError::Malformed("unconfirmed identity barrier"));
        }
        // A delayed AOI exit can be newer than the global despawn. Wait until
        // every replica has actually reclaimed through this publication.
        if ack.oldest_exit.is_some() {
            return Err(NetError::Malformed("rollback retains replica exits"));
        }
        Ok(())
    }
}
impl ProjectionSource {
    /// The host supplies the complete set of scope acknowledgements. A retained
    /// exit blocks settlement atomically, allowing retry after reclaim at the
    /// same structural watermark. Confirmation alone never releases identities.
    pub fn settle_epoch(
        &mut self,
        epoch: u32,
        acknowledgements: &[RetirementAck],
    ) -> Result<RetirementBarrier, NetError> {
        if acknowledgements.is_empty() {
            return Err(NetError::InvalidConfig(
                "missing retirement acknowledgements",
            ));
        }
        let barrier = RetirementBarrier {
            previous: self.slots.floor,
            epoch,
            through: self.last.map(|(_, frame)| frame.tick),
        };
        for &ack in acknowledgements {
            barrier.check(ack)?;
        }
        self.slots.settle(epoch, self.live.iter().copied())?;
        Ok(barrier)
    }

    /// Validate the global shadow atomically. Limit individual component payloads
    /// here. The room's 65,536 identity slots are reused by increasing incarnation.
    /// Plan each connection separately with RecoveryPlan before sending deltas.
    pub fn publish(
        &mut self,
        world: &World,
        projections: &EcsProjections,
        room: &mut ServerRoom,
        frame: impl Into<ProjectionTick>,
        entities: impl IntoIterator<Item = (EntityKey, Entity)>,
        max_component_bytes: usize,
    ) -> Result<(), NetError> {
        let ProjectionTick { tick, epoch } = frame.into();
        if epoch != self.slots.floor {
            return Err(NetError::Malformed("unsettled projection epoch"));
        }
        if self
            .last
            .is_some_and(|(id, t)| world.id() != id || tick <= t.tick)
            || projections.table().fingerprint() != room.schemas().fingerprint()
            || projections.ops.is_empty()
        {
            return Err(NetError::InvalidConfig(
                "stale or incompatible projection source",
            ));
        }
        crate::timeline::completed_next_before(tick)?;
        let mut entries = Vec::new();
        let mut bindings = BTreeMap::new();
        let mut handles = BTreeSet::new();
        for (key, entity) in entities {
            if !world.entities().contains_spawned(entity)
                || !handles.insert(entity)
                || bindings.insert(key.network_id, (key, entity)).is_some()
                || bindings.len() > IDENTITY_SLOTS
                || self
                    .slots
                    .generations
                    .get(&key.network_id)
                    .is_some_and(|&g| {
                        key.spawn_incarnation < g
                            || (g == key.spawn_incarnation && !self.live.contains(&key))
                    })
            {
                return Err(NetError::Malformed("invalid entity binding or incarnation"));
            }
        }
        let members: BTreeSet<_> = bindings.values().map(|&(key, _)| key).collect();
        self.slots.check(epoch, members.iter().copied())?;
        for (key, entity) in bindings.into_values() {
            for (&component, ops) in &projections.ops {
                let mut words = vec![
                    0;
                    projections
                        .table()
                        .get(component)
                        .expect("bound schema")
                        .word_count()
                ];
                (ops.encode)(world, entity, &mut words)?;
                projections.validate(component, &words)?;
                let actual = words.len() * 4;
                if actual > max_component_bytes {
                    return Err(NetError::BudgetExceeded {
                        kind: "shadow component bytes",
                        actual,
                        limit: max_component_bytes,
                    });
                }
                entries.push((key, component, words));
            }
        }
        for &old in &self.live {
            if !members.contains(&old) {
                room.despawn_entity(old);
            }
        }
        // The table, widths and values have passed the same checks as upsert.
        for (key, component, words) in entries {
            room.upsert_component(key, component, tick, &words, false)
                .map_err(|_| NetError::Malformed("shadow upsert failed"))?;
        }
        self.live = members;
        for key in &self.live {
            self.slots
                .generations
                .insert(key.network_id, key.spawn_incarnation);
        }
        self.last = Some((world.id(), ProjectionTick { tick, epoch }));
        Ok(())
    }

    /// Use the peer's current connection-local spawn generations for recovery.
    /// ECS cuts carry the publication epoch as their minimum required structural
    /// epoch. A scope may confirm further ahead without changing room identity.
    pub fn cut(
        &self,
        room: &ServerRoom,
        scope: ScopeId,
        epoch: u32,
        visible: impl IntoIterator<Item = (EntityKey, u64)>,
    ) -> Result<AuthorityCutV1, NetError> {
        let mut parts = self.plan(room, scope, epoch, visible, |count| {
            RecoveryPlan::single(room.schemas(), count, usize::MAX)
        })?;
        Ok(parts.pop().expect("single shard"))
    }
    pub fn recovery(
        &self,
        room: &ServerRoom,
        scope: ScopeId,
        epoch: u32,
        visible: impl IntoIterator<Item = (EntityKey, u64)>,
        limits: reelback_core::PayloadLimits,
    ) -> Result<Vec<AuthorityCutV1>, NetError> {
        self.plan(room, scope, epoch, visible, |count| {
            RecoveryPlan::for_peer(room.schemas(), count, limits)
        })
    }
    fn plan(
        &self,
        room: &ServerRoom,
        scope: ScopeId,
        epoch: u32,
        visible: impl IntoIterator<Item = (EntityKey, u64)>,
        layout: impl FnOnce(usize) -> Result<RecoveryPlan, NetError>,
    ) -> Result<Vec<AuthorityCutV1>, NetError> {
        let (_, published) = self
            .last
            .ok_or(NetError::InvalidConfig("no published projection"))?;
        if epoch != published.epoch || epoch != self.slots.floor {
            return Err(NetError::Malformed("unsettled identity epoch"));
        }
        let tick = published.tick;
        let mut cut = empty_cut(tick, scope, published.epoch);
        let mut sorted = BTreeMap::new();
        for (key, spawn_gen) in visible {
            if spawn_gen == 0
                || !self.live.contains(&key)
                || sorted.insert(key, spawn_gen).is_some()
            {
                return Err(NetError::Malformed("unknown or duplicate visible entity"));
            }
        }
        let plan = layout(sorted.len())?;
        for (entity, spawn_gen) in sorted {
            cut.members.push(entity);
            for schema in room.schemas().schemas() {
                let component = schema.id();
                let (revision, latest, ..) = room
                    .shadow()
                    .metadata(entity, component)
                    .ok_or(NetError::Malformed("missing shadow"))?;
                if latest != tick {
                    return Err(NetError::Malformed("stale shadow"));
                }
                let words = room
                    .shadow()
                    .latest_words(entity, component)
                    .ok_or(NetError::Malformed("missing shadow"))?
                    .to_vec();
                cut.entries.push(AuthorityEntry {
                    entity,
                    spawn_gen,
                    component,
                    revision,
                    view: ViewMask::ALL,
                    words,
                });
            }
        }
        cut.entries.sort_by_key(|e| (e.entity, e.component));
        plan.split(cut)
    }
}
