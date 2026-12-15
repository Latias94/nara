use std::{num::NonZeroUsize, sync::Arc};

use nara_core::{Quat, Vec2};
use nara_net::{
    NET_PROTOCOL_DOMAIN, NetClientId, NetDecodeLimits, NetEntityId, NetError, NetGeneration,
    NetMessage, NetPacket, NetSessionId, NetTick,
    codec::{
        decode_packet, dequantize_f32, dequantize_unit_quat, encode_packet, quantize_f32,
        quantize_unit_quat,
    },
    replication::{
        ClientReplicator, InterestFilter, Interpolate, InterpolationBuffer, NetEntityKey,
        NetEntitySnapshot, NetSnapshot, ReplicationDeltaSummary, ReplicationEntity,
        ReplicationPosition, ReplicationRegistry, ServerReplicator,
    },
    sim_transport::{SimulatedLink, SimulatedNetwork, SimulatedNetworkConfig},
    transport::{NetChannel, NetTransport, TransportPacket},
};
use nara_reflect::Schema;

const SESSION: NetSessionId = NetSessionId(42);
const CLIENT: NetClientId = NetClientId(7);
const ENTITY: NetEntityId = NetEntityId(8);

#[derive(Clone, Debug, PartialEq, Schema)]
#[cfg_attr(feature = "ecs", derive(nara_ecs::Component))]
#[schema(id = "test.Position", version = 1)]
struct Position {
    x: f32,
    y: f32,
}

#[derive(Clone, Debug, Default, PartialEq, Schema)]
#[cfg_attr(feature = "ecs", derive(nara_ecs::Component))]
#[schema(id = "test.Health", version = 1)]
struct Health {
    value: u32,
}

#[derive(Clone, Debug, PartialEq, Schema)]
#[cfg_attr(feature = "ecs", derive(nara_ecs::Component))]
#[schema(id = "test.Label", version = 1)]
struct Label {
    name: String,
}

fn history(count: usize) -> NonZeroUsize {
    NonZeroUsize::new(count).unwrap()
}

fn registry() -> ReplicationRegistry {
    let mut registry = ReplicationRegistry::default();
    registry.register::<Position>().unwrap();
    registry.register::<Health>().unwrap();
    registry.register::<Label>().unwrap();
    registry
}

fn entity(
    registry: &ReplicationRegistry,
    generation: u32,
    x: f32,
    health: u32,
    visible: bool,
) -> ReplicationEntity {
    ReplicationEntity {
        state: NetEntitySnapshot {
            entity: NetEntityKey {
                id: ENTITY,
                generation: NetGeneration(generation),
            },
            components: vec![
                registry.encode(&Position { x, y: 0.0 }).unwrap(),
                registry.encode(&Health { value: health }).unwrap(),
                registry
                    .encode(&Label {
                        name: "replicated character label".to_owned(),
                    })
                    .unwrap(),
            ],
        },
        position: Some(ReplicationPosition::TwoDimensional(Vec2::new(
            if visible { x } else { 200.0 },
            0.0,
        ))),
    }
}

fn send(link: &mut SimulatedLink, channel: NetChannel, packet: &NetPacket) -> Vec<u8> {
    let bytes = encode_packet(packet, &NetDecodeLimits::default()).unwrap();
    link.send(TransportPacket {
        channel,
        bytes: bytes.clone(),
    })
    .unwrap();
    bytes
}

fn deliver(network: &mut SimulatedNetwork, link: &mut SimulatedLink) -> Vec<u8> {
    network.advance_to(NetTick(network.now().0 + 40)).unwrap();
    link.recv().expect("reliable delivery").bytes
}

