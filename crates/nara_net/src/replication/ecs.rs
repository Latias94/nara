use std::{collections::BTreeMap, num::NonZeroUsize, sync::Arc};

use nara_ecs::{
    Component, Entity, World,
    bevy_ecs::world::{EntityWorldMut, WorldId},
};
use nara_reflect::Schema;

use crate::{
    NetDecodeLimits, NetEntityId, NetError, NetGeneration, NetHandshake, NetPacket, NetSessionId,
    NetTick, codec::decode_packet,
};

use super::{
    ClientReplicator, NetEntityKey, ReplicationApplyOutcome, ReplicationRegistry,
    client::PreparedReplica, snapshot::Replica,
};

// A validated, decoded value is moved into ECS during commit.
type Edit = Box<dyn FnOnce(&mut EntityWorldMut<'_>)>;

pub(super) struct ComponentOps {
    stage: fn(&[u8]) -> Result<Edit, NetError>,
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
                stage: |bytes| {
                    let value = T::decode_postcard(bytes)?;
                    Ok(Box::new(move |entity| {
                        entity.insert(value);
                    }))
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
        for id in edits.retire {
            world.despawn(self.entities.remove(id));
        }
        for (key, edits) in edits.apply {
            let mut entity = if let Some((entity, _)) = self.entities.get(key.id) {
                world.entity_mut(entity)
            } else {
                let entity = world.spawn_empty();
                self.entities.insert(key, entity.id());
                entity
            };
            for edit in edits {
                edit(&mut entity);
            }
        }
        // Required components can be inserted by writes even when they were never in the
        // previous replica. Prune against the actual world after all writes have run.
        for (&id, row) in &prepared.state {
            let (entity, _) = self.entities.get(id).expect("applied replica entity");
            let mut entity = world.entity_mut(entity);
            for (component, ops) in self.client.registry.ecs_entries() {
                if !row.components.contains_key(&component) {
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
        for (&id, after) in &prepared.state {
            let before = self
                .client
                .current()
                .and_then(|state| state.get(&id))
                .filter(|row| row.generation == after.generation);
            if before != Some(after) {
                edits
                    .apply
                    .push((after.key(id), self.stage_entity(before, after)?));
            }
        }
        Ok(edits)
    }

    fn stage_entity(
        &self,
        before: Option<&Replica>,
        after: &Replica,
    ) -> Result<Vec<Edit>, NetError> {
        let mut edits: Vec<Edit> = Vec::new();
        for (&id, bytes) in after.components.iter() {
            if before.and_then(|row| row.components.get(&id)) != Some(bytes) {
                let entry = self.client.registry.entry(id)?;
                let ops = entry.ecs.as_ref().ok_or(NetError::UnknownComponent(id))?;
                edits.push((ops.stage)(bytes)?);
            }
        }
        Ok(edits)
    }
}

#[derive(Default)]
struct StagedEdits {
    retire: Vec<NetEntityId>,
    apply: Vec<(NetEntityKey, Vec<Edit>)>,
}
