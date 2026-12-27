use super::{PublishAi, duel::manifest, fixture::*};
use nara_ecs::Entity;
use nara_net::{
    participant::{AuthorityDomain, SettledHostEffect},
    reelback::wire::{SchemaTable, ViewMask},
    reelback_core::*,
    rooms::*,
    schema::NetMode,
};
use nara_physics3d::{PhysicsWorld3d, Velocity3d};
use nara_scene::spatial::Transform;

struct Owner {
    sim: Sim,
    coordinator: SettlementCoordinator,
    queue: ConfirmedEffectQueue<SettledHostEffect>,
    out: Vec<SettledHostEffect>,
}
impl Owner {
    fn new(mut sim: Sim, domain: AuthorityDomain) -> Self {
        let mut coordinator = SettlementCoordinator::new(domain, sim.tick().unwrap().0);
        let mut settings = manifest();
        settings.mode = match domain {
            AuthorityDomain::AuthoritativeServer => NetMode::Authoritative,
            AuthorityDomain::RelayOwner { .. } => NetMode::Relay,
            _ => unreachable!("only the server and session owner settle here"),
        };
        sim.register_host(&settings, &mut coordinator).unwrap();
        Self {
            sim,
            coordinator,
            queue: Default::default(),
            out: vec![],
        }
    }
    fn tick(&mut self, i: u64, permission: Option<AuthorityDomain>) {
        let frame = self.sim.tick().unwrap();
        self.sim.step(frame, &script(i)).unwrap();
        let before = (self.coordinator.delivered_through(), self.out.len());
        let result = self.coordinator.settle(
            world_mut(&mut self.sim),
            permission,
            CompletedTick(frame.0),
            0,
            &mut self.queue,
            |batch| {
                self.out.extend_from_slice(batch);
                Ok(())
            },
        );
        if permission.is_some() {
            result.unwrap();
            assert_eq!(self.coordinator.delivered_through(), frame.0 + 1);
        } else {
            assert!(result.is_err());
            assert_eq!(
                (self.coordinator.delivered_through(), self.out.len()),
                before
            );
        }
    }
}

pub fn authoritative(sim: Sim, ids: &[Entity]) -> Vec<SettledHostEffect> {
    let domain = AuthorityDomain::AuthoritativeServer;
    let mut owner = Owner::new(sim, domain);
    let (runner, local) = runner(|_| {});
    let mut replica = Sim::new(runner).unwrap();
    let grid = SpatialGridInterest::new(SpatialGridConfig {
        cell_size: 20,
        max_entities: 8,
        max_query_cells: 64,
    })
    .unwrap();
    let mut settings = manifest();
    settings.mode = NetMode::Authoritative;
    let room = ServerRoom::new(SchemaTable::new(), Default::default());
    let mut server = AuthorityServerHost::new(room, grid, 12, 16, settings).unwrap();
    assert_eq!(server.radii, DualRadiusInterest::new(144, 256));
    let mut scope = ScopedEntities::new();
    let npc = key(AGENT);
    let mut visible = false;
    let mut hits = vec![];
    let mut transitions = 0;
    let mut wakes = 0;
    let handle = world(&replica)
        .resource::<PhysicsWorld3d>()
        .networked_host()
        .unwrap()
        .body_id(npc)
        .unwrap();
    for i in 0..TICKS {
        owner.tick(i, Some(domain));
        replica.step(replica.tick().unwrap(), &script(i)).unwrap();
        let w = world_mut(&mut owner.sim);
        let x = w
            .get::<Transform>(ids[AGENT])
            .unwrap()
            .translation
            .x
            .round() as i64;
        server
            .grid
            .upsert_entity(npc, SpatialPos { x, y: 0, z: 0 })
            .unwrap();
        let observer = SpatialPos {
            x: x + if i % 60 < 30 { 10 } else { 20 },
            y: 0,
            z: 0,
        };
        server
            .grid
            .query_hysteresis_into(observer, &server.radii, &scope, &mut hits)
            .unwrap();
        let in_range = !hits.is_empty();
        assert_eq!(in_range, i % 60 < 30);
        if visible != in_range {
            visible = in_range;
            transitions += 1;
            let mut physics = world_mut(&mut replica).resource_mut::<PhysicsWorld3d>();
            if visible {
                scope.sync_visible(&[(npc, ViewMask::PUBLIC)]);
                if i > 0 {
                    physics.restore_quarantined_entity(local[AGENT]).unwrap();
                }
            } else {
                scope.sync_visible(&[]);
                physics
                    .quarantine_entity(local[AGENT], CompletedTick(i))
                    .unwrap();
            }
            let host = physics.networked_host().unwrap();
            assert_eq!(host.body_id(npc), Some(handle));
            assert_eq!(host.quarantine().is_quarantined(npc), !visible);
        }
        for (j, &e) in ids.iter().enumerate().take(AGENT).skip(1) {
            let tf = w.get::<Transform>(e).unwrap();
            let v = w.get::<Velocity3d>(e).unwrap();
            let mut k = ReconcileKinematics {
                position: tf.translation.to_array().map(f64::from),
                rotation: tf.rotation.to_array(),
                linear_velocity: v.linear.to_array(),
                angular_velocity: v.angular.to_array(),
                authoritative_sleeping: true,
            };
            k.position[0] += 0.5 * f64::from(ReconcileThresholds::default().deadband_pos_m);
            let result = w
                .resource_scope(|w, mut p: nara_ecs::Mut<PhysicsWorld3d>| {
                    p.reconcile_committed_body(w, e, key(j), 1, &k)
                })
                .unwrap();
            assert_eq!(result, NonDestructiveOutcome::SkippedNoOp);
        }
        wakes += 20 - sleepers(w.resource());
    }
    assert_eq!(transitions, 12);
    assert_eq!(wakes, 0);
    eprintln!("sleeping stack baseline=20 wakes={wakes}");
    owner.out
}