#[test]
fn simulated_link_replicates_deltas_interest_and_generations_through_packet_faults() {
    let registry = Arc::new(registry());
    let mut other_schema = ReplicationRegistry::default();
    other_schema.register::<Health>().unwrap();
    let limits = NetDecodeLimits::default();
    let mut server =
        nara_net::replication::ServerReplicator::new(SESSION, registry.clone(), limits, history(3));
    let mut client = ClientReplicator::new(SESSION, registry.clone(), limits, history(32));
    let (mut network, mut tx, mut rx) = SimulatedNetwork::pair(
        SimulatedNetworkConfig {
            latency_ticks: 3,
            jitter_ticks: 2,
            drop_probability: 0.24,
            reorder_probability: 0.65,
            reorder_delay_ticks: 8,
            duplicate_probability: 0.75,
            ..Default::default()
        },
        0x9281,
    )
    .unwrap();
    let reliable = NetChannel::ReliableOrdered;
    let unreliable = NetChannel::UnreliableSequenced;

    send(
        &mut rx,
        reliable,
        &NetPacket {
            session_id: SESSION,
            message: NetMessage::Handshake(other_schema.handshake(SESSION)),
        },
    );
    assert!(tx.recv().is_none());
    let NetMessage::Handshake(handshake) = decode_packet(&deliver(&mut network, &mut tx), &limits)
        .unwrap()
        .message
    else {
        panic!("handshake")
    };
    assert!(matches!(
        server.connect(CLIENT, &handshake),
        Err(NetError::SchemaHashMismatch { .. })
    ));
    assert!(matches!(
        client.accept_handshake(&handshake),
        Err(NetError::SchemaHashMismatch { .. })
    ));
    assert!(matches!(
        server.replicate(CLIENT, NetTick(1), &[], &InterestFilter::Always),
        Err(NetError::HandshakeRequired)
    ));

    send(
        &mut tx,
        reliable,
        &NetPacket {
            session_id: SESSION,
            message: NetMessage::Handshake(server.handshake()),
        },
    );
    let NetMessage::Handshake(handshake) = decode_packet(&deliver(&mut network, &mut rx), &limits)
        .unwrap()
        .message
    else {
        panic!("handshake")
    };
    client.accept_handshake(&handshake).unwrap();
    server.connect(CLIENT, &client.handshake()).unwrap();
    assert_eq!(
        registry.encode(&Position { x: -0.0, y: 0.0 }).unwrap(),
        registry.encode(&Position { x: 0.0, y: -0.0 }).unwrap()
    );
    assert!(
        registry
            .encode(&Position {
                x: f32::NAN,
                y: 0.0
            })
            .is_err()
    );

    let filter = InterestFilter::Radius2d {
        origin: Vec2::ZERO,
        radius: 16.0,
    };
    for tick in 1..=7 {
        let mut row = entity(
            &registry,
            if tick == 7 { 2 } else { 1 },
            if tick == 1 {
                -0.0
            } else if tick < 4 {
                0.0
            } else {
                4.0
            },
            100 - tick as u32,
            tick != 3,
        );
        if tick == 5 {
            row.state.components.pop();
        }
        let entities = if tick == 6 {
            &[][..]
        } else {
            std::slice::from_ref(&row)
        };
        if tick == 7 {
            let obsolete = entity(&registry, 1, 4.0, 93, true);
            assert!(matches!(
                server.replicate(CLIENT, NetTick(tick), &[obsolete], &filter),
                Err(NetError::InvalidGeneration { .. })
            ));
        }
        let packet = server
            .replicate(CLIENT, NetTick(tick), entities, &filter)
            .unwrap();
        match (tick, &packet.message) {
            (1, NetMessage::Snapshot(snapshot)) => assert_eq!(snapshot.entities.len(), 1),
            (2, NetMessage::Delta(delta)) => {
                assert_eq!(delta.baseline_tick, NetTick(1));
                assert_eq!(delta.updates.len(), 1);
                assert_eq!(
                    delta.updates[0].components,
                    [registry.encode(&Health { value: 98 }).unwrap()]
                );
                let full = NetPacket {
                    session_id: SESSION,
                    message: NetMessage::Snapshot(NetSnapshot {
                        server_tick: NetTick(2),
                        entities: vec![row.state.clone()],
                    }),
                };
                assert!(
                    encode_packet(&packet, &limits).unwrap().len()
                        < encode_packet(&full, &limits).unwrap().len()
                );
            }
            (3 | 6, NetMessage::Delta(delta)) => assert_eq!(delta.despawns, [row.state.entity]),
            (4 | 7, NetMessage::Delta(delta)) => {
                assert_eq!(delta.spawns[0].entity, row.state.entity)
            }
            (5, NetMessage::Delta(delta)) => {
                assert_eq!(delta.removals.len(), 1);
                assert_eq!(
                    delta.removals[0].component_id,
                    registry
                        .encode(&Label {
                            name: String::new()
                        })
                        .unwrap()
                        .component_id
                );
            }
            (_, message) => panic!("unexpected replication at {tick}: {message:?}"),
        }
        send(&mut tx, reliable, &packet);
        let received = deliver(&mut network, &mut rx);
        let ack = client.receive(&received).unwrap().ack;
        assert!(matches!(
            client.receive(&received),
            Err(NetError::StalePacket { .. })
        ));
        if tick == 3 || tick == 6 {
            assert!(client.entity(ENTITY).is_none());
        } else {
            let applied = client.entity(ENTITY).unwrap();
            assert_eq!(applied.entity, row.state.entity);
            assert_eq!(applied.components.len(), row.state.components.len());
            let pos_id = row.state.components[0].component_id;
            let pos: Position = registry
                .decode(
                    applied
                        .components
                        .iter()
                        .find(|p| p.component_id == pos_id)
                        .unwrap(),
                    &limits,
                )
                .unwrap();
            assert_eq!(
                pos.x.to_bits(),
                (if tick < 4 { 0.0_f32 } else { 4.0_f32 }).to_bits()
            );
        }
        send(&mut rx, reliable, &ack);
        server
            .receive_ack(CLIENT, &deliver(&mut network, &mut tx))
            .unwrap();
        assert_eq!(server.acknowledged(CLIENT), Some(NetTick(tick)));
    }

    // Deliberately withhold ACKs until tick 7 drops out of the server's bounded history.
    for tick in 8..=58 {
        let row = entity(&registry, 2, 4.0, 100 - tick as u32, true);
        let packet = server
            .replicate(CLIENT, NetTick(tick), &[row], &filter)
            .unwrap();
        assert_eq!(
            matches!(packet.message, NetMessage::Snapshot(_)),
            tick >= 11
        );
        send(&mut tx, unreliable, &packet);
        network.advance_to(NetTick(network.now().0 + 1)).unwrap();
        while let Some(packet) = rx.recv() {
            client.receive(&packet.bytes).unwrap();
        }
    }
    let packet = server
        .replicate(
            CLIENT,
            NetTick(59),
            &[entity(&registry, 2, 4.0, 41, true)],
            &filter,
        )
        .unwrap();
    send(&mut tx, reliable, &packet);
    network.advance_to(NetTick(network.now().0 + 50)).unwrap();
    while let Some(packet) = rx.recv() {
        match client.receive(&packet.bytes) {
            Ok(_) => (),
            Err(NetError::StalePacket {
                current: NetTick(59),
                ..
            }) if packet.channel == unreliable => (),
            Err(error) => panic!("unexpected packet rejection: {error}"),
        }
    }
    assert_eq!(client.server_tick(), Some(NetTick(59)));
    let stats = network.stats();
    assert!(
        stats.dropped > 0
            && stats.delayed_for_reordering > 0
            && stats.duplicated > 0
            && stats.discarded_by_sequencer > 0
    );
}

