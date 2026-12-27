//! Complete ECS projections for Mode B. The room owns compression and ACK history.
use super::{ComponentPresence, NetProjectionRegistry};
use crate::{
    NetError,
    rooms::{AuthorityCutV1, AuthorityEntry},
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

/// Publish a global entity set once per tick, before AOI filtering. Keep one
/// publisher per room. Reusing a retired ID requires a new incarnation.
#[derive(Default)]
pub struct ProjectionSource {
    last: Option<(WorldId, CompletedTick)>,
    live: BTreeSet<EntityKey>,
    latest: BTreeMap<NetworkEntityId, u32>,
}
impl ProjectionSource {
    /// Validate the entire candidate and full recovery budget before changing
    /// the room's shared shadow or retiring any old incarnation. For a single
    /// ordered cut, pass the minimum [`crate::rooms::recovery_budget`] over peers.
    pub fn publish(
        &mut self,
        world: &World,
        projections: &EcsProjections,
        room: &mut ServerRoom,
        tick: CompletedTick,
        entities: impl IntoIterator<Item = (EntityKey, Entity)>,
        recovery_budget: usize,
    ) -> Result<(), NetError> {
        if self
            .last
            .is_some_and(|(id, t)| world.id() != id || tick <= t)
            || projections.table().fingerprint() != room.schemas().fingerprint()
            || projections.ops.is_empty()
        {
            return Err(NetError::InvalidConfig(
                "stale or incompatible projection source",
            ));
        }
        let mut candidate = empty_cut(tick, ScopeId::DEFAULT, 0);
        let mut bindings = BTreeMap::new();
        let mut handles = BTreeSet::new();
        for (key, entity) in entities {
            if !world.entities().contains_spawned(entity)
                || !handles.insert(entity)
                || bindings.insert(key.network_id, (key, entity)).is_some()
                || bindings.len() > 4096 / projections.ops.len()
                || self.latest.get(&key.network_id).is_some_and(|&g| {
                    key.spawn_incarnation < g
                        || (g == key.spawn_incarnation && !self.live.contains(&key))
                })
            {
                return Err(NetError::Malformed("invalid entity binding or incarnation"));
            }
        }
        for (key, entity) in bindings.into_values() {
            candidate.members.push(key);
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
                candidate.entries.push(AuthorityEntry {
                    entity: key,
                    component,
                    spawn_gen: 1,
                    revision: 0,
                    view: ViewMask::ALL,
                    words,
                });
            }
        }
        let bytes = candidate.encode()?.len();
        if bytes > recovery_budget {
            return Err(NetError::BudgetExceeded {
                kind: "full recovery bytes",
                actual: bytes,
                limit: recovery_budget,
            });
        }
        for &old in &self.live {
            if candidate.members.binary_search(&old).is_err() {
                room.despawn_entity(old);
            }
        }
        // The table, widths and values have passed the same checks as upsert.
        for e in candidate.entries {
            room.upsert_component(e.entity, e.component, tick, &e.words, false)
                .map_err(|_| NetError::Malformed("shadow upsert failed"))?;
        }
        self.live.clear();
        for key in candidate.members {
            self.live.insert(key);
            self.latest.insert(key.network_id, key.spawn_incarnation);
        }
        self.last = Some((world.id(), tick));
        Ok(())
    }

    /// Use the peer's current connection-local spawn generations for recovery.
    pub fn cut(
        &self,
        room: &ServerRoom,
        scope: ScopeId,
        epoch: u32,
        visible: impl IntoIterator<Item = (EntityKey, u64)>,
    ) -> Result<AuthorityCutV1, NetError> {
        let (_, tick) = self
            .last
            .ok_or(NetError::InvalidConfig("no published projection"))?;
        let mut cut = empty_cut(tick, scope, epoch);
        let mut sorted = BTreeMap::new();
        for (key, spawn_gen) in visible {
            if spawn_gen == 0
                || !self.live.contains(&key)
                || sorted.insert(key, spawn_gen).is_some()
            {
                return Err(NetError::Malformed("unknown or duplicate visible entity"));
            }
        }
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
        cut.encode()?;
        Ok(cut)
    }
}
