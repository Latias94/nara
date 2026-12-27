use super::*;
use crate::{NetError, participant::SettledHostEffect};
use reelback_core::*;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
fn config() -> RollbackConfig {
    RollbackConfig {
        mode: SessionMode::DeterministicRollback,
        player_count: 2,
        local_player: 0,
        max_prediction: 6,
        max_input_delay: 0,
        initial_input_delay: 0,
        snapshot_capacity: 16,
        input_capacity: 24,
        settled_log_capacity: 32,
        digest_interval: 1,
        match_seed: 5,
        desync_policy: DesyncPolicy::Halt,
    }
}
#[derive(Default)]
struct Sim {
    frame: u64,
    value: u32,
    patches: Vec<u64>,
    slots: Arc<AtomicUsize>,
}
impl ArenaBackend for Sim {}
impl RollbackBackend for Sim {
    type Snapshot = (u64, u32);
    type Error = NetError;
    type Input = u32;
    fn tick(&self) -> Result<BeforeFrame, NetError> {
        Ok(BeforeFrame(self.frame))
    }
    fn capture(&mut self, s: &mut Option<Self::Snapshot>) -> Result<(), NetError> {
        if s.is_none() {
            self.slots.fetch_add(1, Ordering::Relaxed);
        }
        *s = Some((self.frame, self.value));
        Ok(())
    }
    fn restore(&mut self, s: &Self::Snapshot) -> Result<(), NetError> {
        (self.frame, self.value) = *s;
        Ok(())
    }
    fn recycle_slot(&mut self, s: &mut Option<Self::Snapshot>) {
        if s.take().is_some() {
            self.slots.fetch_sub(1, Ordering::Relaxed);
        }
    }
    fn step(&mut self, f: BeforeFrame, i: &[u32]) -> Result<(), NetError> {
        assert_eq!(self.frame, f.get());
        self.frame += 1;
        self.value += i[0] + i[1];
        Ok(())
    }
    fn state_digest(&self) -> Result<[u8; 32], NetError> {
        Ok(*blake3::hash(&self.value.to_le_bytes()).as_bytes())
    }
}
impl EffectfulBackend<SettledHostEffect> for Sim {
    fn step_with_context(
        &mut self,
        f: BeforeFrame,
        i: &[u32],
        ctx: &mut StepContext<'_, SettledHostEffect>,
    ) -> Result<(), NetError> {
        self.step(f, i)?;
        ctx.emit(
            EntityKey::try_from_raw(1, 0).unwrap(),
            0,
            SettledHostEffect {
                source: "game",
                settled_nara_tick: self.frame,
                ordinal: 0,
                payload: vec![1],
            },
        );
        Ok(())
    }
}
impl AuthoritySimulation for Sim {
    fn needs_correction(&self, _: BeforeFrame, c: &[AuthorityCutV1]) -> Result<bool, NetError> {
        Ok(c[0].scope == ScopeId(1))
    }
    fn apply_projection(&mut self, c: &[AuthorityCutV1]) -> Result<(), NetError> {
        self.patches.push(self.frame);
        self.value = c[0].entries[0].words[0];
        Ok(())
    }
}
fn memory() -> InMemoryServerDriver {
    InMemoryServerDriver::new(Default::default(), SequentialAuthHook::default())
}
fn part(t: u64, scope: u32) -> AuthorityCutV1 {
    let entity = EntityKey::try_from_raw(1, 0).unwrap();
    AuthorityCutV1 {
        scope: ScopeId(scope),
        tick: CompletedTick(t),
        part_index: 0,
        expected_parts: 1,
        required_structural_epoch: 0,
        members: vec![entity],
        entries: vec![AuthorityEntry {
            entity,
            spawn_gen: 1,
            component: wire::ComponentId(1),
            revision: 1,
            view: wire::ViewMask::PUBLIC,
            words: vec![100 + t as u32],
        }],
    }
}
#[test]
fn reapply_invalidated_patches_and_prune_effects() {
    let server = memory();
    let room = ClientRoom::new(
        server.connect_local_client(vec![]),
        wire::SchemaTable::new(),
        Default::default(),
    );
    let mut h =
        AuthorityClientHost::new(room, Sim::default(), config(), 0, &[ScopeId(1), ScopeId(2)])
            .unwrap();
    let predictor = RepeatLastInputPredictor;
    for _ in 0..3 {
        h.advance(1, &predictor).unwrap();
    }
    for t in [1, 0] {
        let p = part(t, 1);
        h.receive_cut(AuthorityCutV1::decode(&p.encode().unwrap()).unwrap())
            .unwrap();
    }
    h.reconcile(&predictor).unwrap();
    assert_eq!(h.prediction().frontier().committed, None);
    assert_eq!(h.simulation().unwrap().patches, [1, 2]);
    assert_eq!(h.prediction().effects().pending_len(), 1);
    h.receive_remote(1, BeforeFrame(0), 7).unwrap();
    h.reconcile(&predictor).unwrap();
    assert_eq!(h.simulation().unwrap().patches, [1, 2, 1, 2]);
    assert_eq!(h.prediction().effects().pending_len(), 1);
    for t in 0..2 {
        h.receive_cut(part(t, 2)).unwrap();
    }
    h.reconcile(&predictor).unwrap();
    assert_eq!(h.prediction().frontier().committed, Some(CompletedTick(1)));
    assert_eq!(h.simulation().unwrap().value, 109);
}
#[test]
fn arena_checks_mtu_before_recording_and_recycles() {
    let mut server = memory();
    let driver = server.connect_local_client(vec![]);
    let id = driver.session_id();
    let sim = Sim::default();
    let slots = sim.slots.clone();
    let m = crate::schema::manifest::fixture();
    let mut host = ArenaHost::new(
        sim,
        driver,
        RepeatLastInputPredictor,
        0,
        config(),
        m.clone(),
        1000,
    )
    .unwrap();
    let now = Timestamp(0);
    let _ = server.poll(now, &mut vec![], Default::default());
    let _ = host.poll(now, Default::default());
    host.bind_peer_player(id, 1, &m).unwrap();
    server
        .try_send(id, OutboundMessage::reliable_ordered(m.encode().unwrap()))
        .unwrap();
    server.flush(now);
    assert!(server.set_payload_limits(
        id,
        PayloadLimits {
            max_unreliable_payload: 49,
            ..Default::default()
        }
    ));
    let poll = host.poll(now, Default::default());
    assert_eq!(poll.control.len(), 1);
    assert!(matches!(
        host.advance(55, now),
        Err(NetError::MtuExceeded { .. })
    ));
    assert!(server.set_payload_limits(id, Default::default()));
    host.poll(now, Default::default());
    host.advance(1, now).unwrap();
    assert_eq!(host.simulation().unwrap().value, 1);
    host.close();
    assert_eq!(slots.load(Ordering::Relaxed), 0)
}
#[test]
fn mode_b_manifest_barrier_and_grid() {
    let driver = memory();
    let table = wire::SchemaTable::new();
    let mut manifest = crate::schema::manifest::fixture();
    manifest.mode = crate::schema::NetMode::Authoritative;
    manifest.schema_fingerprint = table.fingerprint();
    let room = ClientRoom::new(
        driver.connect_local_client(vec![]),
        table.clone(),
        Default::default(),
    );
    let mut client =
        AuthorityClientHost::new(room, Sim::default(), config(), 0, &[ScopeId(1)]).unwrap();
    let mut room = ServerRoom::new(table, Default::default());
    room.add_driver(Box::new(driver));
    let mut grid = SpatialGridInterest::new(SpatialGridConfig {
        cell_size: 20,
        max_entities: 4,
        max_query_cells: 64,
    })
    .unwrap();
    let e = EntityKey::try_from_raw(1, 0).unwrap();
    grid.upsert_entity(e, SpatialPos { x: 3, y: 0, z: 4 })
        .unwrap();
    let mut server = AuthorityServerHost::new(room, grid, 5, 7, manifest.clone()).unwrap();
    let mut checked = false;
    let mut visible = false;
    let mut sent = false;
    for i in 1..=10 {
        let now = Timestamp::from_millis(i * 16);
        let mut events = vec![];
        let _ = server.poll(CompletedTick(i), now, Default::default(), &mut events);
        for ev in events {
            if let ServerRoomEvent::AppMessageReceived {
                session, payload, ..
            } = ev
            {
                server.admit(session, &payload).unwrap();
                server.send_cut(session, &part(0, 1)).unwrap();
                sent = true
            }
        }
        server
            .broadcast(
                CompletedTick(i),
                now,
                |_| SpatialPos { x: 0, y: 0, z: 0 },
                |_, hits, _, _| {
                    assert!(sent);
                    assert_eq!(hits, &[(e, 25)]);
                    visible = true;
                    Ok(())
                },
                &mut NoopTelemetrySink,
            )
            .unwrap();
        let mut events = vec![];
        let _ = client.room.poll(now, Default::default(), &mut events);
        for ev in events {
            match ev {
                ClientRoomEvent::Connected { .. } => client.room.signal_in_game().unwrap(),
                ClientRoomEvent::InGameConfirmed => {
                    assert!(client.send_input(CompletedTick(i), &[1]).is_err());
                    client.send_manifest(&manifest).unwrap()
                }
                ClientRoomEvent::AppMessageReceived { payload, .. } => {
                    client.receive_control(&manifest, &payload).unwrap();
                    if payload.starts_with(b"NAC1") {
                        client.send_input(CompletedTick(i), &[1]).unwrap();
                        checked = true
                    }
                }
                _ => {}
            }
        }
    }
    assert!(checked && visible);
}

