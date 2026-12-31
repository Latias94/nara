use nara::{
    core::Vec2,
    net::{
        NetError,
        reelback::wire::{
            ComponentId, ComponentSchema, FieldDesc, FieldKind, ViewMask, decode_sim_f32,
            encode_sim_f32,
        },
        reelback_core::{
            ClientRoom, ClientRoomEvent, ClientTransport, CompletedTick, EntityKey,
            InMemoryServerDriver, NoopTelemetrySink, PriorityCandidate, ScopedEntityPhase,
            SequentialAuthHook, ServerRoom, SingleSessionClient, Timestamp, TransportDriver,
        },
        schema::{FieldChange, NetProjectionRegistry, ShadowUpdate},
    },
};

#[derive(Clone, Debug, Default, PartialEq)]
#[cfg_attr(feature = "net-ecs", derive(nara::ecs::Component))]
struct Pose(Vec2);

fn memory_pair() -> (InMemoryServerDriver, impl ClientTransport) {
    let server = InMemoryServerDriver::new(Default::default(), SequentialAuthHook::default());
    let client = server.connect_local_client(vec![]);
    (server, client)
}

fn virtual_clock() -> impl Iterator<Item = Timestamp> {
    (1..=32).map(|tick| Timestamp::from_millis(tick * 16))
}

// Wait for both the reliable spawn ACK and the state baseline ACK before reading the projection.
fn exchange(
    server: &mut ServerRoom,
    driver: impl ClientTransport,
    key: EntityKey,
    component: ComponentId,
    clock: impl Iterator<Item = Timestamp>,
) -> (u64, Vec<u32>) {
    let mut client = ClientRoom::new(driver, server.schemas().clone(), Default::default());
    let mut spawned = None;
    let mut confirmed = false;
    for (tick, now) in (1..).zip(clock) {
        let _ = server.poll(now, Default::default(), &mut vec![]);
        server
            .broadcast_tick(
                CompletedTick(tick),
                now,
                |_, _, visible, candidates| {
                    visible.push((key, ViewMask::ALL));
                    candidates.push(PriorityCandidate {
                        entity: key,
                        component,
                        view: ViewMask::ALL,
                        base_relevance: 1500,
                        spawn_gen: 0,
                    });
                },
                &mut NoopTelemetrySink,
            )
            .unwrap();
        let mut events = vec![];
        let _ = client.poll(now, Default::default(), &mut events);
        for event in events {
            match event {
                ClientRoomEvent::Connected { .. } => client.signal_in_game().unwrap(),
                ClientRoomEvent::InGameConfirmed => confirmed = true,
                ClientRoomEvent::EntitySpawned {
                    entity,
                    stamp,
                    view,
                    ..
                } => {
                    assert_eq!((entity, view), (key, ViewMask::ALL));
                    assert_eq!(spawned.replace(stamp.spawn_gen), None);
                }
                ClientRoomEvent::Disconnected { reason } => {
                    panic!("disconnected during replication: {reason:?}")
                }
                _ => {}
            }
        }
        let Some((session, _)) = server.in_game_peers().next() else {
            continue;
        };
        if let Some(ScopedEntityPhase::Active { spawn_gen, .. }) =
            server.peer_scope(session).unwrap().phase(key)
            && let Some(baseline) = server
                .peer_replication(session)
                .unwrap()
                .baseline(key, component)
        {
            assert!(confirmed);
            assert_eq!(spawned, Some(spawn_gen));
            assert_eq!(baseline.acked_view_mask, ViewMask::ALL);
            assert_eq!(client.spawned_entity_count(), 1);
            return (
                spawn_gen,
                client
                    .latest_component_words(key, component)
                    .unwrap()
                    .to_vec(),
            );
        }
    }
    panic!(
        "room did not acknowledge the pose before the deadline, confirmed={confirmed}, spawn={spawned:?}"
    );
}

