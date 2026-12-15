use std::{collections::BTreeMap, num::NonZeroUsize, sync::Arc};

use nara_ecs::{
    Component, Entity, World,
    bevy_ecs::{
        change_detection::{DetectChanges, Tick},
        world::WorldId,
    },
};
use nara_reflect::Schema;

use super::{
    InterestFilter, NetEntityKey, ReplicationPosition, ReplicationRegistry, ServerReplicator,
    snapshot::{Replica, ReplicaState},
};
use crate::{
    NetClientId, NetComponentId, NetDecodeLimits, NetEntityId, NetError, NetHandshake, NetPacket,
    NetSessionId, NetTick, protocol::cap,
};

/// Add to each authority entity. Increment the generation before reusing a network ID.
#[derive(Component, Clone, Copy, Debug)]
pub struct Replicated {
    pub key: NetEntityKey,
    pub position: Option<ReplicationPosition>,
}

impl Replicated {
    pub const fn new(key: NetEntityKey) -> Self {
        Self {
            key,
            position: None,
        }
    }
}

pub(super) type Encode = fn(
    &ReplicationRegistry,
    &World,
    Entity,
    Option<(Tick, &Arc<[u8]>)>,
) -> Result<Option<Arc<[u8]>>, NetError>;

pub(super) fn encode<T: Component + Schema>(
    registry: &ReplicationRegistry,
    world: &World,
    entity: Entity,
    prior: Option<(Tick, &Arc<[u8]>)>,
) -> Result<Option<Arc<[u8]>>, NetError> {
    let Some(value) = world.entity(entity).get_ref::<T>() else {
        return Ok(None);
    };
    if let Some((last, bytes)) = prior
        && !value
            .last_changed()
            .is_newer_than(last, world.read_change_tick())
    {
        return Ok(Some(bytes.clone()));
    }
    #[cfg(test)]
    ENCODINGS.with(|n| n.set(n.get() + 1));
    Ok(Some(registry.encode(&*value)?.bytes.into()))
}

/// Register components before connecting clients, then prepare once per fixed tick.
/// The prepared state owns all bytes and can be sent after releasing the ECS world.
pub struct EcsServerReplicator {
    server: ServerReplicator,
    last: Option<(WorldId, Tick)>,
    entities: BTreeMap<NetEntityId, Entity>,
}

impl EcsServerReplicator {
    pub fn new(session: NetSessionId) -> Self {
        Self::with_limits(
            session,
            NetDecodeLimits::default(),
            NonZeroUsize::new(32).unwrap(),
        )
    }

    pub fn with_limits(
        session: NetSessionId,
        limits: NetDecodeLimits,
        history_size: NonZeroUsize,
    ) -> Self {
        Self {
            server: ServerReplicator::new(
                session,
                Arc::new(ReplicationRegistry::default()),
                limits,
                history_size,
            ),
            last: None,
            entities: BTreeMap::new(),
        }
    }

    pub fn register<T: Component + Schema>(&mut self) -> Result<NetComponentId, NetError> {
        self.server.register_ecs::<T>()
    }

    /// Share the completed whitelist with an ECS client. Register all types before sharing it.
    pub fn registry(&self) -> Arc<ReplicationRegistry> {
        self.server.registry.clone()
    }

    pub fn handshake(&self) -> NetHandshake {
        self.server.handshake()
    }

    pub fn connect(&mut self, client: NetClientId, peer: &NetHandshake) -> Result<(), NetError> {
        self.server.connect(client, peer)
    }

    pub fn disconnect(&mut self, client: NetClientId) {
        self.server.disconnect(client);
    }

    /// Force a full snapshot after a client drops its baseline. Configure client history
    /// at least as long as the server window to avoid routine resyncs.
    pub fn request_resync(&mut self, client: NetClientId) -> Result<(), NetError> {
        self.server.request_resync(client)
    }

    pub fn acknowledged(&self, client: NetClientId) -> Option<NetTick> {
        self.server.acknowledged(client)
    }

    pub fn receive_ack(&mut self, client: NetClientId, bytes: &[u8]) -> Result<(), NetError> {
        self.server.receive_ack(client, bytes)
    }

    pub fn apply_ack(&mut self, client: NetClientId, packet: &NetPacket) -> Result<(), NetError> {
        self.server.apply_ack(client, packet)
    }

