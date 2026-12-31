use super::{PublishAi, duel::manifest, fixture::*};
use nara_ecs::Entity;
use nara_net::{
    NetError,
    participant::{AuthorityDomain, SettledHostEffect},
    reelback::wire::{SchemaTable, ViewMask},
    reelback_core::*,
    rollback::NaraSnapshot,
    rooms::*,
    schema::NetMode,
    sync_test::SyncLog,
};
use nara_physics3d::{PhysicsWorld3d, Velocity3d};
use nara_scene::spatial::Transform;

struct Owner {
    sim: Sim,
    coordinator: SettlementCoordinator,
    queue: ConfirmedEffectQueue<SettledHostEffect>,
    out: Vec<SettledHostEffect>,
    log: SyncLog,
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
            log: SyncLog {
                basis: ChecksumBasis::new(SEED, sim.tick().unwrap()),
                samples: vec![],
            },
            sim,
            coordinator,
            queue: Default::default(),
            out: vec![],
        }
    }
    fn tick(&mut self, i: u64, permission: Option<AuthorityDomain>) {
        let frame = self.sim.tick().unwrap();
        self.sim.step_standalone(frame, &script(i)).unwrap();
        self.log
            .samples
            .push((frame.after_step(), self.sim.state_digest().unwrap()));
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

fn motion(sim: &Sim, e: Entity) -> [u32; 6] {
    let w = world(sim);
    let pos = w.get::<Transform>(e).unwrap().translation.to_array();
    let vel = w.get::<Velocity3d>(e).unwrap().linear.to_array();
    [pos[0], pos[1], pos[2], vel[0], vel[1], vel[2]].map(f32::to_bits)
}
struct Replica {
    sim: Sim,
    agent: Entity,
    corrections: usize,
}
impl RollbackBackend for Replica {
    type Effect = SettledHostEffect;
    type Input = u32;
    type Snapshot = NaraSnapshot;
    type Error = NetError;
    fn tick(&self) -> Result<BeforeFrame, NetError> {
        self.sim.tick()
    }
    fn capture(&mut self, slot: &mut Option<NaraSnapshot>) -> Result<(), NetError> {
        self.sim.capture(slot)
    }
    fn recycle_slot(&mut self, slot: &mut Option<NaraSnapshot>) {
        self.sim.recycle_slot(slot)
    }
    fn restore(&mut self, s: &NaraSnapshot) -> Result<(), NetError> {
        self.sim.restore(s)
    }
    fn state_digest(&self) -> Result<[u8; 32], NetError> {
        self.sim.state_digest()
    }
    fn step(
        &mut self,
        f: BeforeFrame,
        _: &[u32],
        ctx: &mut StepContext<'_, SettledHostEffect>,
    ) -> Result<(), NetError> {
        self.sim.step(f, &[], ctx)
    }
}

impl AuthoritySimulation for Replica {
    fn is_checkpoint_tainted(&self) -> bool {
        self.sim.is_tainted()
    }
    fn needs_correction(&self, b: BeforeFrame, c: &[AuthorityCutV1]) -> Result<bool, NetError> {
        assert_eq!(self.tick()?, b);
        Ok(c[0]
            .entries
            .first()
            .is_some_and(|e| e.words != motion(&self.sim, self.agent)))
    }
    fn apply_projection(&mut self, c: &[AuthorityCutV1]) -> Result<(), NetError> {
        let entry = &c[0].entries[0];
        assert_eq!(entry.entity, key(AGENT));
        let [x, y, z, vx, vy, vz] = <[u32; 6]>::try_from(entry.words.as_slice())
            .unwrap()
            .map(f32::from_bits);
        let w = world_mut(&mut self.sim);
        w.get_mut::<Transform>(self.agent).unwrap().translation = [x, y, z].into();
        w.get_mut::<Velocity3d>(self.agent).unwrap().linear = [vx, vy, vz].into();
        self.corrections += 1;
        Ok(())
    }
}
type Client = AuthorityClientHost<Replica, InMemoryClientDriver>;
struct Link {
    server: AuthorityServerHost,
    session: SessionId,
    manifest: nara_net::schema::HostManifest,
}
impl Link {
    fn connect(replica: Replica) -> (Self, Client) {
        let driver = InMemoryServerDriver::new(Default::default(), SequentialAuthHook::default());
        let schema = SchemaTable::new();
        let room = ClientRoom::new(
            driver.connect_local_client(vec![]),
            schema.clone(),
            Default::default(),
        );
        let mut client = AuthorityClientHost::new(
            room,
            replica,
            super::duel::config(0),
            SEED,
            0,
            &[ScopeId(1)],
        )
        .unwrap();
        let mut room = ServerRoom::new(schema, Default::default());
        room.mount_driver(driver);
        let grid = SpatialGridInterest::new(SpatialGridConfig {
            cell_size: 20,
            max_entities: 4,
            max_query_cells: 64,
        })
        .unwrap();
        let mut manifest = super::duel::manifest();
        manifest.mode = nara_net::schema::NetMode::Authoritative;
        let mut server = AuthorityServerHost::new(room, grid, 12, 16, manifest.clone()).unwrap();
        assert_eq!(server.radii, DualRadiusInterest::new(12 * 12, 16 * 16));
        let mut admitted = None;
        for i in 0..16 {
            let now = Timestamp::from_millis(i);
            let mut events = vec![];
            let _ = server.poll(CompletedTick(0), now, Default::default(), &mut events);
            for event in events {
                if let ServerRoomEvent::AppMessageReceived {
                    session, payload, ..
                } = event
                {
                    server.admit(session, &payload).unwrap();
                    admitted = Some(session);
                }
            }
            let mut events = vec![];
            let _ = client.room.poll(now, Default::default(), &mut events);
            for event in events {
                match event {
                    ClientRoomEvent::Connected { .. } => client.room.signal_in_game().unwrap(),
                    ClientRoomEvent::InGameConfirmed => client.send_manifest(&manifest).unwrap(),
                    ClientRoomEvent::AppMessageReceived { payload, .. } => {
                        client.receive_control(&manifest, &payload).unwrap();
                        return (
                            Self {
                                server,
                                session: admitted.unwrap(),
                                manifest,
                            },
                            client,
                        );
                    }
                    _ => {}
                }
            }
        }
        panic!("authority manifest deadline");
    }
    fn deliver(&mut self, client: &mut Client, part: AuthorityCutV1) {
        let now = Timestamp::from_millis(16 + part.tick.0 * 16 + u64::from(part.scope.0));
        self.server.send_cut(self.session, &part).unwrap();
        let mut events = vec![];
        let _ = self
            .server
            .poll(part.tick, now, Default::default(), &mut events);
        let mut incoming = vec![];
        let _ = client.room.poll(now, Default::default(), &mut incoming);
        let mut received = 0;
        for event in incoming {
            if let ClientRoomEvent::AppMessageReceived { payload, .. } = event {
                assert_eq!(AuthorityCutV1::decode(&payload).unwrap(), part);
                client.receive_control(&self.manifest, &payload).unwrap();
                received += 1;
            }
        }
        assert_eq!(received, 1);
        client.reconcile(&RepeatLastInputPredictor).unwrap();
    }
}

pub fn authoritative(sim: Sim, ids: &[Entity]) -> (SyncLog, Vec<SettledHostEffect>) {
    let domain = AuthorityDomain::AuthoritativeServer;
    let mut owner = Owner::new(sim, domain);
    let (runner, local) = runner(|_| {});
    let replica = Sim::new(runner).unwrap();
    let origin = owner.sim.tick().unwrap().get();
    assert_eq!(replica.tick().unwrap().get(), origin);
    let (mut link, mut client) = Link::connect(Replica {
        sim: replica,
        agent: local[AGENT],
        corrections: 0,
    });
    let mut scope = ScopedEntities::new();
    let npc = key(AGENT);
    let mut visible = false;
    let mut hits = vec![];
    let mut transitions = 0;
    let mut wakes = 0;
    let handle = world(&client.simulation().unwrap().sim)
        .resource::<PhysicsWorld3d>()
        .networked_host()
        .unwrap()
        .body_id(npc)
        .unwrap();
    for i in 0..TICKS {
        owner.tick(i, Some(domain));
        let tick = CompletedTick(origin + i);
        let motion_words = motion(&owner.sim, ids[AGENT]);
        let server = &mut link.server;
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
            if visible {
                scope.sync_visible(&[(npc, ViewMask::PUBLIC)]);
                if i > 0 {
                    assert!(
                        client
                            .reenter(npc, |r, _| {
                                world_mut(&mut r.sim)
                                    .resource_mut::<PhysicsWorld3d>()
                                    .restore_quarantined_entity(r.agent)
                                    .unwrap();
                                Ok(())
                            })
                            .unwrap()
                    );
                }
            } else {
                scope.sync_visible(&[]);
                client
                    .quarantine_exit(npc, tick, |r, _| {
                        world_mut(&mut r.sim)
                            .resource_mut::<PhysicsWorld3d>()
                            .quarantine_entity(r.agent, tick)
                            .unwrap();
                        Ok(())
                    })
                    .unwrap();
            }
        }
        client.advance(0, &RepeatLastInputPredictor).unwrap();
        let mut cut = AuthorityCutV1 {
            scope: ScopeId(1),
            tick,
            part_index: 0,
            expected_parts: 1,
            required_structural_epoch: 0,
            members: vec![],
            entries: vec![],
        };
        if visible {
            cut.members.push(npc);
            cut.entries.push(AuthorityEntry {
                entity: npc,
                spawn_gen: 1,
                component: wire::ComponentId(1),
                revision: tick.0 + 1,
                view: ViewMask::PUBLIC,
                words: motion_words.to_vec(),
            });
        }
        link.deliver(&mut client, cut);
        assert_eq!(client.prediction().frontier().committed(), Some(tick));
        let replica = &client.simulation().unwrap().sim;
        if visible {
            assert_eq!(motion(replica, local[AGENT]), motion_words);
        }
        let host = world(replica)
            .resource::<PhysicsWorld3d>()
            .networked_host()
            .unwrap();
        assert_eq!(host.body_id(npc), Some(handle));
        assert_eq!(host.quarantine().is_quarantined(npc), !visible);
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
    assert!(client.simulation().unwrap().corrections > 0);
    (owner.log, owner.out)
}

// Lose selected state samples on the observer path, including the last update.
struct ObserverPath {
    driver: InMemoryClientDriver,
    drop_state: bool,
    lost: usize,
}
impl ClientTransport for ObserverPath {
    fn poll_client(
        &mut self,
        now: Timestamp,
        out: &mut Vec<ClientTransportEvent>,
        budget: PollBudget,
    ) -> PollOutcome {
        let mut events = vec![];
        let result = self.driver.poll_client(now, &mut events, budget);
        for event in events {
            if self.drop_state
                && matches!(
                    &event,
                    ClientTransportEvent::Message {
                        lane: Lane::UnreliableFast,
                        ..
                    }
                )
            {
                self.lost += 1;
            } else {
                out.push(event);
            }
        }
        result
    }
    fn try_send(&mut self, m: OutboundMessage, now: Timestamp) -> Result<(), RejectedMessage> {
        self.driver.try_send(m, now)
    }
    fn disconnect(&mut self, r: DisconnectReason) {
        self.driver.disconnect(r)
    }
    fn capabilities(&self) -> Option<TransportCapabilities> {
        self.driver.capabilities()
    }
    fn payload_limits(&self) -> Option<PayloadLimits> {
        self.driver.payload_limits()
    }
    fn telemetry(&self, now: Timestamp) -> Option<TransportTelemetry> {
        self.driver.telemetry(now)
    }
    fn flush(&mut self, t: Timestamp) {
        self.driver.flush(t)
    }
}
pub fn relay(sim: Sim, agent: Entity) -> (SyncLog, Vec<SettledHostEffect>) {
    let mut driver = InMemoryServerDriver::new(Default::default(), SequentialAuthHook::default());
    let mut peers = [0, 1, 2].map(|_| {
        RelayClientHost::new(
            ObserverPath {
                driver: driver.connect_local_client(vec![]),
                drop_state: false,
                lost: 0,
            },
            4,
        )
    });
    let mut server = RelayServerHost::new(Default::default(), PeerId(1)).unwrap();
    let domain = |epoch| AuthorityDomain::RelayOwner { epoch };
    let origin = sim.tick().unwrap().0;
    let mut owner = Owner::new(sim, domain(1));
    let npc = key(AGENT);
    let mut frozen = 0;
    let mut installed = 1;
    let mut last = None;
    for step in 0..TICKS + 10 {
        let now = Timestamp::from_millis(step * 16);
        let frame = BeforeFrame(origin + step.saturating_sub(10));
        if step == 190 {
            driver.disconnect(
                peers[0].client().driver().driver.session_id(),
                DisconnectReason::LocalClose(0),
            );
        }
        let _ = server.tick(&mut driver, now, frame, Default::default());
        peers[2].transport_mut().drop_state = step > 20 && step % 17 == 0;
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
        let sample = motion(&owner.sim, agent);
        let pos = [sample[0], sample[1], sample[2]].map(f32::from_bits);
        let mut bytes = super::digest(&owner.sim).to_vec();
        bytes.extend(sample[3..].iter().flat_map(|v| v.to_le_bytes()));
        let tick = owner.sim.tick().unwrap();
        leader.send(npc, tick, pos, &bytes).unwrap();
        last = Some((tick, pos, bytes));
    }
    let (tick, pos, bytes) = last.unwrap();
    let dropped = peers[2].transport_mut().lost;
    assert!(dropped > 0);
    for i in 0..8 {
        let now = Timestamp::from_millis((TICKS + 10 + i) * 16);
        let t = BeforeFrame(tick.get() + i);
        let _ = server.tick(&mut driver, now, t, Default::default());
        peers[2].transport_mut().drop_state = i == 0;
        for p in &mut peers {
            p.poll(now, t, Default::default()).unwrap();
        }
    }
    assert!(peers[2].transport_mut().lost > dropped);
    let remote = peers[2].state(npc).unwrap();
    assert_eq!(remote.simulation_tick, tick);
    assert_eq!(remote.position, pos);
    assert_eq!(remote.bytes, bytes);
    assert!(frozen > 0);
    assert_eq!(installed, 2);
    assert_eq!(owner.coordinator.delivered_through(), origin + TICKS);
    (owner.log, owner.out)
}
