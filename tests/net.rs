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

#[cfg(all(feature = "net-rollback", feature = "audio"))]
#[path = "net/audio.rs"]
mod audio;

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

#[cfg(all(feature = "net-rollback", any(feature = "nav-2d", feature = "nav-3d")))]
fn verify_navigation_rollback(mut app: nara::app::App) {
    use nara::{
        input::{ActionContext, ActionId, ActionValue, InputPlugin, InputSeatId, RecordedActions},
        net::rollback::{RollbackConfig, RollbackSession, RollbackWorldRunner},
    };

    app.add_plugins(InputPlugin).unwrap();
    let config = RollbackConfig {
        fixed_dt: std::time::Duration::from_millis(100),
        max_rollback_ticks: 8,
        input_delay_ticks: 0,
        seat_count: 1,
    };
    let mut session = RollbackSession::new(config, RollbackWorldRunner::new(app).unwrap()).unwrap();
    let seat = InputSeatId::PRIMARY;
    let input = RecordedActions::from_parts(
        [(
            seat,
            ActionId::new("late").unwrap(),
            ActionContext::gameplay(),
            ActionValue::pressed(),
        )],
        [],
        [],
    )
    .unwrap();
    session.advance().unwrap();
    assert_eq!(
        session.submit_input(seat, NetTick(1), input).unwrap(),
        Some(NetTick(1))
    );
    let record = session.digest_record(NetTick(1)).unwrap();
    assert!(record.confirmed.is_some());
    assert_eq!(record.predicted, record.confirmed);
}

#[cfg(all(feature = "net-rollback", feature = "nav-2d"))]
#[test]
fn headless_facade_installs_2d_navigation_checkpoints() {
    use nara::{
        app::App,
        asset::AssetPlugin,
        nav::{Nav2dPlugin, NavAgent2d, NavMesh2dAsset, NavMesh2dQuery},
        scene::spatial::Transform2d,
    };

    let mut app = App::new();
    app.add_plugins((AssetPlugin, Nav2dPlugin)).unwrap();
    let mesh = NavMesh2dAsset::new(
        vec![Vec2::ZERO, Vec2::X * 8., Vec2::Y * 8.],
        vec![[0, 1, 2]],
    )
    .unwrap();
    app.insert_resource(NavMesh2dQuery::new(Arc::new(mesh)).unwrap())
        .unwrap();
    app.world_mut().unwrap().spawn((
        Transform2d::from_xy(1., 1.),
        NavAgent2d::autonomous(Vec2::new(4., 1.)).with_acceleration(3.),
    ));
    verify_navigation_rollback(app);
}

#[cfg(all(feature = "net-rollback", feature = "nav-3d"))]
#[test]
fn headless_facade_installs_3d_navigation_checkpoints() {
    use nara::{
        app::App,
        asset::AssetPlugin,
        core::Vec3,
        nav::{Nav3dPlugin, NavAgent3d, NavMesh3dAsset, NavMesh3dQuery},
        scene::spatial::Transform3d,
    };

    let mut app = App::new();
    app.add_plugins((AssetPlugin, Nav3dPlugin)).unwrap();
    let mesh = NavMesh3dAsset::new(
        vec![Vec3::ZERO, Vec3::X * 8., Vec3::Z * 8.],
        vec![[0, 1, 2]],
    )
    .unwrap();
    app.insert_resource(NavMesh3dQuery::new(Arc::new(mesh)).unwrap())
        .unwrap();
    app.world_mut().unwrap().spawn((
        Transform3d::from_xyz(1., 0., 1.),
        NavAgent3d::autonomous(Vec3::new(4., 0., 1.)).with_acceleration(3.),
    ));
    verify_navigation_rollback(app);
}
