use super::{duel::config, fixture::*, spatial::Transform};
use nara_ecs::{Entity, World};
use nara_net::{
    NetError,
    participant::{AuthorityDomain, SettledHostEffect},
    reelback::wire,
    reelback_core::*,
    rooms::*,
};
use nara_physics3d::{PhysicsWorld3d, Velocity3d};

// Server and relay delivery state survives prediction rewinds and lease changes.
pub struct Delivery {
    pub coordinator: SettlementCoordinator,
    queue: ConfirmedEffectQueue<SettledHostEffect>,
    pub published: Vec<SettledHostEffect>,
}
impl Delivery {
    pub fn new(sim: &mut Sim, domain: AuthorityDomain) -> Self {
        let mut coordinator = SettlementCoordinator::new(domain, 0);
        let mut manifest = super::duel::manifest();
        manifest.mode = match domain {
            AuthorityDomain::AuthoritativeServer => nara_net::schema::NetMode::Authoritative,
            AuthorityDomain::RelayOwner { .. } => nara_net::schema::NetMode::Relay,
            _ => unreachable!("expected server or session owner"),
        };
        sim.register_host(&manifest, &mut coordinator).unwrap();
        Self {
            coordinator,
            queue: Default::default(),
            published: vec![],
        }
    }
    pub fn step(&mut self, sim: &mut Sim, i: u64, owner: Option<AuthorityDomain>) {
        sim.step(BeforeFrame(i), &script(i)).unwrap();
        let pos = world(sim)
            .resource::<PhysicsWorld3d>()
            .networked_host()
            .unwrap();
        let x = pos
            .world()
            .body_transform(pos.body_id(key(PLAYER)).unwrap())
            .unwrap()
            .p
            .x;
        self.queue.emit_live(
            EffectId {
                frame: BeforeFrame(i),
                source: key(PLAYER),
                ordinal: 0,
            },
            SettledHostEffect {
                source: "position",
                settled_nara_tick: i + 1,
                ordinal: 0,
                payload: x.to_le_bytes().to_vec(),
            },
        );
        let before = self.published.len();
        let watermark = self.coordinator.delivered_through();
        let result = self.coordinator.settle(
            world_mut(sim),
            owner,
            CompletedTick(i),
            0,
            &mut self.queue,
            |batch| {
                self.published.extend_from_slice(batch);
                Ok(())
            },
        );
        if owner.is_none() {
            assert!(result.is_err());
            assert_eq!(self.published.len(), before);
            assert_eq!(self.coordinator.delivered_through(), watermark);
        } else {
            result.unwrap();
            assert_eq!(self.coordinator.delivered_through(), i + 1);
        }
    }
    pub fn finish(self) -> Vec<SettledHostEffect> {
        assert_eq!(self.coordinator.delivered_through(), TICKS);
        assert!(
            self.published
                .iter()
                .filter(|e| e.source == "position")
                .map(|e| e.settled_nara_tick)
                .eq(1..=TICKS)
        );
        self.published
    }
}