    /// Includes disabled entities until the marker is removed. No partial table is published on failure.
    pub fn prepare_tick(&mut self, world: &mut World, tick: NetTick) -> Result<(), NetError> {
        self.server.check_tick(tick)?;
        if self.last.is_some_and(|(id, _)| id != world.id()) {
            return Err(NetError::InvalidConfig(
                "replication server is bound to a different ECS world",
            ));
        }
        let limits = &self.server.limits;
        let mut entities = BTreeMap::new();
        if let Some(marker) = world.component_id::<Replicated>() {
            for arch in world
                .archetypes()
                .iter()
                .filter(|arch| arch.contains(marker))
            {
                for row in arch.entities() {
                    let entity = row.id();
                    let key = world.get::<Replicated>(entity).unwrap().key;
                    key.validate()?;
                    if entities.insert(key.id, entity).is_some() {
                        return Err(NetError::InvalidEntity { id: key.id });
                    }
                    cap(
                        "authority entities",
                        entities.len(),
                        limits.max_known_entities,
                    )?;
                }
            }
        }
        let mut state = ReplicaState::new();
        let mut rows = Vec::with_capacity(entities.len());
        for (&id, &entity) in &entities {
            let marker = world.get::<Replicated>(entity).unwrap();
            let generation = marker.key.generation;
            let previous = self.server.prepared.as_ref().and_then(|p| p.state.get(&id));
            if let Some(old) = previous
                && self.entities.get(&id) != Some(&entity)
                && generation <= old.generation
            {
                return Err(marker.key.generation_error());
            }
            let previous = previous.filter(|row| row.generation == generation);
            let mut components = BTreeMap::new();
            for (component, ops) in self.server.registry.ecs_entries() {
                let prior = previous
                    .and_then(|row| row.components.get(&component))
                    .zip(self.last)
                    .map(|(bytes, (_, tick))| (tick, bytes));
                if let Some(bytes) = (ops.encode)(&self.server.registry, world, entity, prior)? {
                    cap("component bytes", bytes.len(), limits.max_component_bytes)?;
                    components.insert(component, bytes);
                    cap(
                        "components per entity",
                        components.len(),
                        limits.max_components_per_entity,
                    )?;
                }
            }
            let components = match previous {
                Some(old) if *old.components == components => old.components.clone(),
                _ => Arc::new(components),
            };
            let replica = Replica {
                generation,
                components,
            };
            rows.push((marker.key, marker.position));
            state.insert(id, replica);
        }
        self.server.install_tick(tick, rows, state)?;
        self.entities = entities;
        self.last = Some((world.id(), world.increment_change_tick()));
        Ok(())
    }

    pub fn build_for_client(&mut self, client: NetClientId) -> Result<NetPacket, NetError> {
        self.build_filtered(client, &InterestFilter::Always)
    }

    pub fn build_filtered(
        &mut self,
        client: NetClientId,
        filter: &InterestFilter<'_>,
    ) -> Result<NetPacket, NetError> {
        self.server.build_for_client(client, filter)
    }
}

#[cfg(test)]
thread_local! {
    static ENCODINGS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[test]
fn dirty_component_encoded_once_for_sixteen_clients() {
    #[derive(Component, Schema)]
    #[schema(id = "test.Counter", version = 1)]
    struct Counter {
        value: u32,
    }
    let mut world = World::new();
    let mut server = EcsServerReplicator::new(NetSessionId(1));
    server.register::<Counter>().unwrap();
    let spawn = |world: &mut World, id| {
        world
            .spawn((
                Replicated::new(NetEntityKey {
                    id: NetEntityId(id),
                    generation: crate::NetGeneration(1),
                }),
                Counter { value: 0 },
            ))
            .id()
    };
    let first = spawn(&mut world, 1);
    spawn(&mut world, 2);
    for id in 1..=16 {
        server
            .connect(NetClientId(id), &server.handshake())
            .unwrap();
    }
    let mut previous = None;
    ENCODINGS.set(0);
    for tick in 1..=3 {
        if tick == 3 {
            world.get_mut::<Counter>(first).unwrap().value = 3;
        }
        server.prepare_tick(&mut world, NetTick(tick)).unwrap();
        let row = &server.server.prepared.as_ref().unwrap().state[&NetEntityId(2)];
        let bytes = row.components.values().next().unwrap();
        if let Some(prior) = previous.replace(bytes.clone()) {
            assert!(Arc::ptr_eq(&prior, bytes));
        }
        for id in 1..=16 {
            server.build_for_client(NetClientId(id)).unwrap();
        }
        assert_eq!(ENCODINGS.get(), if tick == 3 { 3 } else { 2 });
    }
}

#[test]
fn replacing_an_ecs_entity_requires_a_new_network_generation() {
    let mut world = World::new();
    let mut server = EcsServerReplicator::new(NetSessionId(1));
    let key = NetEntityKey {
        id: NetEntityId(42),
        generation: crate::NetGeneration(1),
    };
    let first = world.spawn(Replicated::new(key)).id();
    server.prepare_tick(&mut world, NetTick(1)).unwrap();
    world.despawn(first);
    let second = world.spawn(Replicated::new(key)).id();
    assert!(matches!(
        server.prepare_tick(&mut world, NetTick(2)),
        Err(NetError::InvalidGeneration { .. })
    ));
    world.get_mut::<Replicated>(second).unwrap().key.generation = crate::NetGeneration(2);
    server.prepare_tick(&mut world, NetTick(2)).unwrap();
}