fn verify_pose(
    server_driver: impl TransportDriver + 'static,
    client: impl ClientTransport,
    clock: impl Iterator<Item = Timestamp>,
) {
    static FIELDS: [FieldDesc; 2] = [
        FieldDesc::new("x", FieldKind::SimF32),
        FieldDesc::new("y", FieldKind::SimF32),
    ];
    let mut registry = NetProjectionRegistry::default();
    let id = registry
        .register::<Pose>(
            ComponentSchema::new("test.NetPose", 1, &FIELDS).unwrap(),
            ViewMask::ALL,
        )
        .unwrap();
    let mut server = ServerRoom::new(registry.table().clone(), Default::default());
    server.mount_driver(server_driver);
    let key = EntityKey::try_from_raw(7, 1).unwrap();
    let expected = Vec2::new(-2.0, 4.0);
    let words = expected.to_array().map(|v| encode_sim_f32(v).unwrap());
    server
        .upsert_component(key, id, CompletedTick(1), &words, false)
        .unwrap();
    let (_, received) = exchange(&mut server, client, key, id, clock);
    let mut pose = Pose::default();
    registry
        .apply_shadow_for_view(
            id,
            &mut pose,
            ShadowUpdate {
                previous: ViewMask::NONE,
                authorized: ViewMask::ALL,
                delivered: ViewMask::ALL,
                words: &received,
            },
            |pose, axis, change| {
                let FieldChange::Set([word]) = change else {
                    return Err(NetError::Malformed("missing pose coordinate"));
                };
                pose.0[axis] = decode_sim_f32(*word).map_err(|_| NetError::NonFinite)?;
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(pose.0, expected);
}

#[test]
fn plain_schema_replication_uses_only_the_facade() {
    let (server, client) = memory_pair();
    verify_pose(server, client, virtual_clock());
}

#[cfg(feature = "net-simnet")]
#[test]
fn simnet_replication_uses_only_the_facade() {
    use nara::net::reelback::simnet::{LinkProfile, SimNetwork};
    let network = SimNetwork::new(112);
    let server = network.create_endpoint();
    let client = network.create_endpoint();
    let (_, id) = network
        .try_connect_pair(&server, &client, LinkProfile::lan(), LinkProfile::lan())
        .unwrap();
    verify_pose(
        server,
        SingleSessionClient::new(client, id),
        virtual_clock(),
    );
}

#[cfg(all(feature = "net-udp", not(target_family = "wasm")))]
#[test]
fn authenticated_udp_replication_uses_only_the_facade() {
    use nara::net::{
        drivers::{NaraUdpClient, NaraUdpServer, UdpPsk, UdpServerKeypair},
        reelback_core::PeerId,
    };
    use std::time::{Duration, Instant};
    let psk = || UdpPsk::new([42; 32]);
    let server = NaraUdpServer::bind(
        (std::net::Ipv4Addr::LOCALHOST, 0),
        UdpServerKeypair::generate().unwrap(),
        psk(),
        |ticket: &[u8]| {
            if ticket == b"pose" {
                Ok(PeerId(1))
            } else {
                Err(1)
            }
        },
        Default::default(),
        Timestamp(0),
        Default::default(),
    )
    .unwrap();
    let client = NaraUdpClient::connect(
        server.local_addr().unwrap(),
        server.public_key(),
        psk(),
        b"pose".to_vec(),
        Default::default(),
        Timestamp(0),
        Default::default(),
    )
    .unwrap();
    let start = Instant::now();
    let clock = std::iter::from_fn(|| {
        std::thread::sleep(Duration::from_millis(1));
        let elapsed = start.elapsed();
        (elapsed < Duration::from_secs(5))
            .then(|| Timestamp::from_micros(elapsed.as_micros() as u64))
    });
    let id = client.session_id();
    verify_pose(server, SingleSessionClient::new(client, id), clock);
}

#[cfg(feature = "net-ecs")]
#[test]
fn ecs_replication_uses_only_the_facade() {
    use nara::{
        ecs::World,
        net::{
            reelback_core::{ScopeEpochTracker, ScopeId},
            rooms::AuthorityCutV1,
            schema::{EcsProjections, ProjectionSource, ReplicaScope},
        },
    };
    use std::sync::Arc;
    static FIELDS: [FieldDesc; 3] = [
        FieldDesc::new("present", FieldKind::Bool),
        FieldDesc::new("x", FieldKind::SimF32),
        FieldDesc::new("y", FieldKind::SimF32),
    ];
    let mut projections = EcsProjections::default();
    let id = projections
        .bind::<Pose>(
            ComponentSchema::new("test.EcsPose", 1, &FIELDS).unwrap(),
            |pose, words| {
                for (word, value) in words.iter_mut().zip(pose.0.to_array()) {
                    *word = encode_sim_f32(value).map_err(|_| NetError::NonFinite)?;
                }
                Ok(())
            },
            |words| {
                let axis = |word| decode_sim_f32(word).map_err(|_| NetError::NonFinite);
                Ok(Pose(Vec2::new(axis(words[0])?, axis(words[1])?)))
            },
        )
        .unwrap();
    let projections = Arc::new(projections);
    let (driver, client) = memory_pair();
    let mut server = ServerRoom::new(projections.table().clone(), Default::default());
    server.mount_driver(driver);
    let mut source = ProjectionSource::default();
    let key = EntityKey::try_from_raw(7, 1).unwrap();
    let mut host = World::new();
    let expected = Vec2::new(3.0, -5.0);
    let actor = host.spawn(Pose(expected)).id();
    source
        .publish(
            &host,
            &projections,
            &mut server,
            CompletedTick(1),
            [(key, actor)],
            1200,
        )
        .unwrap();
    let (generation, words) = exchange(&mut server, client, key, id, virtual_clock());
    let scope = ScopeId::DEFAULT;
    let epochs = ScopeEpochTracker::new();
    let mut replica = ReplicaScope::new(projections.clone(), scope, false);
    let mut world = World::new();
    let cut = source.cut(&server, scope, 0, [(key, generation)]).unwrap();
    assert_eq!(cut.entries[0].words, words);
    let decoded = AuthorityCutV1::decode(&cut.encode().unwrap()).unwrap();
    assert_eq!(
        replica
            .apply(&mut world, &[decoded], &epochs)
            .unwrap()
            .spawned,
        [key]
    );
    let entity = replica.entity(key).unwrap();
    assert_eq!(replica.key(entity), Some(key));
    assert_eq!(world.get::<Pose>(entity).unwrap().0, expected);
    source
        .publish(&host, &projections, &mut server, CompletedTick(2), [], 1200)
        .unwrap();
    let empty = source.cut(&server, scope, 0, []).unwrap();
    assert_eq!(
        replica
            .apply(&mut world, &[empty], &epochs)
            .unwrap()
            .despawned,
        [key]
    );
    assert_eq!(replica.iter().len(), 0);
    assert!(world.get_entity(entity).is_err());
}