#[test]
fn protocol_quantization_and_interpolation_are_bounded() {
    let rotation = Quat::from_rotation_x(1.234) * Quat::from_rotation_y(2.2);
    let quantized = quantize_unit_quat(rotation).unwrap();
    assert_eq!(quantized, quantize_unit_quat(-rotation).unwrap());
    assert!(dequantize_unit_quat(quantized).unwrap().dot(rotation).abs() > 0.999999);
    assert!(quantize_unit_quat(Quat::from_array([0.0; 4])).is_err());
    let value = quantize_f32(0.25, -1.0, 1.0, 256).unwrap();
    assert_eq!(dequantize_f32(value, -1.0, 1.0, 256).unwrap(), 0.25);
    assert!(quantize_f32(1.01, -1.0, 1.0, 256).is_err());
    assert!(dequantize_f32(257, -1.0, 1.0, 256).is_err());

    let mut buffer = InterpolationBuffer::new(history(3), 2.0, 0.75).unwrap();
    for tick in [6, 2, 4, 5, 4] {
        buffer.push(NetTick(tick), tick as f64 * 10.0);
    }
    assert_eq!(buffer.sample(0.0), Some(40.0));
    for time in [6.99, 7.0, 7.01, 7.75, 8.0, 8.5] {
        assert!((buffer.sample(time).unwrap() - (time - 2.0) * 10.0).abs() < 1.0e-12);
    }
    assert_eq!(buffer.sample(900.0), Some(67.5));
    assert!(buffer.sample(f64::NAN).is_none());
    buffer.clear();
    assert!(buffer.sample(7.0).is_none());

    let mut packet = encode_packet(
        &NetPacket {
            session_id: SESSION,
            message: NetMessage::Ack(NetTick(4)),
        },
        &NetDecodeLimits::default(),
    )
    .unwrap();
    packet[NET_PROTOCOL_DOMAIN.len()] = 2;
    assert!(matches!(
        decode_packet(&packet, &NetDecodeLimits::default()),
        Err(NetError::ProtocolMismatch {
            received: 2,
            expected: 1
        })
    ));
}

#[cfg(feature = "ecs")]
#[test]
fn ecs_replication_rejects_bad_packets_without_touching_entities_or_change_ticks() {
    use nara_ecs::{World, bevy_ecs::change_detection::DetectChanges};
    use nara_net::replication::EcsClientReplicator;

    let mut registry = registry();
    registry.register_ecs::<Position>().unwrap();
    registry.register_ecs::<Health>().unwrap();
    registry.register_ecs::<Label>().unwrap();
    let registry = Arc::new(registry);
    let limits = NetDecodeLimits {
        max_packet_bytes: 512,
        max_entities: 2,
        max_components_per_entity: 3,
        max_component_bytes: 64,
        ..Default::default()
    };
    let mut client = EcsClientReplicator::new(SESSION, registry.clone(), limits, history(4));
    client
        .accept_handshake(&registry.handshake(SESSION))
        .unwrap();
    let mut world = World::new();
    let unrelated = world.spawn(Position { x: 25.0, y: -1.0 }).id();
    let row = entity(&registry, 1, 2.0, 97, true).state;
    let snapshot = |tick, entities| NetPacket {
        session_id: SESSION,
        message: NetMessage::Snapshot(NetSnapshot {
            server_tick: NetTick(tick),
            entities,
        }),
    };
    let first = snapshot(1, vec![row]);
    client
        .receive(&mut world, &encode_packet(&first, &limits).unwrap())
        .unwrap();
    let ecs_entity = client.entities().get(ENTITY).unwrap().0;
    let before = world
        .entity(ecs_entity)
        .get_ref::<Position>()
        .unwrap()
        .last_changed();
    world.increment_change_tick();
    let changed = entity(&registry, 1, 7.0, 95, true).state;
    let mut malformed = entity(&registry, 1, 9.0, 1, true).state;
    malformed.entity.id = NetEntityId(9);
    malformed.components[0].bytes = vec![0xff];
    let invalid_component =
        encode_packet(&snapshot(2, vec![changed.clone(), malformed]), &limits).unwrap();
    let mut corrupt = encode_packet(&snapshot(2, vec![changed.clone()]), &limits).unwrap();
    *corrupt.last_mut().unwrap() ^= 0x80;
    let oversized = vec![0; limits.max_packet_bytes + 1];
    let mut too_large = changed.clone();
    too_large.components[1].bytes = vec![0; limits.max_component_bytes + 1];
    let big_component =
        encode_packet(&snapshot(2, vec![too_large]), &NetDecodeLimits::default()).unwrap();
    let stale = encode_packet(&first, &limits).unwrap();
    for bytes in [invalid_component, corrupt, oversized, big_component, stale] {
        assert!(client.receive(&mut world, &bytes).is_err());
        assert_eq!(client.server_tick(), Some(NetTick(1)));
        assert_eq!(
            client.entities().get(ENTITY),
            Some((ecs_entity, NetGeneration(1)))
        );
        assert_eq!(client.entities().len(), 1);
        assert_eq!(
            world.get::<Position>(ecs_entity),
            Some(&Position { x: 2.0, y: 0.0 })
        );
        assert_eq!(
            world
                .entity(ecs_entity)
                .get_ref::<Position>()
                .unwrap()
                .last_changed(),
            before
        );
        assert_eq!(world.get::<Health>(ecs_entity), Some(&Health { value: 97 }));
        assert_eq!(
            world.get::<Position>(unrelated),
            Some(&Position { x: 25.0, y: -1.0 })
        );
        assert_eq!(
            world
                .iter_entities()
                .filter(|entity| entity.contains::<Position>())
                .count(),
            2
        );
    }
    let mut changed = changed;
    changed.components.pop();
    let ack = client
        .receive(
            &mut world,
            &encode_packet(&snapshot(2, vec![changed]), &limits).unwrap(),
        )
        .unwrap();
    assert_eq!(ack.ack.message, NetMessage::Ack(NetTick(2)));
    assert_eq!(
        ack.delta.updated,
        [client.entities().key(ecs_entity).unwrap()]
    );
    assert_eq!(
        client.entities().iter().collect::<Vec<_>>(),
        [(client.entities().key(ecs_entity).unwrap(), ecs_entity)]
    );
    assert_eq!(client.entities().key(ecs_entity).unwrap().id, ENTITY);
    assert_eq!(world.get::<Position>(ecs_entity).unwrap().x, 7.0);
    assert!(world.get::<Label>(ecs_entity).is_none());
}

