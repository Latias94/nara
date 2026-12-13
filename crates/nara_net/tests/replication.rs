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
        ClientReplicator, InterestFilter, InterpolationBuffer, NetEntityKey, NetEntitySnapshot,
        NetSnapshot, ReplicationEntity, ReplicationPosition, ReplicationRegistry,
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

#[derive(Clone, Debug, PartialEq, Schema)]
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
        let ack = client.receive(&received).unwrap();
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
    assert_eq!(ack.message, NetMessage::Ack(NetTick(2)));
    assert_eq!(client.entities().key(ecs_entity).unwrap().id, ENTITY);
    assert_eq!(world.get::<Position>(ecs_entity).unwrap().x, 7.0);
    assert!(world.get::<Label>(ecs_entity).is_none());
}