// The client predicts only its public millimetre projection, never hidden server state.
#[derive(Default)]
struct Projection {
    frame: u64,
    xyz: [u32; 3],
    applied: Vec<u64>,
}
impl RollbackBackend for Projection {
    type Input = u32;
    type Snapshot = (u64, [u32; 3]);
    type Error = NetError;
    fn tick(&self) -> Result<BeforeFrame, NetError> {
        Ok(BeforeFrame(self.frame))
    }
    fn capture(&mut self, s: &mut Option<Self::Snapshot>) -> Result<(), NetError> {
        *s = Some((self.frame, self.xyz));
        Ok(())
    }
    fn restore(&mut self, s: &Self::Snapshot) -> Result<(), NetError> {
        (self.frame, self.xyz) = *s;
        Ok(())
    }
    fn recycle_slot(&mut self, s: &mut Option<Self::Snapshot>) {
        *s = None;
    }
    fn state_digest(&self) -> Result<[u8; 32], NetError> {
        let mut d = [0; 32];
        for (word, out) in self.xyz.iter().zip(d.chunks_mut(4)) {
            out.copy_from_slice(&word.to_le_bytes());
        }
        Ok(d)
    }
    fn step(&mut self, f: BeforeFrame, inputs: &[u32]) -> Result<(), NetError> {
        assert_eq!(f.0, self.frame);
        self.frame += 1;
        self.xyz[0] = self.xyz[0].wrapping_add(inputs[0] + inputs[1]);
        Ok(())
    }
}
impl EffectfulBackend<SettledHostEffect> for Projection {
    fn step_with_context(
        &mut self,
        f: BeforeFrame,
        i: &[u32],
        _: &mut StepContext<'_, SettledHostEffect>,
    ) -> Result<(), NetError> {
        self.step(f, i)
    }
}
impl AuthoritySimulation for Projection {
    fn needs_correction(&self, b: BeforeFrame, c: &[AuthorityCutV1]) -> Result<bool, NetError> {
        assert_eq!(b.0, self.frame);
        Ok(c[0].scope == ScopeId(1) && c[0].entries[0].words != self.xyz)
    }
    fn apply_projection(&mut self, c: &[AuthorityCutV1]) -> Result<(), NetError> {
        self.applied.push(self.frame);
        self.xyz.copy_from_slice(&c[0].entries[0].words);
        Ok(())
    }
}
fn cut(i: u64, scope: u32, words: [u32; 3]) -> AuthorityCutV1 {
    let entity = key(PLAYER);
    AuthorityCutV1 {
        scope: ScopeId(scope),
        tick: CompletedTick(i),
        part_index: 0,
        expected_parts: 1,
        required_structural_epoch: 0,
        members: vec![entity],
        entries: vec![AuthorityEntry {
            entity,
            spawn_gen: 1,
            component: wire::ComponentId(1),
            revision: i + 1,
            view: wire::ViewMask::PUBLIC,
            words: words.to_vec(),
        }],
    }
}
fn overflow() {
    let mut q = CutQueue::default();
    for i in 0..=32 {
        let mut p = cut(i, 1, [0; 3]);
        p.expected_parts = 2;
        let r = q.insert(p);
        if i < 32 {
            assert!(!r.unwrap());
            assert!(!q.needs_resync());
        } else {
            assert!(r.is_err() && q.needs_resync());
        }
    }
    let mut p = cut(0, 1, [0; 3]);
    p.expected_parts = 65;
    assert!(p.encode().is_err());
}
fn correct(
    w: &mut World,
    e: Entity,
    i: usize,
    offset: f64,
    sleeping: bool,
) -> NonDestructiveOutcome {
    let tf = w.get::<Transform>(e).unwrap();
    let v = w.get::<Velocity3d>(e).unwrap();
    let mut target = ReconcileKinematics {
        position: tf.translation.to_array().map(f64::from),
        rotation: tf.rotation.to_array(),
        linear_velocity: v.linear.to_array(),
        angular_velocity: v.angular.to_array(),
        authoritative_sleeping: sleeping,
    };
    target.position[0] += offset;
    w.resource_scope(|w, mut p: nara_ecs::Mut<PhysicsWorld3d>| {
        p.reconcile_committed_body(w, e, key(i), 1, &target)
            .unwrap()
    })
}
type Client = AuthorityClientHost<Projection, InMemoryClientDriver>;
struct Link {
    server: AuthorityServerHost,
    session: SessionId,
    manifest: nara_net::schema::HostManifest,
}
impl Link {
    fn connect() -> (Self, Client) {
        let driver = InMemoryServerDriver::new(Default::default(), SequentialAuthHook::default());
        let schema = wire::SchemaTable::new();
        let room = ClientRoom::new(
            driver.connect_local_client(vec![]),
            schema.clone(),
            Default::default(),
        );
        let mut client = AuthorityClientHost::new(
            room,
            Projection::default(),
            config(0),
            0,
            &[ScopeId(1), ScopeId(2)],
        )
        .unwrap();
        let mut room = ServerRoom::new(schema, Default::default());
        room.add_driver(Box::new(driver));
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

pub fn run(mut sim: Sim, ids: &[Entity]) -> Vec<SettledHostEffect> {
    overflow();
    let domain = AuthorityDomain::AuthoritativeServer;
    let mut delivery = Delivery::new(&mut sim, domain);
    let (mut link, mut client) = Link::connect();
    // AOI departure parks the local replica only. The server keeps simulating the agent.
    let (replica, local) = runner(|_| {});
    let mut replica = Sim::new(replica).unwrap();
    let mut scope = ScopedEntities::new();
    let mut hits = vec![];
    let npc = key(AGENT);
    let handle = world(&replica)
        .resource::<PhysicsWorld3d>()
        .networked_host()
        .unwrap()
        .body_id(npc)
        .unwrap();
    let mut reentries = 0;
    let mut wakes = 0;
    for i in 0..TICKS {
        delivery.step(&mut sim, i, Some(domain));
        replica.step(BeforeFrame(i), &script(i)).unwrap();
        let w = world_mut(&mut sim);
        let xyz = w
            .get::<Transform>(ids[PLAYER])
            .unwrap()
            .translation
            .to_array()
            .map(|v| (v * 1000.).round() as i32 as u32);
        let predictor = RepeatLastInputPredictor;
        client.advance(1, &predictor).unwrap();
        link.deliver(&mut client, cut(i, 1, xyz));
        assert!(client.prediction().frontier().committed < Some(CompletedTick(i)));
        if i == 0 {
            assert_eq!(client.simulation().unwrap().applied, [1]);
            client
                .quarantine_exit(npc, CompletedTick(i), |_, _| {
                    world_mut(&mut replica)
                        .resource_mut::<PhysicsWorld3d>()
                        .quarantine_entity(local[AGENT], CompletedTick(i))
                        .unwrap();
                    Ok(())
                })
                .unwrap();
            client.receive_remote(1, BeforeFrame(0), 7).unwrap();
            client
                .reconcile_with(&predictor, |_, entity| {
                    assert_eq!(entity, npc);
                    world_mut(&mut replica)
                        .resource_mut::<PhysicsWorld3d>()
                        .restore_quarantined_entity(local[AGENT])
                        .map_err(|_| NetError::InvalidConfig("replica restore"))?;
                    Ok(())
                })
                .unwrap();
            assert_eq!(client.simulation().unwrap().applied, [1, 1]);
        }
        link.deliver(&mut client, cut(i, 2, xyz));
        assert_eq!(
            client.prediction().frontier().committed,
            Some(CompletedTick(i))
        );
        assert_eq!(client.simulation().unwrap().xyz, xyz);
        let distance = match i % 60 {
            0..=14 => 11,
            15..=29 | 45..=59 => 14,
            _ => 17,
        };
        link.server
            .grid
            .upsert_entity(
                npc,
                SpatialPos {
                    x: distance,
                    y: 0,
                    z: 0,
                },
            )
            .unwrap();
        link.server
            .grid
            .query_hysteresis_into(
                SpatialPos { x: 0, y: 0, z: 0 },
                &link.server.radii,
                &scope,
                &mut hits,
            )
            .unwrap();
        assert_eq!(!hits.is_empty(), i % 60 < 30);
        let replica_world = world_mut(&mut replica);
        if i % 60 == 30 {
            scope.sync_visible(&[]);
            client
                .quarantine_exit(npc, CompletedTick(i), |_, _| {
                    replica_world
                        .resource_mut::<PhysicsWorld3d>()
                        .quarantine_entity(local[AGENT], CompletedTick(i))
                        .unwrap();
                    Ok(())
                })
                .unwrap();
        } else if i % 60 == 0 {
            scope.sync_visible(&[(npc, wire::ViewMask::PUBLIC)]);
            if i > 0 {
                assert!(
                    client
                        .reenter(npc, |_, _| {
                            replica_world
                                .resource_mut::<PhysicsWorld3d>()
                                .restore_quarantined_entity(local[AGENT])
                                .unwrap();
                            Ok(())
                        })
                        .unwrap()
                );
                reentries += 1;
            }
        }
        let host = replica_world
            .resource::<PhysicsWorld3d>()
            .networked_host()
            .unwrap();
        assert_eq!(host.body_id(npc), Some(handle));
        assert_eq!(host.quarantine().is_quarantined(npc), i % 60 >= 30);
        if i % 3 == 0 {
            let before = w
                .resource::<PhysicsWorld3d>()
                .networked_full_digest()
                .unwrap();
            for (j, &e) in ids.iter().enumerate().take(21).skip(1) {
                assert_eq!(
                    correct(
                        w,
                        e,
                        j,
                        0.5 * f64::from(ReconcileThresholds::default().deadband_pos_m),
                        true
                    ),
                    NonDestructiveOutcome::SkippedNoOp
                );
            }
            assert_eq!(
                before,
                w.resource::<PhysicsWorld3d>()
                    .networked_full_digest()
                    .unwrap()
            );
        }
        wakes += 20 - sleepers(w.resource());
    }
    assert_eq!(reentries, 5);
    assert_eq!(wakes, 0);
    eprintln!("sleeping stack baseline=20 wakes={wakes} reentries={reentries}");
    let w = world_mut(&mut sim);
    assert!(matches!(
        correct(w, ids[PLAYER], PLAYER, 0.02, false),
        NonDestructiveOutcome::ReconciledPreservingWarmStart { .. }
    ));
    assert_eq!(
        correct(w, ids[1], 1, 100., true),
        NonDestructiveOutcome::RequiresHardRollback
    );
    assert_eq!(sleepers(w.resource()), 20);
    assert_eq!(
        correct(w, ids[1], 1, 0., false),
        NonDestructiveOutcome::ReconciledPreservingWarmStart { woke_body: true }
    );
    assert!(sleepers(w.resource()) < 20);
    delivery.finish()
}
