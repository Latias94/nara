use super::{authority::Delivery, fixture::*, spatial::Transform};
use nara_ecs::Entity;
use nara_net::{
    participant::{AuthorityDomain, SettledHostEffect},
    reelback_core::*,
    rooms::{EntityOwnership, RelayClientHost, RelayServerHost, SettlementCoordinator},
};
use reelback_relay::{RelayConfig, RelayError};

pub fn run(
    mut sim: Sim,
    player: Entity,
    install: impl FnOnce(&mut SettlementCoordinator),
) -> Vec<SettledHostEffect> {
    let mut driver = InMemoryServerDriver::new(Default::default(), SequentialAuthHook::default());
    let mut peers = [0, 1, 2].map(|_| RelayClientHost::new(driver.connect_local_client(vec![]), 4));
    let mut relay = RelayServerHost::new(
        RelayConfig {
            guest_lease_duration_us: 2_000_000,
            ..Default::default()
        },
        PeerId(1),
    )
    .unwrap();
    let entity = key(PLAYER);
    let other = key(AGENT);
    let domain = |epoch| AuthorityDomain::RelayOwner { epoch };
    let mut delivery = Delivery::new(&mut sim, domain(1));
    let mut install = Some(install);
    let mut frozen = 0;
    let mut stale = false;
    let mut last = [0.; 3];
    // Negotiate both entities before the match. Only the player temporarily leaves the owner.
    for i in 0..10 {
        let now = Timestamp::from_millis(i * 16);
        let t = BeforeFrame(0);
        let _ = relay.tick(&mut driver, now, t, Default::default());
        for peer in &mut peers {
            peer.poll(now, t, Default::default()).unwrap();
        }
        if i == 5 {
            for e in [entity, other] {
                peers[0].register(e, [0.; 3]).unwrap();
            }
        }
    }
    peers[0].resume_settlement(1);
    for i in 0..TICKS {
        let now = Timestamp::from_millis((i + 10) * 16);
        let frame = BeforeFrame(i);
        if i == 180 {
            driver.disconnect(
                peers[0].client().driver().session_id(),
                DisconnectReason::LocalClose(0),
            );
        }
        let _ = relay.tick(&mut driver, now, frame, Default::default());
        let binding = relay.room.authority().lease(entity).unwrap().binding;
        let owner = relay.barrier().session_owner;
        let epoch = relay.barrier().topology_epoch;
        assert_eq!(
            relay.room.authority().lease(other).unwrap().binding.owner,
            owner
        );
        // Deliver the grant late to the old writer. Its old binding is still locally valid.
        if i == 61 {
            assert_eq!(binding.owner, PeerId(2));
            peers[0].send(entity, frame, last, b"stale").unwrap();
        }
        for rejection in relay.room.drain_rejects() {
            assert_eq!(i, 62);
            assert_eq!(rejection.peer, PeerId(1));
            assert!(matches!(
                rejection.error,
                RelayError::UnauthorizedPeer | RelayError::StaleAuthorityEpoch { .. }
            ));
            stale = true;
        }
        for peer in &mut peers {
            peer.poll(now, frame, Default::default()).unwrap();
        }
        if i == 60 {
            peers[1].request_lease(entity, 1).unwrap();
        }
        if i == 100 {
            peers[1].release(entity).unwrap();
            assert!(peers[1].send(entity, frame, last, b"released").is_err());
        }
        if i == 180 {
            assert!(relay.barrier().is_active());
            assert_eq!(owner, PeerId(2));
            assert_eq!(epoch, 2);
        }
        let frozen_now = relay.barrier().is_active();
        let leader = &mut peers[owner.0 as usize - 1];
        if frozen_now {
            frozen += 1;
        }
        if epoch == 2
            && !frozen_now
            && let Some(register) = install.take()
        {
            // Move the live simulation (including the off-branch ledger) and retain the
            // undelivered queue. The new epoch must inherit the previous watermark.
            let through = delivery.coordinator.delivered_through();
            assert_eq!(through, 180);
            let mut next = SettlementCoordinator::new(domain(2), through);
            register(&mut next);
            delivery.coordinator = next;
            leader.resume_settlement(epoch);
        }
        if !frozen_now {
            assert_eq!(leader.settlement_epoch(other), Some(u64::from(epoch)));
        }
        let permission = if frozen_now {
            None
        } else {
            leader.settlement_epoch(other).map(domain)
        };
        delivery.step(&mut sim, i, permission);
        last = world(&sim)
            .get::<Transform>(player)
            .unwrap()
            .translation
            .to_array();
        // Avoid racing a regular update against a lease request or release.
        // The sole stale packet is injected after the server grants the new lease.
        if !frozen_now && !matches!(i, 60 | 100) {
            let writer = binding.owner.0 as usize - 1;
            assert_eq!(peers[writer].ownership(entity), EntityOwnership::Local);
            assert_eq!(
                peers
                    .iter()
                    .filter(|p| p.ownership(entity) == EntityOwnership::Local)
                    .count(),
                1
            );
            peers[writer]
                .send(entity, frame, last, &(i + 1).to_le_bytes())
                .unwrap();
        }
    }
    assert!(stale && frozen > 0 && install.is_none());
    // Drop the last fast update before it reaches the relay. No more application sends.
    let mut lost = vec![];
    let _ = driver.poll(
        Timestamp::from_millis(370 * 16),
        &mut lost,
        Default::default(),
    );
    assert!(
        lost.iter()
            .any(|e| matches!(e, TransportEvent::Message(m) if m.lane == Lane::UnreliableFast))
    );
    assert_ne!(
        peers[2].state(entity).unwrap().simulation_tick,
        BeforeFrame(TICKS - 1)
    );
    for i in TICKS..TICKS + 10 {
        let now = Timestamp::from_millis((i + 10) * 16);
        let t = BeforeFrame(i);
        let _ = relay.tick(&mut driver, now, t, Default::default());
        for p in &mut peers[1..] {
            p.poll(now, t, Default::default()).unwrap();
        }
    }
    let accepted = relay.room.latest_state(entity).unwrap();
    let received = peers[2].state(entity).unwrap();
    assert_eq!(received.simulation_tick, BeforeFrame(TICKS - 1));
    assert_eq!(received.position, last);
    assert_eq!(received.bytes, TICKS.to_le_bytes());
    assert_eq!(received.state_seq, accepted.state_seq);
    assert_eq!(received.authority_epoch, accepted.binding.authority_epoch);
    assert_eq!(accepted.binding.owner, PeerId(2));
    delivery.finish()
}
