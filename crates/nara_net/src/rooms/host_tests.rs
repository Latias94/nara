use super::*;
use crate::{NetError, participant::SettledHostEffect};
use reelback_core::wire_tags::WIRE_TAG_ARENA_INPUT_BUNDLE;
use reelback_core::*;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
fn config() -> RollbackConfig {
    RollbackConfig {
        player_count: 2,
        local_player: 0,
        max_prediction: 6,
        max_input_delay: 0,
        initial_input_delay: 0,
        snapshot_capacity: 16,
        input_capacity: 24,
        settled_log_capacity: 32,
        digest_interval: std::num::NonZeroU32::new(1),
        desync_policy: DesyncPolicy::Halt,
    }
}
#[derive(Default)]
struct Sim {
    world: nara_ecs::World,
    frame: u64,
    value: u32,
    patches: Vec<u64>,
    slots: Arc<AtomicUsize>,
}
impl ArenaBackend for Sim {}
impl RollbackBackend for Sim {
    type Effect = SettledHostEffect;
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
    fn step(
        &mut self,
        f: BeforeFrame,
        i: &[u32],
        ctx: &mut StepContext<'_, SettledHostEffect>,
    ) -> Result<(), NetError> {
        assert_eq!(self.frame, f.get());
        self.frame += 1;
        self.value += i[0] + i[1];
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
    fn state_digest(&self) -> Result<[u8; 32], NetError> {
        Ok(*blake3::hash(&self.value.to_le_bytes()).as_bytes())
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
    let mut h = AuthorityClientHost::offline(
        room,
        Sim::default(),
        config(),
        5,
        0,
        &[ScopeId(1), ScopeId(2)],
    )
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
    assert_eq!(h.prediction().frontier().committed(), None);
    assert_eq!(h.simulation().unwrap().patches, [1, 2]);
    assert_eq!(h.prediction().effects().pending_len(), 1);
    let mut shard = part(0, 2);
    shard.expected_parts = 2;
    assert!(!h.receive_cut(shard.clone()).unwrap());
    let entity = shard.members[0];
    h.quarantine_exit(entity, CompletedTick(0), |_, _| Ok(()))
        .unwrap();
    h.receive_remote(1, BeforeFrame(0), 7).unwrap();
    let mut enabled = vec![];
    h.reconcile_with(&predictor, |_, e| {
        enabled.push(e);
        Ok(())
    })
    .unwrap();
    assert_eq!(enabled, [entity]);
    assert!(!h.quarantine.is_quarantined(entity));
    assert_eq!(h.simulation().unwrap().patches, [1, 2, 1, 2]);
    assert_eq!(h.prediction().effects().pending_len(), 1);
    shard.part_index = 1;
    shard.entries.clear();
    assert!(h.receive_cut(shard).unwrap());
    h.receive_cut(part(1, 2)).unwrap();
    h.reconcile(&predictor).unwrap();
    assert_eq!(
        h.prediction().frontier().committed(),
        Some(CompletedTick(1))
    );
    assert_eq!(h.simulation().unwrap().value, 109);
}
#[test]
fn arena_checks_mtu_before_recording_and_recycles() {
    let mut server = memory();
    let driver = ClientAsDriver::new(server.connect_local_client(vec![]));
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
        .try_send(
            id,
            OutboundMessage::reliable_ordered(m.encode().unwrap()),
            now,
        )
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
    server
        .try_send(
            id,
            OutboundMessage::reliable_ordered(m.encode().unwrap()),
            now,
        )
        .unwrap();
    server.flush(now);
    server.disconnect(id, DisconnectReason::LocalClose(0));
    assert!(host.poll(now, Default::default()).control.is_empty());
    assert!(host.bind_peer_player(id, 1, &m).is_err());
    host.close();
    assert_eq!(slots.load(Ordering::Relaxed), 0)
}
#[test]
fn mode_b_manifest_barrier_and_grid() {
    let mut exact = part(0, 1);
    exact.entries[0].words.resize(256, 0);
    let limit = exact.encode().unwrap().len() + 1;
    let driver = InMemoryServerDriver::new(
        InMemoryConfig {
            limits: PayloadLimits {
                max_reliable_message: limit,
                ..Default::default()
            },
            ..Default::default()
        },
        SequentialAuthHook::default(),
    );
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
        AuthorityClientHost::new(room, Sim::default(), config(), 5, 0, &[ScopeId(1)]).unwrap();
    assert!(client.advance(1, &RepeatLastInputPredictor).is_err());
    assert!(client.receive_cut(part(0, 1)).is_err());
    assert!(client.receive_remote(1, BeforeFrame(0), 7).is_err());
    assert!(client.reconcile(&RepeatLastInputPredictor).is_err());
    assert!(client.settle(0, |_| panic!(), |_| panic!()).is_err());
    let mut room = ServerRoom::new(table, Default::default());
    room.mount_driver(driver);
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
    // Poll appends to the buffer. An earlier Connected event must not reset admission.
    let mut client_events = Vec::new();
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
                let path = server.room.peer_limits(session).unwrap();
                assert_eq!(recovery_budget(path), exact.encode().unwrap().len());
                let mut oversized = exact.clone();
                oversized.entries[0].words.push(0);
                assert!(server.send_cut(session, &oversized).is_err());
                server.send_cut(session, &exact).unwrap();
                sent = true
            }
        }
        server
            .broadcast(
                CompletedTick(i),
                now,
                |_| SpatialPos { x: 0, y: 0, z: 0 },
                |_, hits, rows, _| {
                    // Many children can emit the same support parent. The raw
                    // header alone would exceed the negotiated path limit.
                    rows.extend(std::iter::repeat_n((e, wire::ViewMask::ALL), limit));
                    assert!(sent);
                    assert_eq!(hits, &[(e, 25)]);
                    visible = true;
                    Ok(())
                },
                &mut NoopTelemetrySink,
            )
            .unwrap();
        let start = client_events.len();
        let _ = client
            .room
            .poll(now, Default::default(), &mut client_events);
        for ev in &client_events[start..] {
            match ev {
                ClientRoomEvent::Connected { .. } => client.room.signal_in_game().unwrap(),
                ClientRoomEvent::InGameConfirmed => {
                    assert!(client.send_input(CompletedTick(i), &[1]).is_err());
                    let mut wrong = manifest.clone();
                    wrong.input_layout_version = 2;
                    assert!(client.send_manifest(&wrong).is_err());
                    assert!(
                        client
                            .receive_control(&wrong, &wrong.encode().unwrap())
                            .is_err()
                    );
                    client.send_manifest(&manifest).unwrap()
                }
                ClientRoomEvent::AppMessageReceived { payload, .. } => {
                    client.receive_control(&manifest, payload).unwrap();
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
    let predict = RepeatLastInputPredictor;
    client.advance(1, &predict).unwrap();
    client.reconcile(&predict).unwrap();
    assert_eq!(
        client.prediction().frontier().committed(),
        Some(CompletedTick(0))
    );
    client.epochs.advance_to(ScopeId(1), 10);
    client.settlement.install_watermark(1);
    client.quarantine.quarantine_on_exit(e, CompletedTick(1));
    let mut future = part(1, 1);
    future.expected_parts = 2;
    client.receive_cut(future).unwrap();
    let old = client.room.driver().session_id();
    let next = memory();
    let table = wire::SchemaTable::new();
    client.replace_room(ClientRoom::new(
        next.connect_local_client(vec![]),
        table.clone(),
        Default::default(),
    ));
    let mut room = ServerRoom::new(table, Default::default());
    room.mount_driver(next);
    for i in 11..30 {
        let now = Timestamp::from_millis(i * 16);
        let _ = room.poll(now, Default::default(), &mut vec![]);
        let mut events = vec![];
        let _ = client.room.poll(now, Default::default(), &mut events);
        for event in events {
            if matches!(event, ClientRoomEvent::Connected { .. }) {
                client.room.signal_in_game().unwrap();
            }
        }
        if client.room.stage() == PeerStage::InGame {
            break;
        }
    }
    assert_eq!(client.room.driver().session_id(), old);
    assert_eq!(client.prediction_state(), PredictionState::NeedsBaseline);
    let reply = manifest.encode().unwrap();
    assert!(client.receive_control(&manifest, &reply).is_err());
    assert!(client.advance(1, &predict).is_err());
    assert!(client.settle(0, |_| panic!(), |_| panic!()).is_err());
    assert_eq!(client.prediction().frontier().committed(), None);
    assert_eq!(client.epochs.epoch(ScopeId(1)), 0);
    assert_eq!(client.settlement.delivered_through(), 0);
    assert!(!client.quarantine.is_quarantined(e));
    client.install_baseline(Sim::default()).unwrap();
    assert!(client.advance(1, &predict).is_err());
    client.receive_control(&manifest, &reply).unwrap();
    assert!(client.receive_cut(part(1, 1)).unwrap());
    client.advance(1, &predict).unwrap();
}

#[test]
fn arena_resume_checks_embedded_prefix_and_delivery_before_touching_the_candidate() {
    use crate::{input::NaraInputPredictor, rollback::contract_tests::portable_for};
    let build = |delay| {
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
                initial_input_delay: delay,
                max_input_delay: 1,
                ..config()
            },
            manifest,
            1200,
        )
        .unwrap()
    };
    let mut source = build(0);
    let mut destination = build(0);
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
    assert!(
        policy
            .validate(destination.session().config(), 0, anchor.basis, None)
            .is_err()
    );
    let mut stale = vec![];
    source
        .simulation()
        .unwrap()
        .encode_at(&mut stale, Some((anchor, 0)))
        .unwrap();
    assert!(
        destination
            .simulation()
            .unwrap()
            .verify_arena_checkpoint(&stale, &policy)
            .is_err()
    );
    assert!(destination.resume(&bytes, &policy).is_err());
    policy.delivered_through = 1;
    policy.anchor.running_prefix[0] ^= 1;
    assert!(destination.resume(&bytes, &policy).is_err());
    assert_eq!(destination.simulation().unwrap().restore_generation(), 0);
    policy.anchor = anchor;
    let mut delayed = build(1);
    let input = crate::input::QuantizedInputFrame {
        host_messages: vec![
            crate::input::QuantizedHostMessage {
                type_tag: 1,
                payload: vec![7; 256]
            };
            6
        ],
        ..Default::default()
    };
    policy.bridge.push((frame, input));
    assert!(matches!(
        delayed.resume(&bytes, &policy),
        Err(NetError::MtuExceeded { .. })
    ));
    assert_eq!(delayed.simulation().unwrap().restore_generation(), 0);
    policy.bridge.clear();
    assert_eq!(destination.resume(&bytes, &policy).unwrap(), frame);
    assert_eq!(
        destination.simulation().unwrap().state_digest().unwrap(),
        source.simulation().unwrap().state_digest().unwrap()
    );
}

#[test]
fn failed_reactivation_requires_resync() {
    let server = memory();
    let room = ClientRoom::new(
        server.connect_local_client(vec![]),
        wire::SchemaTable::new(),
        Default::default(),
    );
    let mut h =
        AuthorityClientHost::offline(room, Sim::default(), config(), 5, 0, &[ScopeId(1)]).unwrap();
    let e = part(0, 1).members[0];
    h.advance(1, &RepeatLastInputPredictor).unwrap();
    h.quarantine_exit(e, CompletedTick(0), |_, _| Ok(()))
        .unwrap();
    h.receive_remote(1, BeforeFrame(0), 7).unwrap();
    assert!(
        h.reconcile_with(&RepeatLastInputPredictor, |_, _| Err(
            NetError::InvalidConfig("disabled")
        ))
        .is_err()
    );
    assert!(h.quarantine.is_quarantined(e));
    assert_eq!(h.prediction_state(), PredictionState::NeedsBaseline);
    assert!(h.simulation().is_none());
    assert!(h.settle(0, |_| panic!(), |_| panic!()).is_err());
    assert!(h.advance(1, &RepeatLastInputPredictor).is_err());
    h.install_baseline(Sim::default()).unwrap();
    assert!(h.receive_cut(part(100, 1)).is_err());
    assert_eq!(h.prediction_state(), PredictionState::Normal);
    h.advance(1, &RepeatLastInputPredictor).unwrap();
}
#[test]
fn invalid_spawn_and_path_budget() {
    let mut c = part(0, 1);
    let n = c.encode().unwrap().len();
    let path = PayloadLimits {
        max_reliable_message: n,
        ..Default::default()
    };
    assert_eq!(recovery_budget(path), n - 1);
    assert_eq!(
        c.entry_budget(path).unwrap() + 1,
        n - AuthorityCutV1 {
            entries: vec![],
            ..c.clone()
        }
        .encode()
        .unwrap()
        .len()
    );
    c.entries[0].spawn_gen = 0;
    assert!(CutQueue::default().insert(c).is_err());
}

#[test]
fn rejected_seats_leave_the_same_arena_frame_open_for_valid_inputs() {
    use crate::input::{NaraInputPredictor, QuantizedInputFrame};
    let mut server = memory();
    let driver = ClientAsDriver::new(server.connect_local_client(vec![]));
    let id = driver.session_id();
    let manifest = crate::schema::manifest::fixture();
    let mut host = ArenaHost::new(
        crate::rollback::contract_tests::portable_for(manifest.clone()),
        driver,
        NaraInputPredictor,
        Default::default(),
        config(),
        manifest.clone(),
        1200,
    )
    .unwrap();
    let now = Timestamp(0);
    let _ = server.poll(now, &mut vec![], Default::default());
    host.poll(now, Default::default());
    host.bind_peer_player(id, 1, &manifest).unwrap();
    let discard = |seat| QuantizedInputFrame {
        buffer_discards: vec![seat],
        ..Default::default()
    };
    assert!(host.advance(discard(1), now).is_err());
    assert!(
        (0..host.session().config().input_capacity)
            .all(|f| host.session().local_input(BeforeFrame(f as u64)).is_none())
    );
    host.advance(discard(0), now).unwrap();

    // Reuse the real bundle header and epoch. First echo the local seat as
    // the remote player, then submit that player's own seat for the same frame.
    let mut events = vec![];
    let _ = server.poll(now, &mut events, Default::default());
    let mut bundle = events
        .into_iter()
        .find_map(|event| match event {
            TransportEvent::Message(m)
                if m.payload.first() == Some(&WIRE_TAG_ARENA_INPUT_BUNDLE) =>
            {
                Some(m.payload.into_vec())
            }
            _ => None,
        })
        .unwrap();
    bundle[1] = 1;
    for seat in [0, 1] {
        let mut bytes = vec![];
        QuantizedInputFrame::encode_input(&discard(seat), &mut bytes).unwrap();
        bundle[crate::input::MODE_A_INPUT_HEADER_BYTES..].copy_from_slice(&bytes);
        server
            .try_send(id, OutboundMessage::fast_input(bundle.clone(), None), now)
            .unwrap();
        server.flush(now);
        let poll = host.poll(now, Default::default());
        assert_eq!(
            poll.events.iter().any(|event| matches!(
                event,
                ArenaRoomEvent::RemoteInputReceived {
                    player_slot: PlayerSlot(1),
                    frame: BeforeFrame(0),
                    ..
                }
            )),
            seat == 1
        );
    }
    let mut frame = crate::rollback::RollbackFrameBudget {
        max_work_micros: 5,
        ..Default::default()
    }
    .begin(now);
    let mut clock = [now, Timestamp(10)].into_iter();
    host.advance_paced(&mut frame, || clock.next().unwrap(), Default::default)
        .unwrap()
        .unwrap();
    assert_eq!(
        host.session().frontier().committed(),
        Some(CompletedTick(0))
    );
    assert_eq!(frame.metrics().live_steps, 1);
    assert_eq!(frame.metrics().replay_steps, 1);
    assert_eq!(frame.metrics().replay_overruns, 1);
    assert!(
        host.advance_paced(&mut frame, || Timestamp(11), || panic!("budget exhausted"))
            .unwrap()
            .is_none()
    );
}

#[test]
fn invalid_prediction_requires_explicit_arena_resync() {
    use crate::input::QuantizedInputFrame;
    struct WrongSeat;
    impl InputPredictor<QuantizedInputFrame> for WrongSeat {
        fn predict(
            &self,
            _: PredictionContext,
            _: Option<&QuantizedInputFrame>,
            _: &QuantizedInputFrame,
        ) -> QuantizedInputFrame {
            QuantizedInputFrame {
                buffer_discards: vec![0],
                ..Default::default()
            }
        }
    }
    let mut server = memory();
    let driver = ClientAsDriver::new(server.connect_local_client(vec![]));
    let id = driver.session_id();
    let m = crate::schema::manifest::fixture();
    let mut host = ArenaHost::new(
        crate::rollback::contract_tests::portable_for(m.clone()),
        driver,
        WrongSeat,
        Default::default(),
        config(),
        m.clone(),
        1200,
    )
    .unwrap();
    let now = Timestamp(0);
    let _ = server.poll(now, &mut vec![], Default::default());
    host.poll(now, Default::default());
    host.bind_peer_player(id, 1, &m).unwrap();
    for _ in 0..2 {
        assert!(matches!(
            host.advance(Default::default(), now),
            Err(NetError::Arena(error)) if matches!(*error, ArenaRoomError::NeedsResync(ResyncReason::SnapshotUnreachable))
        ));
        assert!(host.simulation().is_none());
    }
}

#[test]
fn mode_b_history_loss_and_queue_overflow_require_baselines() {
    let server = memory();
    let room = ClientRoom::new(
        server.connect_local_client(vec![]),
        wire::SchemaTable::new(),
        Default::default(),
    );
    let mut h = AuthorityClientHost::offline(
        room,
        Sim {
            frame: 17,
            ..Default::default()
        },
        config(),
        5,
        0,
        &[ScopeId(1)],
    )
    .unwrap();
    assert!(h.receive_cut(part(1, 1)).unwrap());
    assert!(h.receive_cut(part(0, 1)).is_err());
    assert_eq!(h.prediction_state(), PredictionState::NeedsBaseline);
    assert!(h.simulation().is_none());
    h.install_baseline(Sim::default()).unwrap();
    for tick in 0..32 {
        h.receive_cut(part(tick, 1)).unwrap();
    }
    assert!(h.receive_cut(part(32, 1)).is_err());
    assert_eq!(h.prediction_state(), PredictionState::NeedsBaseline);
    assert!(h.reconcile(&RepeatLastInputPredictor).is_err());
}

#[test]
fn live_arena_sends_one_clear_at_the_delayed_target() {
    use crate::{input::NaraInputPredictor, rollback::contract_tests::portable_for};
    use nara_input::{
        FixedActionState, InputSeatId,
        replay::{FixedInputReplay, ReplayLog, ReplayObservation},
    };
    for delay in [0, 1, 3] {
        let mut manifest = crate::schema::manifest::fixture();
        manifest.max_seats = 1;
        let mut sim = portable_for(manifest.clone());
        let mut replay = FixedInputReplay::default();
        let mut log = ReplayLog::default();
        log.push_tick(
            1,
            std::time::Duration::from_millis(16),
            nara_input::RecordedActions::default(),
            ReplayObservation::digest_only([0; 32]),
        )
        .unwrap();
        replay
            .start_playback(log, |_| Ok(ReplayObservation::digest_only([0; 32])))
            .unwrap();
        replay.stop(&mut FixedActionState::default());
        sim.runner_mut()
            .app_mut()
            .world_mut()
            .unwrap()
            .insert_resource(replay);
        let mut arena = ArenaHost::new(
            sim,
            memory(),
            NaraInputPredictor,
            Default::default(),
            RollbackConfig {
                player_count: 1,
                initial_input_delay: delay,
                max_input_delay: 3,
                ..config()
            },
            manifest,
            1200,
        )
        .unwrap();
        for frame in 0..=u64::from(delay) + 1 {
            arena
                .advance_live(&[InputSeatId::PRIMARY], Timestamp(frame))
                .unwrap();
            let fixed = arena
                .simulation()
                .unwrap()
                .runner()
                .app()
                .world()
                .resource::<FixedActionState>();
            let reset = fixed.buffer_reset();
            assert!(!reset.all);
            assert_eq!(
                reset.seats.contains(&InputSeatId::PRIMARY),
                frame == u64::from(delay)
            );
        }
    }
}

#[test]
fn frozen_prediction_drains_only_committed_effects_before_replacement() {
    for retry in [false, true] {
        let server = memory();
        let room = ClientRoom::new(
            server.connect_local_client(vec![]),
            wire::SchemaTable::new(),
            Default::default(),
        );
        let mut host =
            AuthorityClientHost::offline(room, Sim::default(), config(), 5, 0, &[ScopeId(2)])
                .unwrap();
        for _ in 0..2 {
            host.advance(1, &RepeatLastInputPredictor).unwrap();
        }
        host.receive_cut(part(0, 2)).unwrap();
        host.reconcile(&RepeatLastInputPredictor).unwrap();
        assert_eq!(
            host.prediction().frontier().committed(),
            Some(CompletedTick(0))
        );
        if retry {
            assert!(
                host.settle(
                    0,
                    |s| Ok(&mut s.world),
                    |_| Err(NetError::InvalidConfig("retry"))
                )
                .is_err()
            );
            assert!(host.settlement.has_pending());
        }
        for tick in 1..=33 {
            if host.receive_cut(part(tick, 2)).is_err() {
                break;
            }
        }
        assert_eq!(host.prediction_state(), PredictionState::NeedsBaseline);
        let baseline = || Sim {
            frame: 1,
            ..Default::default()
        };
        assert!(host.install_baseline(baseline()).is_err());
        let mut sent = vec![];
        host.settle(
            0,
            |s| Ok(&mut s.world),
            |effects| {
                sent.extend(effects.iter().map(|e| e.settled_nara_tick));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(sent, [1]);
        assert!(!host.settlement.has_pending());
        host.install_baseline(baseline()).unwrap();
        assert_eq!(host.settlement.delivered_through(), 1);
    }
}

#[test]
fn baseline_reconciles_even_when_both_worlds_start_at_generation_zero() {
    use crate::participant::{AuthorityDomain, SettlementHook};
    struct Count(Arc<AtomicUsize>);
    impl SettlementHook for Count {
        fn id(&self) -> &'static str {
            "count"
        }
        fn settle(
            &self,
            _: &mut nara_ecs::World,
            _: u64,
            _: u64,
            _: AuthorityDomain,
        ) -> Result<Vec<SettledHostEffect>, NetError> {
            Ok(vec![])
        }
        fn reconcile_after_restore(&self, _: &mut nara_ecs::World, _: u64) -> Result<(), NetError> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }
    let server = memory();
    let room = ClientRoom::new(
        server.connect_local_client(vec![]),
        wire::SchemaTable::new(),
        Default::default(),
    );
    let mut host = AuthorityClientHost::offline(
        room,
        Sim {
            frame: 17,
            ..Default::default()
        },
        config(),
        5,
        0,
        &[ScopeId(1)],
    )
    .unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    host.settlement
        .register(Box::new(Count(count.clone())))
        .unwrap();
    host.settle(0, |s| Ok(&mut s.world), |_| Ok(())).unwrap();
    let before = count.load(Ordering::Relaxed);
    assert!(host.receive_cut(part(0, 1)).is_err());
    host.install_baseline(Sim::default()).unwrap();
    for _ in 0..2 {
        host.settle(0, |s| Ok(&mut s.world), |_| Ok(())).unwrap();
    }
    assert_eq!(count.load(Ordering::Relaxed), before + 1);
}

#[test]
fn arena_cached_cut_survives_prediction_and_resumes_with_verified_watermark() {
    use crate::{
        drivers::{BulkSendStatus, FramedEndpoint},
        input::NaraInputPredictor,
        rollback::{RollbackFrameBudget, contract_tests::portable_for},
    };
    let server = memory();
    let client = ClientAsDriver::new(server.connect_local_client(vec![]));
    let id = client.session_id();
    let m = crate::schema::manifest::fixture();
    let mut host = ArenaHost::new(
        portable_for(m.clone()),
        FramedEndpoint::wrap(server, Default::default()),
        NaraInputPredictor,
        Default::default(),
        config(),
        m.clone(),
        1200,
    )
    .unwrap();
    let mut peer = ArenaHost::new(
        portable_for(m.clone()),
        FramedEndpoint::wrap(client, Default::default()),
        NaraInputPredictor,
        Default::default(),
        RollbackConfig {
            local_player: 1,
            ..config()
        },
        m.clone(),
        1200,
    )
    .unwrap();
    let now = Timestamp(0);
    host.poll(now, Default::default());
    peer.poll(now, Default::default());
    host.bind_peer_player(id, 1, &m).unwrap();
    peer.bind_peer_player(id, 0, &m).unwrap();
    let (frame, anchor) = host.cache_settled_checkpoint().unwrap();
    host.advance(Default::default(), now).unwrap();
    assert!(!host.session().is_live_world_settled());
    assert!(host.cache_settled_checkpoint().is_err());
    assert_eq!(
        host.queue_cached_checkpoint(id, 7).unwrap(),
        (frame, anchor)
    );
    assert!(
        host.send_control(id, OutboundMessage::reliable_bulk(vec![0]), now)
            .is_err()
    );
    host.send_control(id, OutboundMessage::reliable_ordered(vec![1]), now)
        .unwrap();
    let budget = RollbackFrameBudget {
        max_bulk_chunks: 1,
        ..Default::default()
    };
    let mut snapshot = None;
    for _ in 0..100 {
        let mut tick = budget.begin(now);
        let status = host.send_bulk_paced(&mut tick, || now, id, 7).unwrap();
        assert_eq!(
            host.send_bulk_paced(&mut tick, || now, id, 7),
            Ok(BulkSendStatus::Deferred)
        );
        assert_eq!(tick.metrics().bulk_chunks, 1);
        host.flush(now);
        let poll = peer.poll(now, Default::default());
        assert_eq!(poll.bulk.len(), 1);
        assert!(poll.control.iter().all(|m| m.lane == Lane::ReliableOrdered));
        let mut pending = poll.bulk.into_iter();
        assert!(
            peer.receive_bulk_paced(&mut tick, || now, &mut pending)
                .unwrap()
                .is_none()
        );
        assert_eq!(pending.len(), 1);
        snapshot = peer
            .receive_bulk_paced(&mut budget.begin(now), || now, &mut pending)
            .unwrap();
        if snapshot.is_some() {
            assert_eq!(status, BulkSendStatus::Completed);
            break;
        } else {
            assert_eq!(status, BulkSendStatus::Sent);
        }
    }
    let mut snapshot = snapshot.unwrap();
    let policy = ArenaRosterPolicy {
        reserved_players: 2,
        frame,
        anchor,
        bridge: vec![],
        delivered_through: frame.get(),
    };
    snapshot.anchor.frame = BeforeFrame(9);
    assert!(peer.resume_bulk(&snapshot, &policy).is_err());
    snapshot.anchor.frame = frame;
    assert_eq!(peer.resume_bulk(&snapshot, &policy).unwrap(), frame);
    assert_eq!(host.bulk_reservations(id), (0, 0));
    host.queue_cached_checkpoint(id, 8).unwrap();
    let deadline = Timestamp(crate::drivers::BulkTransferLimits::default().timeout_micros);
    host.poll(deadline, Default::default());
    assert_eq!(host.bulk_reservations(id), (0, 0));
    let mut tick = budget.begin(deadline);
    assert_eq!(
        host.send_bulk_paced(&mut tick, || deadline, id, 8),
        Ok(BulkSendStatus::Expired)
    );
    assert_eq!(
        host.send_bulk_chunk(id, 8),
        Ok(BulkSendStatus::UnknownTransfer)
    );
    assert_eq!(tick.metrics().bulk_chunks, 0);
    host.queue_cached_checkpoint(id, 9).unwrap();
    host.disconnect(id, DisconnectReason::LocalClose(0));
    assert_eq!(host.bulk_reservations(id), (0, 0));
    assert!(host.queue_cached_checkpoint(id, 10).is_err());
    peer.poll(deadline, Default::default());
    assert!(peer.resume_bulk(&snapshot, &policy).is_err());
}
#[test]
fn waiting_across_display_frames_consumes_each_edge_once() {
    use crate::rollback::RollbackFrameBudget;
    let server = memory();
    let client = ClientAsDriver::new(server.connect_local_client(vec![]));
    let id = client.session_id();
    let m = crate::schema::manifest::fixture();
    let mut host = ArenaHost::new(
        Sim::default(),
        client,
        RepeatLastInputPredictor,
        0,
        config(),
        m.clone(),
        1200,
    )
    .unwrap();
    let mut remote = ArenaHost::new(
        Sim::default(),
        server,
        RepeatLastInputPredictor,
        0,
        RollbackConfig {
            local_player: 1,
            ..config()
        },
        m.clone(),
        1200,
    )
    .unwrap();
    let now = Timestamp::ZERO;
    remote.poll(now, Default::default());
    host.poll(now, Default::default());
    host.bind_peer_player(id, 1, &m).unwrap();
    remote.bind_peer_player(id, 0, &m).unwrap();
    for _ in 0..config().max_prediction {
        host.advance(0, now).unwrap();
    }
    let mut edges = [1, 2, 4, 8, 16, 32].into_iter();
    let budget = RollbackFrameBudget::default();
    let frozen = host.session().current_frame();
    for _ in 0..3 {
        assert_eq!(
            host.advance_paced(&mut budget.begin(now), || now, || edges.next().unwrap())
                .unwrap(),
            Some(AdvanceOutcome::WaitingForInputs)
        );
        assert_eq!(edges.len(), 5);
        assert_eq!(host.session().current_frame(), frozen);
    }
    for _ in 0..2 {
        remote.advance(0, now).unwrap();
    }
    remote.flush(now);
    host.poll(now, Default::default());
    for (remaining, total) in [(5, 1), (4, 3)] {
        host.advance_paced(&mut budget.begin(now), || now, || edges.next().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(edges.len(), remaining);
        assert_eq!(host.simulation().unwrap().value, total);
    }
}

#[test]
fn waiting_frame_keeps_bounded_network_progress_without_retrying_inputs() {
    use crate::rollback::RollbackFrameBudget;
    let mut server = memory();
    let client = ClientAsDriver::new(server.connect_local_client(vec![]));
    let id = client.session_id();
    let m = crate::schema::manifest::fixture();
    let mut host = ArenaHost::new(
        Sim::default(),
        client,
        RepeatLastInputPredictor,
        0,
        config(),
        m.clone(),
        1200,
    )
    .unwrap();
    let now = Timestamp(0);
    let _ = server.poll(now, &mut vec![], Default::default());
    host.poll(now, Default::default());
    host.bind_peer_player(id, 1, &m).unwrap();
    let budget = RollbackFrameBudget {
        max_live_steps: 10,
        max_poll_events: 1,
        max_poll_bytes: 2,
        ..Default::default()
    };
    let mut frame = budget.begin(now);
    for _ in 0..10 {
        if host.advance_paced(&mut frame, || now, || 0).unwrap()
            == Some(AdvanceOutcome::WaitingForInputs)
        {
            break;
        }
    }
    assert!(frame.metrics().waiting_for_inputs);
    assert!(
        host.advance_paced(&mut frame, || now, || panic!("busy loop"))
            .unwrap()
            .is_none()
    );
    for i in 0..2 {
        server
            .try_send(id, OutboundMessage::reliable_ordered(vec![i; 2]), now)
            .unwrap();
    }
    server.flush(now);
    let p = host.poll_paced(&mut frame, || now).unwrap();
    assert_eq!(p.control.len(), 1);
    assert_eq!(frame.metrics().poll_bytes, 2);
    assert!(host.poll_paced(&mut frame, || now).is_none());
    assert_eq!(
        host.poll_paced(&mut budget.begin(now), || now)
            .unwrap()
            .control
            .len(),
        1
    );
}