#[cfg(feature = "ecs")]
#[test]
fn ecs_replication_prunes_required_components_on_spawn_delta_and_replacement() {
    use nara_ecs::{Component, Entity, World};
    use nara_net::replication::EcsClientReplicator;

    #[derive(Component, Default)]
    struct ClientOnly;

    #[derive(Component, Schema)]
    #[require(Health, ClientOnly)]
    #[schema(id = "test.NeedsHealth", version = 1)]
    struct NeedsHealth {
        value: u32,
    }

    let mut registry = ReplicationRegistry::default();
    registry.register_ecs::<Health>().unwrap();
    registry.register_ecs::<NeedsHealth>().unwrap();
    let registry = Arc::new(registry);
    let limits = NetDecodeLimits::default();
    let mut server = ServerReplicator::new(SESSION, registry.clone(), limits, history(4));
    let mut client = EcsClientReplicator::new(SESSION, registry.clone(), limits, history(4));
    server.connect(CLIENT, &client.handshake()).unwrap();
    client.accept_handshake(&server.handshake()).unwrap();
    let mut world = World::new();
    let mut previous: Option<Entity> = None;
    for (tick, generation, has_a, has_b) in [
        (1, 1, true, false),
        (2, 1, false, false),
        (3, 1, true, false),
        (4, 1, true, true),
        (5, 1, true, false),
        (6, 2, true, false),
        (7, 2, true, false),
    ] {
        let mut components = Vec::new();
        if has_a {
            components.push(registry.encode(&NeedsHealth { value: 14 }).unwrap());
        }
        if has_b {
            components.push(registry.encode(&Health { value: 27 }).unwrap());
        }
        let row = ReplicationEntity {
            state: NetEntitySnapshot {
                entity: NetEntityKey {
                    id: ENTITY,
                    generation: NetGeneration(generation),
                },
                components,
            },
            position: None,
        };
        if tick == 7 {
            world
                .entity_mut(previous.unwrap())
                .insert(Health::default());
        }
        let packet = server
            .replicate(CLIENT, NetTick(tick), &[row], &InterestFilter::Always)
            .unwrap();
        assert_eq!(matches!(packet.message, NetMessage::Delta(_)), tick > 1);
        let ack = client.apply(&mut world, &packet).unwrap().ack;
        server.apply_ack(CLIENT, &ack).unwrap();
        let (entity, applied_generation) = client.entities().get(ENTITY).unwrap();
        assert_eq!(applied_generation, NetGeneration(generation));
        if let Some(previous) = previous {
            assert_eq!(entity == previous, tick != 6);
            if tick == 6 {
                assert!(!world.entities().contains_spawned(previous));
            }
        }
        assert_eq!(
            world.get::<NeedsHealth>(entity).map(|a| a.value),
            has_a.then_some(14)
        );
        assert_eq!(
            world.get::<Health>(entity).map(|b| b.value),
            has_b.then_some(27)
        );
        assert!(world.get::<ClientOnly>(entity).is_some());
        previous = Some(entity);
    }
}