#[test]
fn arena_resume_checks_embedded_prefix_and_delivery_before_touching_the_candidate() {
    use crate::{input::NaraInputPredictor, rollback::contract_tests::portable_for};
    let build = || {
        let mut manifest = crate::schema::manifest::fixture();
        manifest.max_seats = 1;
        let sim = portable_for(manifest.clone());
        ArenaHost::new(
            sim,
            memory(),
            NaraInputPredictor,
            Default::default(),
            RollbackConfig {
                player_count: 1,
                ..config()
            },
            manifest,
            1200,
        )
        .unwrap()
    };
    let mut source = build();
    let mut destination = build();
    let mut bytes = vec![];
    source.advance(Default::default(), Timestamp(0)).unwrap();
    assert!(
        source
            .export_confirmed_portable_checkpoint(&mut bytes)
            .is_err()
    );
    source.settle_confirmed(|_| Ok(())).unwrap();
    let (frame, anchor) = source
        .export_confirmed_portable_checkpoint(&mut bytes)
        .unwrap();
    let mut policy = ArenaRosterPolicy {
        reserved_players: 1,
        frame,
        anchor,
        bridge: vec![],
        delivered_through: 0,
    };
    assert_eq!(frame, BeforeFrame(1));
    assert_ne!(anchor.running_prefix, [0; 32]);
    assert!(destination.resume(&bytes, &policy).is_err());
    policy.delivered_through = 1;
    policy.anchor.running_prefix[0] ^= 1;
    assert!(destination.resume(&bytes, &policy).is_err());
    assert_eq!(destination.simulation().unwrap().restore_generation(), 0);
    policy.anchor = anchor;
    assert_eq!(destination.resume(&bytes, &policy).unwrap(), frame);
    assert_eq!(
        destination.simulation().unwrap().state_digest().unwrap(),
        source.simulation().unwrap().state_digest().unwrap()
    );
}
