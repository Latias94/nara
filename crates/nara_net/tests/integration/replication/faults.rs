use super::*;
use nara_net::rooms::AuthorityServerHost;
use reelback::simnet::{LinkProfile, SimNetwork};
use reelback_core::{
    ClientRoom, ClientRoomEvent, Lane, NoopTelemetrySink, OutboundMessage, PollBudget,
    PriorityCandidate, ServerRoomEvent, SpatialGridConfig, SpatialGridInterest, SpatialPos,
    Timestamp, TransportDriver, TransportEvent,
};
use std::collections::BTreeSet;
fn profile() -> LinkProfile {
    LinkProfile {
        one_way_latency_us: 3000,
        jitter_us: 2000,
        random_loss_ppm: 240000,
        reorder_ppm: 650000,
        reorder_extra_delay_us: 35000,
        duplicate_ppm: 750000,
        ..LinkProfile::lan()
    }
}

#[test]
fn simulated_link_replicates_deltas_interest_and_generations_through_packet_faults() {
    let net = SimNetwork::new(0x9281);
    let tx = net.create_endpoint();
    let rx = net.create_endpoint();
    let (_, client_session) = net
        .try_connect_pair(&tx, &rx, profile(), profile())
        .unwrap();
    let mut table = SchemaTable::new();
    let component = table.register(health()).unwrap();
    let local = manifest(&table, &InternedStringTable::new(1, 32));
    let mut server = ServerRoom::new(table.clone(), Default::default());
    server.mount_driver(tx);
    let grid = SpatialGridInterest::new(SpatialGridConfig {
        cell_size: 8,
        max_entities: 4,
        max_query_cells: 512,
    })
    .unwrap();
    let mut host = AuthorityServerHost::new(server, grid, 16, 16, local.clone()).unwrap();
    let mut client = ClientRoom::new(
        reelback_core::SingleSessionClient::new(rx, client_session),
        table,
        Default::default(),
    );
    let old = key(8, 1);
    let replacement = key(8, 2);
    let mut admitted = false;
    let mut spawns = vec![];
    let mut exits = vec![];
    let mut saw_delta = false;
    let mut saw_repair = false;
    let mut saw_removal = false;
    let mut last_rev = 0;
    let mut initial_rev = None;
    let mut seen = vec![];
    for t in 0..360 {
        let tick = CompletedTick(t);
        let now = Timestamp::from_millis(t * 16);
        let mut se = vec![];
        let mut ce = vec![];
        let _ = host.poll(tick, now, PollBudget::default(), &mut se);
        for event in se {
            if let ServerRoomEvent::AppMessageReceived {
                session, payload, ..
            } = event
            {
                let mut incompatible = local.clone();
                incompatible.seed += 1;
                assert!(
                    host.admit(session, &incompatible.encode().unwrap())
                        .is_err()
                );
                host.admit(session, &payload).unwrap();
            }
        }
        let _ = client.poll(now, PollBudget::default(), &mut ce);
        for event in ce {
            match event {
                ClientRoomEvent::Connected { .. } => {
                    assert!(
                        client
                            .send_app_message(Lane::ReliableOrdered, b"early")
                            .is_err()
                    );
                    client.signal_in_game().unwrap();
                }
                ClientRoomEvent::InGameConfirmed => client
                    .send_app_message(Lane::ReliableOrdered, &local.encode().unwrap())
                    .unwrap(),
                ClientRoomEvent::AppMessageReceived { payload, .. } => {
                    local
                        .verify_compatible(&HostManifest::decode(&payload).unwrap())
                        .unwrap();
                    admitted = true;
                }
                ClientRoomEvent::EntitySpawned { entity, stamp, .. } => {
                    spawns.push((entity, stamp.spawn_gen));
                    last_rev = 0;
                }
                ClientRoomEvent::EntityDespawned { entity, .. } => exits.push(entity),
                ClientRoomEvent::ComponentUpdated {
                    entity,
                    rev,
                    words,
                    encoding,
                    ..
                } => {
                    assert!(admitted);
                    assert!(rev >= last_rev);
                    last_rev = rev;
                    initial_rev.get_or_insert(rev);
                    assert_eq!(spawns.last().unwrap().0, entity);
                    saw_delta |= encoding != StateEncoding::Full;
                    saw_repair |= t > 145 && t < 185 && encoding == StateEncoding::Full;
                    saw_removal |= words == [0, 0];
                    seen.push(entity);
                }
                ClientRoomEvent::Disconnected { reason } => {
                    panic!("unexpected disconnect {reason:?}")
                }
                _ => {}
            }
        }
        if t == 145 {
            // Exercise actual ring eviction before requesting a full repair.
            assert!(
                client
                    .component_words_at_rev(old, component, initial_rev.unwrap())
                    .is_none()
            );
            assert!(
                client
                    .component_words_at_rev(old, component, last_rev)
                    .is_some()
            );
            assert!(client.request_baseline_resync(old, component));
        }
        if t == 260 {
            host.grid.remove_entity(old);
            host.room.despawn_entity(old);
        }
        if admitted && !(260..280).contains(&t) {
            let k = if t < 260 { old } else { replacement };
            let x = if (185..205).contains(&t) { 200 } else { 4 };
            host.grid.upsert_entity(k, SpatialPos::xz(x, 0)).unwrap();
            let words = if (230..255).contains(&t) {
                [0, 0]
            } else {
                [1, 400 - t.min(320) as u32]
            };
            host.room
                .upsert_component(k, component, tick, &words, false)
                .unwrap();
        }
        host.broadcast(
            tick,
            now,
            |_| SpatialPos::default(),
            |_, hits, visible, candidates| {
                for &(entity, _) in hits {
                    visible.push((entity, ViewMask::ALL));
                    candidates.push(PriorityCandidate {
                        entity,
                        component,
                        view: ViewMask::ALL,
                        base_relevance: 1500,
                        spawn_gen: 0,
                    });
                }
                Ok(())
            },
            &mut NoopTelemetrySink,
        )
        .unwrap();
    }
    assert_eq!(
        spawns.iter().map(|s| s.0).collect::<Vec<_>>(),
        [old, old, replacement]
    );
    assert!(spawns[1].1 > spawns[0].1);
    assert_eq!(exits, [old, old]);
    assert!(saw_delta && saw_repair && saw_removal);
    assert!(seen.contains(&replacement));
    assert!(!client.is_entity_spawned(old));
    assert_eq!(
        client.latest_component_words(replacement, component),
        Some(&[1, 80][..])
    );
}