#[test]
fn a_delta_must_leave_a_recoverable_snapshot_after_loss_of_the_only_baseline() {
    let registry = Arc::new(registry());
    let generous = NetDecodeLimits::default();
    let interest = InterestFilter::Always;
    let mut baseline = entity(&registry, 1, 0.0, 10, true);
    baseline.state.components[2] = registry
        .encode(&Label {
            name: "a".repeat(256),
        })
        .unwrap();
    let mut wide = ServerReplicator::new(SESSION, registry.clone(), generous, history(1));
    let mut client = ClientReplicator::new(SESSION, registry.clone(), generous, history(1));
    client.accept_handshake(&wide.handshake()).unwrap();
    wide.connect(CLIENT, &client.handshake()).unwrap();
    let snapshot = wide
        .replicate(
            CLIENT,
            NetTick(1),
            std::slice::from_ref(&baseline),
            &interest,
        )
        .unwrap();
    let largest_tick_snapshot = NetPacket {
        session_id: SESSION,
        message: NetMessage::Snapshot(NetSnapshot {
            server_tick: NetTick(u64::MAX),
            entities: vec![baseline.state.clone()],
        }),
    };
    let limits = NetDecodeLimits {
        max_packet_bytes: encode_packet(&largest_tick_snapshot, &generous)
            .unwrap()
            .len(),
        ..generous
    };
    let mut server = ServerReplicator::new(SESSION, registry.clone(), limits, history(1));
    let mut client = ClientReplicator::new(SESSION, registry.clone(), limits, history(1));
    client.accept_handshake(&server.handshake()).unwrap();
    server.connect(CLIENT, &client.handshake()).unwrap();
    let first = server
        .replicate(
            CLIENT,
            NetTick(1),
            std::slice::from_ref(&baseline),
            &interest,
        )
        .unwrap();
    assert_eq!(first, snapshot);
    let ack = client.apply(&first).unwrap().ack;
    wide.apply_ack(CLIENT, &ack).unwrap();
    server.apply_ack(CLIENT, &ack).unwrap();

    let mut added = entity(&registry, 1, 0.5, 20, true);
    added.state.entity.id = NetEntityId(9);
    let too_large = [baseline.clone(), added];
    let lost = wide
        .replicate(CLIENT, NetTick(2), &too_large, &interest)
        .unwrap();
    assert!(matches!(lost.message, NetMessage::Delta(_)));
    assert!(encode_packet(&lost, &limits).is_ok());
    assert!(matches!(
        wide.replicate(CLIENT, NetTick(3), &too_large, &interest)
            .unwrap()
            .message,
        NetMessage::Snapshot(_)
    ));
    assert!(
        matches!(server.replicate(CLIENT, NetTick(2), &too_large, &interest),
        Err(NetError::BudgetExceeded { kind: "packet bytes", actual, limit }) if actual > limit)
    );

    let repaired = [baseline];
    let lost = server
        .replicate(CLIENT, NetTick(2), &repaired, &interest)
        .unwrap();
    assert!(matches!(lost.message, NetMessage::Delta(_)));
    let recovery = server
        .replicate(CLIENT, NetTick(3), &repaired, &interest)
        .unwrap();
    assert!(matches!(recovery.message, NetMessage::Snapshot(_)));
    let applied = client
        .receive(&encode_packet(&recovery, &limits).unwrap())
        .unwrap();
    assert_eq!(applied.ack.message, NetMessage::Ack(NetTick(3)));
    assert_eq!(applied.delta, ReplicationDeltaSummary::default());
}

#[test]
fn recovery_reserves_the_full_tick_varint_before_crossing_postcard_boundaries() {
    let registry = Arc::new(registry());
    let row = entity(&registry, 1, 0.0, 10, true);
    let rows = std::slice::from_ref(&row);
    let generous = NetDecodeLimits::default();
    let snapshot_size = |tick| {
        encode_packet(
            &NetPacket {
                session_id: SESSION,
                message: NetMessage::Snapshot(NetSnapshot {
                    server_tick: NetTick(tick),
                    entities: vec![row.state.clone()],
                }),
            },
            &generous,
        )
        .unwrap()
        .len()
    };
    let recovery_bytes = snapshot_size(u64::MAX);
    for boundary in [127, 16_383] {
        let narrow = NetDecodeLimits {
            max_packet_bytes: snapshot_size(boundary),
            ..generous
        };
        let mut server = ServerReplicator::new(SESSION, registry.clone(), narrow, history(1));
        server.connect(CLIENT, &server.handshake()).unwrap();
        assert!(matches!(
            server.replicate(CLIENT, NetTick(boundary), rows, &InterestFilter::Always),
            Err(NetError::BudgetExceeded { kind: "packet bytes", actual, limit })
                if actual == recovery_bytes && limit == narrow.max_packet_bytes
        ));
        assert!(
            server
                .replicate(CLIENT, NetTick(boundary), &[], &InterestFilter::Always)
                .is_ok()
        );

        let limits = NetDecodeLimits {
            max_packet_bytes: recovery_bytes,
            ..generous
        };
        let mut server = ServerReplicator::new(SESSION, registry.clone(), limits, history(1));
        let mut client = ClientReplicator::new(SESSION, registry.clone(), limits, history(1));
        server.connect(CLIENT, &client.handshake()).unwrap();
        client.accept_handshake(&server.handshake()).unwrap();
        let baseline = server
            .replicate(CLIENT, NetTick(boundary - 1), rows, &InterestFilter::Always)
            .unwrap();
        server
            .apply_ack(CLIENT, &client.apply(&baseline).unwrap().ack)
            .unwrap();
        let lost = server
            .replicate(CLIENT, NetTick(boundary), rows, &InterestFilter::Always)
            .unwrap();
        assert!(matches!(lost.message, NetMessage::Delta(_)));
        for tick in [boundary + 1, u64::MAX] {
            let recovery = server
                .replicate(CLIENT, NetTick(tick), rows, &InterestFilter::Always)
                .unwrap();
            assert!(matches!(recovery.message, NetMessage::Snapshot(_)));
            let bytes = encode_packet(&recovery, &limits).unwrap();
            assert_eq!(bytes.len(), snapshot_size(tick));
            client.receive(&bytes).unwrap();
        }
    }
}