pub fn relay(sim: Sim) -> Vec<SettledHostEffect> {
    let mut driver = InMemoryServerDriver::new(Default::default(), SequentialAuthHook::default());
    let mut peers = [0, 1, 2].map(|_| RelayClientHost::new(driver.connect_local_client(vec![]), 4));
    let mut server = RelayServerHost::new(Default::default(), PeerId(1)).unwrap();
    let domain = |epoch| AuthorityDomain::RelayOwner { epoch };
    let origin = sim.tick().unwrap().0;
    let mut owner = Owner::new(sim, domain(1));
    let npc = key(AGENT);
    let mut frozen = 0;
    let mut installed = 1;
    let mut previous = None;
    for step in 0..TICKS + 10 {
        let now = Timestamp::from_millis(step * 16);
        let frame = BeforeFrame(origin + step.saturating_sub(10));
        if step == 190 {
            driver.disconnect(
                peers[0].client().session_id().unwrap(),
                DisconnectReason::LocalClose(0),
            );
        }
        let _ = server.tick(&mut driver, now, frame, Default::default());
        for p in &mut peers {
            p.poll(now, frame, Default::default()).unwrap();
        }
        if step == 5 {
            peers[0].register(npc, [0.; 3]).unwrap();
        }
        if step < 10 {
            continue;
        }
        let barrier = server.barrier();
        let epoch = u64::from(barrier.topology_epoch);
        let leader = &mut peers[barrier.session_owner.0 as usize - 1];
        if barrier.is_active() {
            frozen += 1;
            assert_eq!(epoch, 2);
            owner.tick(step - 10, None);
            continue;
        }
        let handoff = epoch != installed;
        if handoff {
            assert_eq!(barrier.session_owner, PeerId(2));
            let watermark = owner.coordinator.delivered_through();
            assert_eq!(watermark, origin + 180);
            // Transfer the live runtime with its delivery ledger, and authorize a
            // fresh coordinator only once the new topology has acknowledged it.
            let mut next = SettlementCoordinator::new(domain(epoch), watermark);
            next.register(Box::new(PublishAi::new(watermark))).unwrap();
            owner.coordinator = next;
            installed = epoch;
        }
        if step == 10 || handoff {
            leader.resume_settlement(barrier.topology_epoch);
        }
        assert_eq!(leader.settlement_epoch(npc), Some(epoch));
        owner.tick(step - 10, leader.settlement_epoch(npc).map(domain));
        let ai = super::digest(&owner.sim);
        leader.send(npc, frame, [0.; 3], &ai).unwrap();
        if step > 200 {
            let remote = peers[2].state(npc).unwrap();
            assert_eq!(remote.simulation_tick, BeforeFrame(frame.0 - 1));
            assert_eq!(remote.bytes, previous.unwrap());
        }
        previous = Some(ai);
    }
    assert!(frozen > 0);
    assert_eq!(installed, 2);
    assert_eq!(owner.coordinator.delivered_through(), origin + TICKS);
    owner.out
}