#[test]
fn simnet_delivers_real_duplicates_reordering_loss_and_ordered_recovery() {
    let net = SimNetwork::new(0x9281);
    let mut a = net.create_endpoint();
    let mut b = net.create_endpoint();
    let (sid, _) = net.try_connect_pair(&a, &b, profile(), profile()).unwrap();
    let _ = a.poll(Timestamp::ZERO, &mut vec![], PollBudget::default());
    let _ = b.poll(Timestamp::ZERO, &mut vec![], PollBudget::default());
    let mut received = BTreeSet::new();
    let mut late = 0;
    let mut duplicates = 0;
    let mut last = 0;
    let mut reliable = vec![];
    for i in 1..=160u8 {
        let now = Timestamp::from_millis(i.into());
        if i <= 100 {
            a.try_send(sid, OutboundMessage::fast_snapshot(vec![i], None), now)
                .unwrap();
        }
        if (101..=105).contains(&i) {
            a.try_send(sid, OutboundMessage::reliable_ordered(vec![i]), now)
                .unwrap();
        }
        a.flush(now);
        let mut events = vec![];
        let _ = b.poll(now, &mut events, PollBudget::default());
        for event in events {
            if let TransportEvent::Message(m) = event {
                let seq = m.payload[0];
                if m.lane == Lane::ReliableOrdered {
                    reliable.push(seq);
                } else if !received.insert(seq) {
                    duplicates += 1;
                } else if seq < last {
                    late += 1;
                } else {
                    last = seq;
                }
            }
        }
    }
    assert!(received.len() < 100 && duplicates > 0 && late > 0);
    assert_eq!(reliable, [101, 102, 103, 104, 105]);
}