#[test]
fn client_summary_compares_with_the_current_view_including_generation_changes() {
    let registry = Arc::new(registry());
    let limits = NetDecodeLimits::default();
    let mut server = ServerReplicator::new(SESSION, registry.clone(), limits, history(4));
    let mut client = ClientReplicator::new(SESSION, registry.clone(), limits, history(4));
    client.accept_handshake(&server.handshake()).unwrap();
    server.connect(CLIENT, &client.handshake()).unwrap();
    let original = entity(&registry, 1, 1.0, 10, true);
    let key = original.state.entity;
    let first = server
        .replicate(
            CLIENT,
            NetTick(1),
            std::slice::from_ref(&original),
            &InterestFilter::Always,
        )
        .unwrap();
    let applied = client.apply(&first).unwrap();
    assert_eq!(applied.delta.spawned, [key]);
    server.apply_ack(CLIENT, &applied.ack).unwrap();
    let mut temporary = entity(&registry, 1, 0.0, 10, true);
    temporary.state.entity.id = NetEntityId(9);
    let temporary_key = temporary.state.entity;
    let changed = entity(&registry, 1, 2.0, 10, true);
    let second = server
        .replicate(
            CLIENT,
            NetTick(2),
            &[changed, temporary],
            &InterestFilter::Always,
        )
        .unwrap();
    let applied = client.apply(&second).unwrap();
    assert_eq!(applied.delta.spawned, [temporary_key]);
    assert_eq!(applied.delta.updated, [key]);
    assert_eq!(client.entities().collect::<Vec<_>>(), [key, temporary_key]);

    let third = server
        .replicate(CLIENT, NetTick(3), &[original], &InterestFilter::Always)
        .unwrap();
    let NetMessage::Delta(delta) = &third.message else {
        panic!("expected a delta against tick 1")
    };
    assert!(delta.updates.is_empty() && delta.despawns.is_empty());
    assert_eq!(
        client.apply(&third).unwrap().delta,
        ReplicationDeltaSummary {
            spawned: vec![],
            updated: vec![key],
            despawned: vec![temporary_key],
        }
    );

    let replacement = entity(&registry, 2, 1.0, 10, true);
    let replacement_key = replacement.state.entity;
    let fourth = server
        .replicate(CLIENT, NetTick(4), &[replacement], &InterestFilter::Always)
        .unwrap();
    assert_eq!(
        client.apply(&fourth).unwrap().delta,
        ReplicationDeltaSummary {
            spawned: vec![replacement_key],
            updated: vec![],
            despawned: vec![key],
        }
    );
    assert_eq!(client.entities().collect::<Vec<_>>(), [replacement_key]);
}

#[test]
fn wide_float_ranges_keep_exact_endpoints_and_reject_out_of_range_samples() {
    let (min, max, steps) = (-1e20_f32, 1.0_f32, 256);
    assert_eq!(quantize_f32(min, min, max, steps).unwrap(), 0);
    assert_eq!(quantize_f32(max, min, max, steps).unwrap(), steps);
    assert!(quantize_f32(max.next_up(), min, max, steps).is_err());
    assert!(quantize_f32(min.next_down(), min, max, steps).is_err());
    assert_eq!(dequantize_f32(0, min, max, steps).unwrap(), min);
    assert_eq!(dequantize_f32(steps, min, max, steps).unwrap(), max);
    assert_eq!(min.interpolate(&max, 0.0), min);
    assert_eq!(min.interpolate(&max, 1.0), max);
    assert_eq!(max.interpolate(&min, 1.0), min);
    assert_eq!(
        Vec2::splat(min).interpolate(&Vec2::splat(max), 1.0),
        Vec2::splat(max)
    );
    assert_eq!((-f64::MAX).interpolate(&f64::MAX, 0.5), 0.0);
    let mut buffer = InterpolationBuffer::new(history(2), 0.0, 0.0).unwrap();
    buffer.push(NetTick(1), min);
    buffer.push(NetTick(2), max);
    assert_eq!(buffer.sample(2.0), Some(max));
    assert_eq!(buffer.sample(3.0), Some(max));
}

