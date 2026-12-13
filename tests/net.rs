#![cfg(feature = "net")]

use std::{num::NonZeroUsize, sync::Arc};

use nara::{
    core::Vec2,
    net::{
        NetClientId, NetDecodeLimits, NetEntityId, NetGeneration, NetSessionId, NetTick,
        codec::encode_packet,
        replication::{
            ClientReplicator, InterestFilter, NetEntityKey, NetEntitySnapshot, ReplicationEntity,
            ReplicationRegistry, ServerReplicator,
        },
    },
    reflect::Schema,
};

#[cfg(all(
    feature = "net-rollback",
    any(feature = "physics-2d", feature = "physics-3d")
))]
#[path = "net/physics.rs"]
mod physics;

#[cfg(feature = "ragdoll")]
#[cfg(feature = "net-rollback")]
#[path = "net/ragdoll.rs"]
mod ragdoll;

const SESSION: NetSessionId = NetSessionId(1);
const CLIENT: NetClientId = NetClientId(1);
const KEY: NetEntityKey = NetEntityKey {
    id: NetEntityId(7),
    generation: NetGeneration(1),
};

#[derive(Clone, Debug, PartialEq, Schema)]
#[cfg_attr(feature = "net-ecs", derive(nara::ecs::Component))]
#[schema(id = "test.NetPose", version = 1)]
struct Pose {
    position: Vec2,
}

fn row(registry: &ReplicationRegistry, position: Vec2) -> ReplicationEntity {
    ReplicationEntity {
        state: NetEntitySnapshot {
            entity: KEY,
            components: vec![registry.encode(&Pose { position }).unwrap()],
        },
        position: None,
    }
}

#[test]
fn plain_schema_replication_uses_only_the_facade() {
    let mut registry = ReplicationRegistry::default();
    registry.register::<Pose>().unwrap();
    let registry = Arc::new(registry);
    let limits = NetDecodeLimits::default();
    let history = NonZeroUsize::new(2).unwrap();
    let mut server = ServerReplicator::new(SESSION, registry.clone(), limits, history);
    let mut client = ClientReplicator::new(SESSION, registry.clone(), limits, history);
    server.connect(CLIENT, &client.handshake()).unwrap();
    client.accept_handshake(&server.handshake()).unwrap();
    let expected = Vec2::new(-2.0, 4.0);
    let packet = server
        .replicate(
            CLIENT,
            NetTick(1),
            &[row(&registry, expected)],
            &InterestFilter::Always,
        )
        .unwrap();
    let applied = client
        .receive(&encode_packet(&packet, &limits).unwrap())
        .unwrap();
    server.apply_ack(CLIENT, &applied.ack).unwrap();
    assert_eq!(applied.delta.spawned, [KEY]);
    let key = client.entities().next().unwrap();
    let snapshot = client.entity(key.id).unwrap();
    assert_eq!(
        Pose::decode_postcard(&snapshot.components[0].bytes)
            .unwrap()
            .position,
        expected
    );
}

#[cfg(feature = "net-ecs")]
#[test]
fn ecs_replication_uses_only_the_facade() {
    use nara::{ecs::World, net::replication::EcsClientReplicator};

    let mut registry = ReplicationRegistry::default();
    registry.register_ecs::<Pose>().unwrap();
    let registry = Arc::new(registry);
    let limits = NetDecodeLimits::default();
    let history = NonZeroUsize::new(2).unwrap();
    let mut server = ServerReplicator::new(SESSION, registry.clone(), limits, history);
    let mut client = EcsClientReplicator::new(SESSION, registry.clone(), limits, history);
    server.connect(CLIENT, &client.handshake()).unwrap();
    client.accept_handshake(&server.handshake()).unwrap();
    let mut world = World::new();
    let expected = Vec2::new(3.0, -5.0);
    let packet = server
        .replicate(
            CLIENT,
            NetTick(1),
            &[row(&registry, expected)],
            &InterestFilter::Always,
        )
        .unwrap();
    let applied = client.apply(&mut world, &packet).unwrap();
    assert_eq!(applied.delta.spawned, [KEY]);
    let (key, entity) = client.entities().iter().next().unwrap();
    assert_eq!(key, KEY);
    assert_eq!(world.get::<Pose>(entity).unwrap().position, expected);
    server.apply_ack(CLIENT, &applied.ack).unwrap();
    let packet = server
        .replicate(CLIENT, NetTick(2), &[], &InterestFilter::Always)
        .unwrap();
    assert_eq!(
        client.apply(&mut world, &packet).unwrap().delta.despawned,
        [KEY]
    );
    assert!(client.entities().is_empty());
    assert!(world.get_entity(entity).is_err());
}