#[cfg(feature = "ecs")]
#[test]
fn rejected_tick_preserves_previous_table_and_allows_retry() {
    use nara_ecs::World;
    use nara_net::replication::{EcsServerReplicator, Replicated};

    let mut server = EcsServerReplicator::new(SESSION);
    server.register::<Health>().unwrap();
    server.connect(CLIENT, &server.handshake()).unwrap();
    let mut world = World::new();
    let key = NetEntityKey {
        id: ENTITY,
        generation: NetGeneration(2),
    };
    let handle = world
        .spawn((Replicated::new(key), Health { value: 10 }))
        .id();
    server.prepare_tick(&mut world, NetTick(1)).unwrap();
    world.get_mut::<Health>(handle).unwrap().value = 9;
    world.get_mut::<Replicated>(handle).unwrap().key.generation = NetGeneration(1);
    assert!(matches!(
        server.prepare_tick(&mut world, NetTick(2)),
        Err(NetError::InvalidGeneration { id: ENTITY, .. })
    ));
    let expected = |tick, value| {
        NetMessage::Snapshot(NetSnapshot {
            server_tick: NetTick(tick),
            entities: vec![NetEntitySnapshot {
                entity: key,
                components: vec![server.registry().encode(&Health { value }).unwrap()],
            }],
        })
    };
    let first = expected(1, 10);
    let second = expected(2, 9);
    assert_eq!(server.build_for_client(CLIENT).unwrap().message, first);
    world.get_mut::<Replicated>(handle).unwrap().key = key;
    server.prepare_tick(&mut world, NetTick(2)).unwrap();
    assert_eq!(server.build_for_client(CLIENT).unwrap().message, second);
}

#[cfg(feature = "ecs")]
#[test]
fn prepared_packets_match_individual_encodings_across_interest_and_ack_baselines() {
    use nara_ecs::World;
    use nara_net::replication::{EcsServerReplicator, Replicated};
    let mut ecs = EcsServerReplicator::new(SESSION);
    ecs.register::<Health>().unwrap();
    ecs.register::<Position>().unwrap();
    let mut registry = ReplicationRegistry::default();
    registry.register::<Position>().unwrap();
    registry.register::<Health>().unwrap();
    let registry = Arc::new(registry);
    let limits = NetDecodeLimits::default();
    let mut individual = ServerReplicator::new(SESSION, registry.clone(), limits, history(32));
    let mut prepared = ServerReplicator::new(SESSION, registry.clone(), limits, history(32));
    let mut world = World::new();
    let mut handles = Vec::new();
    for id in 1..=3 {
        let marker = Replicated {
            key: NetEntityKey {
                id: NetEntityId(id),
                generation: NetGeneration(1),
            },
            position: Some(ReplicationPosition::TwoDimensional(Vec2::X * id as f32)),
        };
        handles.push(
            world
                .spawn((
                    marker,
                    Position {
                        x: id as f32,
                        y: -0.0,
                    },
                    Health { value: 100 },
                ))
                .id(),
        );
    }
    for id in 1..=16 {
        let peer = registry.handshake(SESSION);
        ecs.connect(NetClientId(id), &peer).unwrap();
        individual.connect(NetClientId(id), &peer).unwrap();
        prepared.connect(NetClientId(id), &peer).unwrap();
    }
    for tick in 1..=4 {
        world.get_mut::<Health>(handles[0]).unwrap().value -= 1;
        if tick == 3 {
            world.entity_mut(handles[1]).remove::<Health>();
        }
        let rows = handles
            .iter()
            .map(|&e| {
                let marker = world.get::<Replicated>(e).unwrap();
                let mut components =
                    vec![registry.encode(world.get::<Position>(e).unwrap()).unwrap()];
                if let Some(h) = world.get::<Health>(e) {
                    components.push(registry.encode(h).unwrap());
                }
                ReplicationEntity {
                    state: NetEntitySnapshot {
                        entity: marker.key,
                        components,
                    },
                    position: marker.position,
                }
            })
            .collect::<Vec<_>>();
        ecs.prepare_tick(&mut world, NetTick(tick)).unwrap();
        prepared.prepare_tick(NetTick(tick), &rows).unwrap();
        for id in 1..=16 {
            let client = NetClientId(id);
            let filter = InterestFilter::Radius2d {
                origin: Vec2::ZERO,
                radius: ((id + tick as u32) % 4) as f32,
            };
            let expected = individual
                .replicate(client, NetTick(tick), &rows, &filter)
                .unwrap();
            for packet in [
                prepared.build_for_client(client, &filter).unwrap(),
                ecs.build_filtered(client, &filter).unwrap(),
            ] {
                assert_eq!(
                    encode_packet(&packet, &limits).unwrap(),
                    encode_packet(&expected, &limits).unwrap()
                );
            }
            if tick == 1 || id % 2 == 0 {
                let ack = NetPacket {
                    session_id: SESSION,
                    message: NetMessage::Ack(NetTick(tick)),
                };
                ecs.apply_ack(client, &ack).unwrap();
                individual.apply_ack(client, &ack).unwrap();
                prepared.apply_ack(client, &ack).unwrap();
            }
        }
    }
}

#[cfg(feature = "ecs")]
#[test]
fn correction_keeps_unaffected_predictions_and_local_children() {
    use nara_ecs::{ChildOf, World};
    use nara_net::replication::EcsClientReplicator;
    let mut registry = ReplicationRegistry::default();
    registry.register_ecs::<Health>().unwrap();
    registry.register_ecs::<Position>().unwrap();
    let registry = Arc::new(registry);
    let mut world = World::new();
    let mut client = EcsClientReplicator::new(
        SESSION,
        registry.clone(),
        NetDecodeLimits::default(),
        history(4),
    );
    client
        .accept_handshake(&registry.handshake(SESSION))
        .unwrap();
    let snapshot = |tick, ids: &[u64]| NetPacket {
        session_id: SESSION,
        message: NetMessage::Snapshot(NetSnapshot {
            server_tick: NetTick(tick),
            entities: ids
                .iter()
                .map(|&id| NetEntitySnapshot {
                    entity: NetEntityKey {
                        id: NetEntityId(id),
                        generation: NetGeneration(1),
                    },
                    components: vec![
                        registry
                            .encode(&Position {
                                x: if id == 1 { tick as f32 } else { 0. },
                                y: 0.,
                            })
                            .unwrap(),
                    ],
                })
                .collect(),
        }),
    };
    client.apply(&mut world, &snapshot(1, &[1, 2])).unwrap();
    let parent = client.entities().get(NetEntityId(1)).unwrap().0;
    let other = client.entities().get(NetEntityId(2)).unwrap().0;
    world.entity_mut(other).insert(Health { value: 9 });
    let cosmetic = world.spawn((ChildOf(parent), Health { value: 7 })).id();
    #[cfg(feature = "rollback")]
    {
        use nara_scene_data::spatial::{
            GlobalTransform2d, GlobalTransform3d, Transform2d, Transform3d,
        };
        let local_2d = Transform2d::from_xy(2., 0.);
        world.entity_mut(cosmetic).insert((
            local_2d,
            GlobalTransform2d::from_transform(
                Transform2d::from_xy(100., 0.).mul_transform(local_2d),
            ),
        ));
        let parent_pose = Transform3d::from_translation(nara_core::Vec3::X * 100.);
        let local = Transform3d::from_translation(nara_core::Vec3::X * 2.);
        world.entity_mut(parent).insert(parent_pose);
        world.entity_mut(cosmetic).insert((
            local,
            GlobalTransform3d::from_transform(parent_pose.mul_transform(local)),
        ));
    }
    client.apply(&mut world, &snapshot(2, &[1, 2])).unwrap();
    assert_eq!(world.get::<Position>(parent).unwrap().x, 2.);
    assert_eq!(world.get::<Health>(other).unwrap().value, 9);
    client.apply(&mut world, &snapshot(3, &[2])).unwrap();
    assert_eq!(world.get::<Health>(cosmetic).unwrap().value, 7);
    assert!(world.get::<ChildOf>(cosmetic).is_none());
    #[cfg(feature = "rollback")]
    assert_eq!(
        world
            .get::<nara_scene_data::spatial::Transform3d>(cosmetic)
            .unwrap()
            .translation,
        nara_core::Vec3::X * 102.
    );
    #[cfg(feature = "rollback")]
    assert_eq!(
        world
            .get::<nara_scene_data::spatial::Transform2d>(cosmetic)
            .unwrap()
            .translation,
        Vec2::X * 102.
    );
}

#[test]
fn reconnect_and_resync_require_fresh_client_baselines() {
    let registry = Arc::new(registry());
    let mut server = ServerReplicator::new(
        SESSION,
        registry.clone(),
        NetDecodeLimits::default(),
        history(4),
    );
    let peer = server.handshake();
    server.connect(CLIENT, &peer).unwrap();
    let rows = [entity(&registry, 1, 4., 10, true)];
    let ack = |tick| NetPacket {
        session_id: SESSION,
        message: NetMessage::Ack(NetTick(tick)),
    };
    server.prepare_tick(NetTick(100), &rows).unwrap();
    server
        .build_for_client(CLIENT, &InterestFilter::Always)
        .unwrap();
    server.disconnect(CLIENT);
    server.connect(CLIENT, &peer).unwrap();
    let filter = InterestFilter::Radius2d {
        origin: Vec2::ZERO,
        radius: 1.,
    };
    assert!(matches!(
        server.build_for_client(CLIENT, &filter),
        Err(NetError::StalePacket { .. })
    ));
    assert!(matches!(
        server.replicate(CLIENT, NetTick(100), &rows, &filter),
        Err(NetError::StalePacket { .. })
    ));
    for tick in [101, 102] {
        let packet = server
            .replicate(CLIENT, NetTick(tick), &rows, &filter)
            .unwrap();
        assert!(matches!(packet.message,NetMessage::Snapshot(s) if s.entities.is_empty()));
        assert!(matches!(
            server.apply_ack(CLIENT, &ack(100)),
            Err(NetError::MissingBaseline(_))
        ));
        assert_eq!(server.acknowledged(CLIENT), None);
    }
    server.apply_ack(CLIENT, &ack(102)).unwrap();
    assert!(matches!(
        server
            .replicate(CLIENT, NetTick(103), &rows, &filter)
            .unwrap()
            .message,
        NetMessage::Delta(_)
    ));
    server.request_resync(CLIENT).unwrap();
    assert_eq!(server.acknowledged(CLIENT), None);
    assert!(server.apply_ack(CLIENT, &ack(103)).is_err());
    assert!(matches!(
        server
            .replicate(CLIENT, NetTick(104), &rows, &filter)
            .unwrap()
            .message,
        NetMessage::Snapshot(_)
    ));
}
