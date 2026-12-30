use std::{
    any::Any,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use nara_app::{
    App, CoreStage, FixedBytes, FixedCapturedResource, FixedCheckpointError,
    FixedResourceCheckpoint, FixedRestorePhase, FixedTime, SpatialDiscontinuity,
};
use nara_core::DeterministicRng;
use nara_ecs::{ChildOf, Entity, Resource, World};
use nara_input::{ActionContext, ActionId, ActionValue, InputPlugin, InputSeatId, RecordedActions};
use nara_net::{
    NetError,
    input::QuantizedInputFrame as Input,
    participant::{CheckpointParticipant, ParticipantSlot},
    rollback::{
        CanonicalDigest, DesyncForensicsRecorder, DesyncForensicsReport, DivergenceStatus,
        ForensicsConfig, ForensicsEpoch, NaraSimulation, RollbackIdentity, RollbackRng,
        RollbackTracked, RollbackWorldRunner, StepTick, SubsystemDigestBreakdown, SubsystemRawKey,
    },
    sync_test::SyncTest,
};
use nara_scene_data::spatial::{SpatialPlugin, Transform};
use reelback_core::{
    BeforeFrame, CheckpointAnchor, ChecksumBasis, CompletedTick, EntityKey, RollbackBackend,
    SimulationPass,
};

#[derive(Resource, Default)]
struct TimelineProbe(u64);

// Exercise the existing timeline key in a stand-in descriptor without a dependency on animation.
impl FixedResourceCheckpoint for TimelineProbe {
    const KEY: &'static str = "nara.timeline.v1";

    fn capture(&self, _: &World) -> Result<FixedCapturedResource, FixedCheckpointError> {
        let value = self.0;
        Ok(FixedCapturedResource {
            preflight: None,
            restore: Box::new(move |world, phase| {
                if phase == FixedRestorePhase::Write {
                    world.resource_mut::<TimelineProbe>().0 = value;
                }
                Ok(())
            }),
        })
    }

    fn encode(&self, _: &World, out: &mut FixedBytes<'_>) {
        out.u64(self.0);
    }
}

#[derive(Resource, Clone, Default, PartialEq)]
struct Game(u64);

#[derive(Resource, Default)]
struct ParticipantValue(u64);

struct NavigationParticipant(Arc<AtomicUsize>);

impl CheckpointParticipant for NavigationParticipant {
    fn id(&self) -> &'static str {
        "navigation-2d"
    }
    fn capture_into(&self, world: &mut World, slot: &mut ParticipantSlot) -> Result<(), NetError> {
        *slot = Some(Box::new(world.resource::<ParticipantValue>().0));
        Ok(())
    }
    fn preflight_restore(&self, _: &World, slot: &dyn Any) -> Result<(), NetError> {
        if slot.is::<u64>() {
            Ok(())
        } else {
            Err(NetError::InvalidConfig("participant slot"))
        }
    }
    fn restore(&self, world: &mut World, slot: &dyn Any) -> Result<(), NetError> {
        world.resource_mut::<ParticipantValue>().0 = *slot.downcast_ref::<u64>().unwrap();
        Ok(())
    }
    fn recycle(&self, _: &mut World, slot: &mut ParticipantSlot) {
        *slot = None;
    }
    fn digest(&self, world: &World, digest: &mut CanonicalDigest) -> Result<(), NetError> {
        self.0.fetch_add(1, Ordering::Relaxed);
        digest.push_u64(world.resource::<ParticipantValue>().0);
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
enum Change {
    Rng,
    Spatial,
    Timeline,
    Game,
    Participant,
    #[cfg(feature = "nav-2d")]
    Nav,
}

const TARGET: u64 = 7;

fn simulation(changes: &'static [Change], encodes: Arc<AtomicUsize>) -> NaraSimulation<Input> {
    let mut app = App::new();
    app.add_plugins((InputPlugin, SpatialPlugin)).unwrap();
    #[cfg(feature = "nav-2d")]
    app.add_plugins((nara_asset::AssetPlugin, nara_nav::Nav2dPlugin))
        .unwrap();
    #[cfg(feature = "nav-3d")]
    {
        #[cfg(not(feature = "nav-2d"))]
        app.add_plugins(nara_asset::AssetPlugin).unwrap();
        app.add_plugins(nara_nav::Nav3dPlugin).unwrap();
    }
    app.init_resource::<TimelineProbe>()
        .unwrap()
        .init_resource::<Game>()
        .unwrap()
        .init_resource::<ParticipantValue>()
        .unwrap();
    app.register_resource_checkpoint::<TimelineProbe>().unwrap();
    let world = app.world_mut().unwrap();
    let parent_key = RollbackIdentity(EntityKey::try_from_raw(4, 1).unwrap());
    let parent = world
        .spawn((
            parent_key,
            parent_key.spatial_identity(),
            Transform::from_xyz(2.0, -3.0, 5.0),
        ))
        .id();
    let key = RollbackIdentity(EntityKey::try_from_raw(5, 2).unwrap());
    let entity = world
        .spawn((
            RollbackTracked,
            key,
            key.spatial_identity(),
            Transform::from_rotation_z(0.4),
            SpatialDiscontinuity::default(),
            ChildOf(parent),
        ))
        .id();
    #[cfg(feature = "nav-2d")]
    world
        .entity_mut(entity)
        .insert(nara_nav::NavObstacle2d::circle(0.5));

    app.add_systems(CoreStage::FixedUpdate, move |world: &mut World| {
        if world.resource::<FixedTime>().tick() == TARGET {
            apply_changes(world, entity, changes);
        }
    })
    .unwrap();
    let mut runner = RollbackWorldRunner::new(app).unwrap();
    runner
        .register_resource::<Game>("score", |game, digest| {
            digest.push_u64(game.0 & 1);
            Ok(())
        })
        .unwrap();
    runner
        .register_digest("score", |world, digest| {
            digest.push_u64(world.resource::<Game>().0);
            Ok(())
        })
        .unwrap();
    runner
        .register_participant(NavigationParticipant(encodes))
        .unwrap();
    NaraSimulation::new(runner).unwrap()
}

fn apply_changes(world: &mut World, entity: Entity, changes: &[Change]) {
    for change in changes {
        match change {
            Change::Rng => world.resource_mut::<RollbackRng>().0 = DeterministicRng::from_seed(19),
            Change::Spatial => world
                .get_mut::<SpatialDiscontinuity>(entity)
                .unwrap()
                .bump(),
            Change::Timeline => world.resource_mut::<TimelineProbe>().0 += 1,
            Change::Game => world.resource_mut::<Game>().0 += 2,
            Change::Participant => world.resource_mut::<ParticipantValue>().0 += 1,
            #[cfg(feature = "nav-2d")]
            Change::Nav => {
                world
                    .get_mut::<nara_nav::NavObstacle2d>(entity)
                    .unwrap()
                    .radius += 0.25
            }
        }
    }
}

fn tape<const N: usize>() -> [[Input; 2]; N] {
    let input = |seat, name| {
        let actions = RecordedActions::from_parts(
            [(
                InputSeatId::new(seat),
                ActionId::new(name).unwrap(),
                ActionContext::gameplay(),
                ActionValue::pressed(),
            )],
            [],
            [],
        )
        .unwrap();
        Input::from_recorded_actions(&actions, false, vec![]).unwrap()
    };
    std::array::from_fn(|tick| {
        [
            input(0, "run"),
            if tick % 2 == 0 {
                input(1, "aim")
            } else {
                Input::default()
            },
        ]
    })
}

#[test]
fn complex_world_has_identical_roots_and_a_single_participant_encode_per_pass() {
    let encodes = Arc::new(AtomicUsize::new(0));
    let mut sim = simulation(&[Change::Rng, Change::Game], Arc::clone(&encodes));
    let mut slot = None;
    sim.capture(&mut slot).unwrap();
    for (frame, inputs) in tape::<12>().iter().enumerate() {
        sim.step(BeforeFrame(frame as u64), inputs).unwrap();
        let prior = encodes.load(Ordering::Relaxed);
        let breakdown = sim.canonical_digest_with_leaves().unwrap();
        assert_eq!(encodes.load(Ordering::Relaxed), prior + 1);
        assert_eq!(breakdown.root, sim.runner().canonical_digest().unwrap());
        assert_eq!(
            breakdown.physics.is_some(),
            cfg!(any(feature = "physics-2d", feature = "physics-3d"))
        );
        assert!(
            breakdown
                .leaves()
                .any(|leaf| leaf.raw_key == SubsystemRawKey::FixedPlugin(TimelineProbe::KEY))
        );
        assert!(breakdown.leaves().any(|leaf| leaf.raw_key
            == SubsystemRawKey::Registration {
                kind: "resource",
                key: "score"
            }));
    }
    sim.restore(slot.as_ref().unwrap()).unwrap();
    assert_eq!(
        sim.canonical_digest_with_leaves().unwrap().root,
        sim.state_digest().unwrap()
    );
    sim.recycle_slot(&mut slot);
}

#[cfg(any(feature = "physics-2d", feature = "physics-3d"))]
#[test]
fn solver_and_component_digests_keep_canonical_root_parity() {
    let mut app = App::new();
    app.add_plugins((InputPlugin, SpatialPlugin)).unwrap();
    #[cfg(feature = "physics-2d")]
    {
        use nara_physics2d::{Collider2d, Physics2dPlugin, RigidBody2d};
        app.add_plugins(Physics2dPlugin).unwrap();
        let id = RollbackIdentity(EntityKey::try_from_raw(2, 0).unwrap());
        app.world_mut().unwrap().spawn((
            id,
            id.spatial_identity(),
            RigidBody2d::Dynamic,
            Collider2d::circle(0.5),
            Transform::from_xyz(0.5, 2.0, 0.0),
        ));
    }
    #[cfg(feature = "physics-3d")]
    {
        use nara_physics3d::{Collider3d, Physics3dPlugin, RigidBody3d};
        app.add_plugins(Physics3dPlugin).unwrap();
        let id = RollbackIdentity(EntityKey::try_from_raw(3, 0).unwrap());
        app.world_mut().unwrap().spawn((
            id,
            id.spatial_identity(),
            RigidBody3d::Dynamic,
            Collider3d::Cuboid {
                half_extents: nara_core::Vec3::splat(0.5),
            },
            Transform::from_xyz(0.25, 3.0, 0.0),
        ));
    }
    let mut sim = NaraSimulation::<Input>::new(RollbackWorldRunner::new(app).unwrap()).unwrap();
    let mut before = sim.canonical_digest_with_leaves().unwrap();
    for frame in 0..4 {
        sim.step(BeforeFrame(frame), &[Input::default()]).unwrap();
        let after = sim.canonical_digest_with_leaves().unwrap();
        assert_eq!(after.root, sim.state_digest().unwrap());
        assert_ne!(after.physics.unwrap(), before.physics.unwrap());
        assert!(
            after
                .participants
                .iter()
                .all(|leaf| leaf.subsystem == "physics")
        );
        assert_eq!(
            after.participants.len(),
            usize::from(cfg!(feature = "physics-2d")) + usize::from(cfg!(feature = "physics-3d"))
        );
        before = after;
    }
}

#[test]
fn identifies_each_changed_leaf_exactly_and_reports_simultaneous_changes() {
    use SubsystemRawKey::{Builtin, FixedPlugin, Participant, Registration};
    type ExpectedLeaf = (&'static str, SubsystemRawKey);
    type Case = (&'static [Change], &'static [ExpectedLeaf]);
    let cases: &[Case] = &[
        (&[Change::Rng], &[("clock/input", Builtin("clock/input"))]),
        (
            &[Change::Spatial],
            &[("ecs/spatial", Builtin("ecs/spatial"))],
        ),
        (
            &[Change::Timeline],
            &[("timeline", FixedPlugin(TimelineProbe::KEY))],
        ),
        (
            &[Change::Game],
            &[(
                "game",
                Registration {
                    kind: "game",
                    key: "score",
                },
            )],
        ),
        (
            &[Change::Participant],
            &[("nav", Participant("navigation-2d"))],
        ),
        #[cfg(feature = "nav-2d")]
        (
            &[Change::Nav],
            &[(
                "nav",
                Registration {
                    kind: "navigation",
                    key: "2d",
                },
            )],
        ),
        (
            &[Change::Rng, Change::Game, Change::Timeline],
            &[
                ("clock/input", Builtin("clock/input")),
                (
                    "game",
                    Registration {
                        kind: "game",
                        key: "score",
                    },
                ),
                ("timeline", FixedPlugin(TimelineProbe::KEY)),
            ],
        ),
    ];
    let tape = tape::<12>();
    let harness = SyncTest::new(23, tape.len());
    let record = |changes| {
        harness
            .record_forensics(
                simulation(changes, Arc::default()),
                &tape,
                ForensicsConfig::default(),
            )
            .unwrap()
    };
    let baseline = record(&[]);
    for &(changes, expected) in cases {
        let remote = record(changes);
        let report = DesyncForensicsReport::compare(&baseline, &remote);
        assert_eq!(report.status, DivergenceStatus::Diverged, "{changes:?}");
        assert_eq!(report.first_divergent_tick, Some(CompletedTick(TARGET - 1)));
        assert_eq!(report.first_divergent_nara_tick, Some(TARGET));
        assert_eq!(report.last_matching_tick, Some(CompletedTick(TARGET - 2)));
        assert!(report.inputs_matched);
        assert_eq!(report.inputs.len(), 2);
        assert_eq!(
            report
                .differing_leaves
                .iter()
                .map(|leaf| (leaf.subsystem, leaf.raw_key))
                .collect::<Vec<_>>(),
            expected,
            "{changes:?}"
        );
        for context in [report.local_context, report.remote_context] {
            assert_eq!(
                context
                    .iter()
                    .map(|tick| tick.tick.nara_tick)
                    .collect::<Vec<_>>(),
                (TARGET - 4..=TARGET + 4).collect::<Vec<_>>()
            );
        }
    }
}

fn epoch() -> ForensicsEpoch {
    ForensicsEpoch {
        basis: ChecksumBasis::new(17, BeforeFrame(0)),
        anchor: None,
    }
}

fn record(
    recorder: &mut DesyncForensicsRecorder,
    epoch: ForensicsEpoch,
    tick: u64,
    root: u8,
    input: &[u8],
) {
    recorder
        .record_settled(
            epoch,
            StepTick {
                completed_tick: CompletedTick(tick),
                nara_tick: tick + 1,
                restore_generation: 0,
                pass: SimulationPass::Live,
            },
            &[b"local", input],
            Some(SubsystemDigestBreakdown {
                root: [root; 32],
                clock_input: [root; 32],
                ..Default::default()
            }),
        )
        .unwrap();
}

#[test]
fn retention_and_prefix_search_find_a_transient_divergence_in_a_wrapped_ring() {
    let config = ForensicsConfig {
        max_ticks: 36_000,
        ..Default::default()
    };
    let mut local = DesyncForensicsRecorder::new(config);
    let mut remote = DesyncForensicsRecorder::new(config);
    for tick in 0..37_000 {
        record(&mut local, epoch(), tick, 0, b"remote");
        record(
            &mut remote,
            epoch(),
            tick,
            u8::from(tick == 35_991),
            b"remote",
        );
    }
    assert_eq!(local.records().len(), 36_000);
    assert!(local.get(CompletedTick(999)).is_none());
    assert_eq!(
        local.records().next().unwrap().tick.completed_tick,
        CompletedTick(1_000)
    );
    assert_eq!(
        local.records().last().unwrap().digest,
        remote.records().last().unwrap().digest
    );
    let start = Instant::now();
    let report = DesyncForensicsReport::compare(&local, &remote);
    let elapsed = start.elapsed();
    println!("compared 36,000 retained ticks in {elapsed:?}");
    assert!(
        elapsed < Duration::from_millis(25),
        "comparison took {elapsed:?}"
    );
    assert_eq!(report.status, DivergenceStatus::Diverged);
    assert_eq!(report.first_divergent_tick, Some(CompletedTick(35_991)));
    assert_eq!(report.last_matching_tick, Some(CompletedTick(35_990)));
    assert_eq!(report.local_context.len(), 9);
}

#[test]
fn bounded_inputs_preserve_equality_and_diff_evidence() {
    let config = ForensicsConfig {
        max_input_bytes_per_tick: 6,
        ..Default::default()
    };
    let mut local = DesyncForensicsRecorder::new(config);
    let mut remote = DesyncForensicsRecorder::new(config);
    record(&mut local, epoch(), 0, 0, b"remote-a");
    record(&mut remote, epoch(), 0, 1, b"remote-b");
    let report = DesyncForensicsReport::compare(&local, &remote);
    assert_eq!(report.first_divergent_tick, Some(CompletedTick(0)));
    assert!(!report.inputs_matched);
    assert!(report.inputs[0].matched);
    assert!(!report.inputs[1].matched);
    for bytes in [&report.inputs[1].local, &report.inputs[1].remote] {
        let bytes = bytes.as_ref().unwrap();
        assert_eq!(bytes.bytes.as_ref(), b"r");
        assert_eq!(bytes.encoded_len, Some(8));
    }
}

#[test]
fn gaps_eviction_partial_overlap_and_epoch_changes_are_distinguished() {
    let config = ForensicsConfig {
        digest_interval: 3,
        max_ticks: 8,
        ..Default::default()
    };
    let mut local = DesyncForensicsRecorder::new(config);
    let mut remote = DesyncForensicsRecorder::new(config);
    for tick in 0..10 {
        record(&mut local, epoch(), tick, 0, b"");
        record(&mut remote, epoch(), tick, u8::from(tick >= 4), b"");
    }
    let report = DesyncForensicsReport::compare(&local, &remote);
    assert_eq!(
        report.status,
        DivergenceStatus::EvictedOrIntervalGap {
            narrowest_range: CompletedTick(4)..=CompletedTick(6)
        }
    );
    assert_eq!(report.last_matching_tick, Some(CompletedTick(3)));
    assert_eq!(report.first_divergent_tick, None);

    let mut late = DesyncForensicsRecorder::new(config);
    for tick in 4..10 {
        record(&mut late, epoch(), tick, 0, b"");
    }
    assert_eq!(
        DesyncForensicsReport::compare(&local, &late).status,
        DivergenceStatus::Matched
    );

    let mut evicted = DesyncForensicsRecorder::new(config);
    for tick in 0..10 {
        record(&mut evicted, epoch(), tick, u8::from(tick == 0), b"");
    }
    assert_eq!(
        DesyncForensicsReport::compare(&local, &evicted).status,
        DivergenceStatus::EvictedOrIntervalGap {
            narrowest_range: CompletedTick(0)..=CompletedTick(0)
        }
    );

    let anchor = CheckpointAnchor {
        basis: epoch().basis,
        running_prefix: [9; 32],
    };
    record(
        &mut remote,
        ForensicsEpoch {
            anchor: Some(anchor),
            ..epoch()
        },
        10,
        0,
        b"",
    );
    assert_eq!(remote.records().len(), 1);
    assert_eq!(
        DesyncForensicsReport::compare(&local, &remote).status,
        DivergenceStatus::BasisMismatch
    );
    let rotated = ForensicsEpoch {
        basis: ChecksumBasis::new(18, BeforeFrame(11)),
        anchor: None,
    };
    record(&mut remote, rotated, 11, 0, b"");
    assert_eq!(remote.records().len(), 1);
    assert_eq!(remote.epoch(), Some(rotated));
    assert_eq!(
        DesyncForensicsReport::compare(&local, &remote).status,
        DivergenceStatus::BasisMismatch
    );
    assert_eq!(
        DesyncForensicsReport::compare(&local, &DesyncForensicsRecorder::new(config)).status,
        DivergenceStatus::InsufficientOverlap
    );
}

#[cfg(feature = "simnet")]
mod arena {
    use super::*;
    use nara_ecs::{Res, ResMut};
    use nara_input::FixedActionState;
    use nara_net::{
        input::{NaraInputPredictor, QUANTIZED_INPUT_LAYOUT_VERSION},
        participant::AuthorityDomain,
        portable::PortableState,
        reelback::{
            simnet::{LinkProfile, SimDriver, SimNetwork},
            wire::SchemaTable,
        },
        rollback::{PortableSetup, StagedEffects, StepObservation},
        rooms::{ArenaHost, ArenaRosterPolicy},
        schema::{HostManifest, NetMode},
    };
    use reelback_core::{
        AbortDisposition, AdvanceOutcome, ArenaRoomError, ArenaRoomEvent, CheckpointDelayPolicy,
        DesyncPolicy, NoopTelemetrySink, ReconcileOutcome, RollbackAbortReason, RollbackConfig,
        RollbackSession, Timestamp,
    };

    const STEP: Duration = Duration::from_millis(16);
    const CLEAN: LinkProfile = LinkProfile {
        one_way_latency_us: 0,
        jitter_us: 0,
        ..LinkProfile::lan()
    };
    type Host = ArenaHost<NaraSimulation<Input>, Input, SimDriver, NaraInputPredictor>;

    fn manifest(players: usize) -> HostManifest {
        HostManifest {
            mode: NetMode::Arena,
            fixed_dt_nanos: STEP.as_nanos() as u64,
            seed: 53,
            input_layout_version: QUANTIZED_INPUT_LAYOUT_VERSION,
            max_seats: players as u16,
            schema_fingerprint: SchemaTable::new().fingerprint(),
            content_digest: [0; 32],
            ai_nav_digest: [0; 32],
            dictionary_digest: [0; 32],
            quantization_version: 1,
            physics_backend_tag: 0,
            physics_ppm_2d: 0.0,
            capacity_3d: Default::default(),
        }
    }

    #[derive(Resource, Default)]
    struct Cues(Vec<u64>);

    #[derive(Resource, Default, Clone, Copy)]
    enum Fault {
        #[default]
        None,
        ReplayStep,
        LiveDigest,
        Desync,
    }

    fn basic_runner() -> Result<RollbackWorldRunner, NetError> {
        let mut app = App::new();
        app.add_plugins(InputPlugin).unwrap();
        app.insert_resource(FixedTime::new(STEP).unwrap())?;
        RollbackWorldRunner::new(app)
    }

    fn cue_simulation() -> NaraSimulation<Input> {
        let mut app = App::new();
        app.add_plugins(InputPlugin)
            .unwrap()
            .insert_resource(FixedTime::new(STEP).unwrap())
            .unwrap()
            .init_resource::<Cues>()
            .unwrap()
            .init_resource::<Fault>()
            .unwrap()
            .add_systems(
                CoreStage::FixedUpdate,
                |time: Res<FixedTime>,
                 actions: Res<FixedActionState>,
                 mut cues: ResMut<Cues>,
                 mut effects: ResMut<StagedEffects>,
                 fault: Res<Fault>| {
                    let tick = time.tick();
                    let active = actions.for_seat(InputSeatId::new(1)).pressed("cue");
                    cues.0.clear();
                    if active && tick % 2 == 1 {
                        cues.0.push(tick);
                    }
                    if active && tick == 3 && matches!(*fault, Fault::ReplayStep) {
                        assert!(
                            effects
                                .emit(EntityKey::try_from_raw(1, 0).unwrap(), "", vec![])
                                .is_err()
                        );
                    }
                },
            )
            .unwrap();
        let mut runner = RollbackWorldRunner::new(app).unwrap();
        runner
            .register_digest("fault", |world, digest| {
                if matches!(world.resource::<Fault>(), Fault::LiveDigest)
                    && world.resource::<FixedTime>().tick() == 5
                {
                    return Err(NetError::InvalidConfig("live digest fault"));
                }
                digest.push_bool(
                    matches!(world.resource::<Fault>(), Fault::Desync)
                        && world.resource::<FixedTime>().tick() >= 2,
                );
                Ok(())
            })
            .unwrap();
        NaraSimulation::new(runner).unwrap()
    }

    fn host(sim: NaraSimulation<Input>, driver: SimDriver, players: usize, local: usize) -> Host {
        let manifest = manifest(players);
        let (_, config) = crate::scenario::setup(STEP, players, 12, 0);
        ArenaHost::new(
            sim,
            driver,
            NaraInputPredictor,
            Input::default(),
            RollbackConfig {
                match_seed: manifest.seed,
                local_player: local,
                desync_policy: DesyncPolicy::DetectAndReport,
                ..config
            },
            manifest,
            1200,
        )
        .unwrap()
    }

    fn pump(host: &mut Host, now: Timestamp) -> Vec<ArenaRoomEvent<NetError>> {
        let events = host.poll(now, Default::default()).events;
        for event in &events {
            if let ArenaRoomEvent::PeerConnected { session_id } = event {
                host.bind_peer_player(
                    *session_id,
                    1 - host.session().config().local_player,
                    &manifest(2),
                )
                .unwrap();
            }
        }
        events
    }

    fn cue_input() -> Input {
        let actions = RecordedActions::from_parts(
            [(
                InputSeatId::new(1),
                ActionId::new("cue").unwrap(),
                ActionContext::gameplay(),
                ActionValue::pressed(),
            )],
            [],
            [],
        )
        .unwrap();
        Input::from_recorded_actions(&actions, false, vec![]).unwrap()
    }

    #[test]
    fn arena_capture_tracks_committed_replay_even_when_the_live_digest_fails() {
        for fault in [Fault::None, Fault::ReplayStep, Fault::LiveDigest] {
            let net = SimNetwork::new(6);
            let left = net.create_endpoint();
            let right = net.create_endpoint();
            net.connect_pair(&left, &right, CLEAN, CLEAN);
            let mut local = host(cue_simulation(), left, 2, 0);
            let mut remote = host(cue_simulation(), right, 2, 1);
            let now = Timestamp(10);
            pump(&mut local, now);
            pump(&mut remote, now);
            local.set_step_observer(|world, _| world.resource::<Cues>().0.clone());
            local.enable_forensics(ForensicsConfig::default());
            remote.enable_forensics(ForensicsConfig::default());

            for _ in 0..4 {
                local.advance(Input::default(), now).unwrap();
            }
            assert_eq!(local.forensics().unwrap().records().len(), 4);
            assert_eq!(local.forensics().unwrap().settled_through(), None);
            let old = local.forensics().unwrap().clone();
            assert_eq!(
                DesyncForensicsReport::compare(&old, &old).status,
                DivergenceStatus::InsufficientOverlap
            );
            for _ in 0..4 {
                pump(&mut remote, now);
                remote.advance(cue_input(), now).unwrap();
            }
            let events = pump(&mut local, Timestamp(20));
            assert!(events.iter().any(|event| matches!(
                event,
                ArenaRoomEvent::RemoteInputReceived {
                    frame: BeforeFrame(0),
                    mispredicted: true,
                    ..
                }
            )));
            *local
                .simulation_mut()
                .unwrap()
                .runner_mut()
                .app_mut()
                .world_mut()
                .unwrap()
                .resource_mut::<Fault>() = fault;
            let outcome = local.advance(Input::default(), Timestamp(20));
            let steps = local.drain_step_observations::<Vec<u64>>().unwrap();
            assert!(
                local
                    .drain_step_observations::<Vec<u64>>()
                    .unwrap()
                    .is_empty()
            );

            if matches!(fault, Fault::ReplayStep) {
                assert!(matches!(
                    outcome,
                    Err(NetError::Arena(ArenaRoomError::RollbackAborted))
                ));
                assert_eq!(local.session().total_replay_steps(), 0);
                assert_eq!(local.session().current_frame(), BeforeFrame(4));
                assert_eq!(steps.len(), 4);
                assert!(
                    steps
                        .iter()
                        .all(|step| step.tick.pass == SimulationPass::Live
                            && step.tick.restore_generation == 0
                            && step.value.is_empty())
                );
                assert_eq!(
                    local
                        .forensics()
                        .unwrap()
                        .records()
                        .cloned()
                        .collect::<Vec<_>>(),
                    old.records().cloned().collect::<Vec<_>>()
                );
                assert!(
                    !local
                        .poll(Timestamp(21), Default::default())
                        .reconciled_before_abort
                );
                continue;
            }

            let live_succeeded = matches!(fault, Fault::None);
            let end = if live_succeeded { 5 } else { 4 };
            assert_eq!(local.session().current_frame(), BeforeFrame(end));
            assert_eq!(local.session().total_replay_steps(), 4);
            assert_eq!(steps.len(), end as usize);
            for (row, step) in steps.iter().enumerate() {
                let nara_tick = row as u64 + 1;
                assert_eq!(step.tick.completed_tick, CompletedTick(row as u64));
                assert_eq!(step.tick.nara_tick, nara_tick);
                assert_eq!(step.tick.restore_generation, 1);
                if nara_tick <= 4 {
                    assert_eq!(step.tick.pass, SimulationPass::Replay);
                    assert_eq!(
                        step.value,
                        if nara_tick % 2 == 1 {
                            vec![nara_tick]
                        } else {
                            vec![]
                        }
                    );
                } else {
                    assert_eq!(step.tick.pass, SimulationPass::Live);
                }
            }
            let trace = local.forensics().unwrap();
            assert_eq!(trace.records().len(), end as usize);
            assert_eq!(trace.settled_through(), Some(CompletedTick(3)));
            assert_eq!(
                trace.get(CompletedTick(0)).unwrap().tick.restore_generation,
                1
            );
            assert_ne!(
                trace.get(CompletedTick(0)).unwrap().inputs,
                old.get(CompletedTick(0)).unwrap().inputs
            );
            let report = DesyncForensicsReport::compare(trace, remote.forensics().unwrap());
            assert_eq!(report.status, DivergenceStatus::Matched);
            assert_eq!(report.last_matching_tick, Some(CompletedTick(3)));

            if live_succeeded {
                assert!(matches!(
                    outcome,
                    Ok(AdvanceOutcome::Advanced {
                        replayed_steps: 4,
                        ..
                    })
                ));
            } else {
                assert!(matches!(
                    outcome,
                    Err(NetError::Arena(ArenaRoomError::RollbackAborted))
                ));
                let report = local.poll(Timestamp(21), Default::default());
                assert!(report.reconciled_before_abort);
                assert!(report.events.iter().any(|event| matches!(event,
                    ArenaRoomEvent::RollbackAborted(abort) if matches!(abort.reconciled_before_abort,
                        Some(ReconcileOutcome::Replayed { restore_frame: BeforeFrame(0), replayed_steps: 4, .. }))
                )));
                assert!(
                    local
                        .drain_step_observations::<Vec<u64>>()
                        .unwrap()
                        .is_empty()
                );
            }
        }
    }

    #[test]
    fn online_notice_localizes_the_first_divergent_leaf() {
        let net = SimNetwork::new(8);
        let left = net.create_endpoint();
        let right = net.create_endpoint();
        net.connect_pair(&left, &right, CLEAN, CLEAN);
        let mut local = host(cue_simulation(), left, 2, 0);
        let mut remote_sim = cue_simulation();
        *remote_sim
            .runner_mut()
            .app_mut()
            .world_mut()
            .unwrap()
            .resource_mut::<Fault>() = Fault::Desync;
        let mut remote = host(remote_sim, right, 2, 1);
        local.enable_forensics(ForensicsConfig::default());
        remote.enable_forensics(ForensicsConfig::default());
        pump(&mut local, Timestamp(0));
        pump(&mut remote, Timestamp(0));
        let mut notice = None;
        for frame in 0..6 {
            let now = Timestamp(frame * 10 + 1);
            for event in pump(&mut local, now) {
                if let ArenaRoomEvent::DesyncDetected(report) = event {
                    notice.get_or_insert(report);
                }
            }
            local.advance(Input::default(), now).unwrap();
            pump(&mut remote, now);
            remote.advance(Input::default(), now).unwrap();
        }
        let report = local
            .compare_desync(remote.forensics().unwrap(), &notice.unwrap())
            .unwrap();
        assert_eq!(report.status, DivergenceStatus::Diverged);
        assert_eq!(report.first_divergent_tick, Some(CompletedTick(1)));
        assert_eq!(report.last_matching_tick, Some(CompletedTick(0)));
        assert!(report.inputs_matched);
        assert_eq!(report.differing_leaves.len(), 1);
        assert_eq!(
            report.differing_leaves[0].raw_key,
            SubsystemRawKey::Registration {
                kind: "game",
                key: "fault"
            }
        );
    }

    fn portable_simulation() -> NaraSimulation<Input> {
        let mut sim = NaraSimulation::new(basic_runner().unwrap()).unwrap();
        sim.enable_portable(PortableSetup {
            manifest: manifest(1),
            state: PortableState {
                match_id: 17,
                domain: AuthorityDomain::ArenaCommitted,
                delivered_through: 0,
                anchor: CheckpointAnchor {
                    basis: ChecksumBasis::new(manifest(1).seed, BeforeFrame(0)),
                    running_prefix: [0; 32],
                },
                rng: [1; 4],
                identities: vec![],
            },
            limits: Default::default(),
            factory: Box::new(|_| basic_runner()),
        })
        .unwrap();
        sim
    }

    #[test]
    fn portable_candidate_swaps_clear_only_the_replaced_branch() {
        let net = SimNetwork::new(12);
        let mut source = host(portable_simulation(), net.create_endpoint(), 1, 0);
        let mut target = host(portable_simulation(), net.create_endpoint(), 1, 0);
        target.set_step_observer(|_, tick| tick.nara_tick);
        target.enable_forensics(ForensicsConfig::default());
        let now = Timestamp(0);
        target.advance(Input::default(), now).unwrap();
        for _ in 0..3 {
            source.advance(Input::default(), now).unwrap();
        }
        source.settle_confirmed(|_| Ok(())).unwrap();
        let mut bytes = vec![];
        let (frame, anchor) = source
            .export_confirmed_portable_checkpoint(&mut bytes)
            .unwrap();
        let policy = ArenaRosterPolicy {
            reserved_players: 1,
            anchor,
            frame,
            bridge: vec![],
            delivered_through: frame.get(),
        };
        let old = target.forensics().unwrap().clone();
        let mut bad = bytes.clone();
        bad[0] ^= 1;
        assert!(target.resume(&bad, &policy).is_err());
        assert_eq!(target.forensics().unwrap().records().len(), 1);
        assert_eq!(target.resume(&bytes, &policy).unwrap(), frame);
        assert_eq!(target.forensics().unwrap().records().len(), 0);
        assert!(target.drain_step_observations::<u64>().unwrap().is_empty());
        target.advance(Input::default(), now).unwrap();
        let trace = target.forensics().unwrap();
        assert_eq!(
            trace.epoch(),
            Some(ForensicsEpoch {
                basis: anchor.basis,
                anchor: Some(anchor)
            })
        );
        assert_eq!(trace.records().len(), 1);
        assert_eq!(trace.records().next().unwrap().tick.restore_generation, 1);
        assert_eq!(
            DesyncForensicsReport::compare(&old, trace).status,
            DivergenceStatus::BasisMismatch
        );
        let steps: Vec<StepObservation<u64>> = target.drain_step_observations().unwrap();
        assert_eq!(steps[0].tick.completed_tick, frame.after_step());
        assert_eq!(steps[0].value, frame.get() + 1);

        // Let Reelback reject the bridge after decoding and swapping the valid candidate.
        let mut rescued = portable_simulation();
        rescued.set_step_observer(|_, tick| tick.nara_tick);
        rescued.enable_forensics(ForensicsConfig::default());
        let (_, config) = crate::scenario::setup(STEP, 1, 12, 0);
        let mut session = RollbackSession::new(
            RollbackConfig {
                match_seed: manifest(1).seed,
                ..config
            },
            Input::default(),
        )
        .unwrap();
        session.initialize_from_host(&mut rescued).unwrap();
        session.submit_local_input(Input::default()).unwrap();
        rescued
            .advance_session(&mut session, &NaraInputPredictor, &mut NoopTelemetrySink)
            .unwrap();
        let prior = rescued.forensics().unwrap().clone();
        let bad_bridge = [(frame.checked_add(1).unwrap(), Input::default())];
        let abort = session
            .apply_portable_checkpoint(
                &mut rescued,
                &bytes,
                Some(anchor),
                CheckpointDelayPolicy::BridgeInputs(&bad_bridge),
                &mut NoopTelemetrySink,
            )
            .unwrap_err();
        assert!(matches!(
            abort.reason,
            RollbackAbortReason::InvalidBridgeInputs
        ));
        assert_eq!(abort.disposition, AbortDisposition::RescuedToPrePlan);
        assert_eq!(rescued.restore_generation(), 2);
        assert_eq!(rescued.tick().unwrap(), BeforeFrame(1));
        assert_eq!(rescued.forensics().unwrap().epoch(), prior.epoch());
        assert_eq!(
            rescued.forensics().unwrap().records().collect::<Vec<_>>(),
            prior.records().collect::<Vec<_>>()
        );
        let steps = rescued.drain_step_observations::<u64>().unwrap();
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].value, 1);
        session.close(&mut rescued);
    }

    #[test]
    fn evicted_unsampled_prefix_and_late_origin_never_claim_exact_diverged() {
        let ep = ForensicsEpoch {
            basis: ChecksumBasis::new(77, BeforeFrame(0)),
            anchor: None,
        };
        let build = |cfg: ForensicsConfig,
                     ticks: std::ops::RangeInclusive<u64>,
                     diverge_at: Option<u64>| {
            let mut r = DesyncForensicsRecorder::new(cfg);
            for t in ticks {
                let sampled = t % cfg.digest_interval.max(1) == 0;
                let digest = sampled.then(|| {
                    let b = u8::from(diverge_at.is_some_and(|d| t >= d));
                    SubsystemDigestBreakdown {
                        root: [b; 32],
                        clock_input: [b; 32],
                        ..Default::default()
                    }
                });
                r.record_settled(
                    ep,
                    StepTick {
                        completed_tick: CompletedTick(t),
                        nara_tick: t + 1,
                        restore_generation: 0,
                        pass: SimulationPass::Live,
                    },
                    &[],
                    digest,
                )
                .unwrap();
            }
            r
        };

        // Evicted unsampled prefix with non-zero common origin and cadence > 1.
        let cfg = ForensicsConfig {
            digest_interval: 3,
            max_ticks: 1,
            ..Default::default()
        };
        let a = build(cfg, 1..=3, None);
        let b = build(cfg, 1..=3, Some(3));
        let rep = DesyncForensicsReport::compare(&a, &b);
        assert_eq!(
            rep.status,
            DivergenceStatus::EvictedOrIntervalGap {
                narrowest_range: CompletedTick(0)..=CompletedTick(3),
            }
        );
        assert_eq!(rep.first_divergent_tick, None);

        // Late asymmetric origin starting at tick 6 with mismatch at tick 6.
        let cfg1 = ForensicsConfig::default();
        let full = build(cfg1, 0..=10, None);
        let late = build(cfg1, 6..=10, Some(6));
        let late_rep = DesyncForensicsReport::compare(&full, &late);
        assert_eq!(
            late_rep.status,
            DivergenceStatus::EvictedOrIntervalGap {
                narrowest_range: CompletedTick(0)..=CompletedTick(6),
            }
        );
        assert_eq!(late_rep.first_divergent_tick, None);
    }

    #[test]
    fn compare_notice_preserves_verified_match_narrows_range_and_checks_digests() {
        let ep = ForensicsEpoch {
            basis: ChecksumBasis::new(88, BeforeFrame(0)),
            anchor: None,
        };
        let build = |cfg: ForensicsConfig, through: u64, fill: u8| {
            let mut r = DesyncForensicsRecorder::new(cfg);
            for t in 0..=through {
                let sampled = t % cfg.digest_interval.max(1) == 0;
                let digest = sampled.then(|| SubsystemDigestBreakdown {
                    root: [fill; 32],
                    clock_input: [fill; 32],
                    ..Default::default()
                });
                r.record_settled(
                    ep,
                    StepTick {
                        completed_tick: CompletedTick(t),
                        nara_tick: t + 1,
                        restore_generation: 0,
                        pass: SimulationPass::Live,
                    },
                    &[],
                    digest,
                )
                .unwrap();
            }
            r
        };

        // Verified full match on a healthy peer pair (e.g., Peer A vs Peer C on Peer B's notice).
        let a = build(ForensicsConfig::default(), 10, 1);
        let c = build(ForensicsConfig::default(), 10, 1);
        let notice = reelback_core::DesyncReport {
            detected_tick: CompletedTick(10),
            first_divergent_tick: None,
            local_digest: [1; 32],
            remote_digest: [2; 32],
            basis_token: ep.basis.token,
            first_divergent_stage: None,
        };
        let matched = DesyncForensicsReport::compare_notice(&a, &c, &notice);
        assert_eq!(matched.status, DivergenceStatus::Matched);
        assert_eq!(matched.last_matching_tick, Some(CompletedTick(10)));

        // Mismatched basis_token returns BasisMismatch.
        let wrong_basis = reelback_core::DesyncReport {
            basis_token: ep.basis.token.wrapping_add(1),
            ..notice
        };
        assert_eq!(
            DesyncForensicsReport::compare_notice(&a, &c, &wrong_basis).status,
            DivergenceStatus::BasisMismatch
        );

        // Verified prefix with cadence > 1 narrows EvictedOrIntervalGap instead of falling back to 0.
        let cfg4 = ForensicsConfig {
            digest_interval: 4,
            ..Default::default()
        };
        let a4 = build(cfg4, 10, 1);
        let b4 = build(cfg4, 10, 1);
        let narrowed = DesyncForensicsReport::compare_notice(&a4, &b4, &notice);
        assert_eq!(
            narrowed.status,
            DivergenceStatus::EvictedOrIntervalGap {
                narrowest_range: CompletedTick(9)..=CompletedTick(10),
            }
        );
        assert_eq!(narrowed.last_matching_tick, Some(CompletedTick(8)));
    }

    #[test]
    fn observer_epoch_retiring_swap_direct_restore_and_failed_cross_basis_step() {
        use reelback_core::PortableCheckpoint;

        let mut sim = portable_simulation();
        sim.set_step_observer(|_, tick| tick.nara_tick);
        sim.enable_forensics(ForensicsConfig::default());
        let basis0 = ChecksumBasis::new(manifest(1).seed, BeforeFrame(0));
        let mut snap0 = None;
        sim.capture(&mut snap0).unwrap();
        sim.step_observed(basis0, BeforeFrame(0), &[Input::default()])
            .unwrap();
        sim.step_observed(basis0, BeforeFrame(1), &[Input::default()])
            .unwrap();

        // Failed cross-basis step must preserve prior unread observations and forensics.
        let other_basis = ChecksumBasis::new(999, BeforeFrame(0));
        assert!(
            sim.step_observed(other_basis, BeforeFrame(99), &[Input::default()])
                .is_err()
        );
        assert_eq!(sim.forensics().unwrap().epoch().unwrap().basis, basis0);
        assert_eq!(sim.forensics().unwrap().records().len(), 2);

        // Direct out-of-transaction RollbackBackend::restore must truncate undone steps.
        let s0 = snap0.as_ref().unwrap();
        sim.restore(s0).unwrap();
        assert_eq!(sim.forensics().unwrap().records().len(), 0);
        assert!(sim.drain_step_observations::<u64>().unwrap().is_empty());

        // Retain old snapshot, import candidate, swap observer type, restore old world: zero panic.
        sim.step_observed(basis0, BeforeFrame(0), &[Input::default()])
            .unwrap();
        let mut bytes = Vec::new();
        assert_eq!(sim.encode_checkpoint(&mut bytes).unwrap(), BeforeFrame(1));
        let mut s1 = None;
        sim.capture(&mut s1).unwrap();
        assert_eq!(sim.decode_checkpoint(&bytes).unwrap(), BeforeFrame(1));
        sim.set_step_observer(|_, tick| format!("t{}", tick.nara_tick));
        sim.restore(s1.as_ref().unwrap()).unwrap();
        assert!(sim.drain_step_observations::<String>().unwrap().is_empty());
        // Type mismatch must fail cleanly without consuming valid unread values.
        sim.step_observed(basis0, BeforeFrame(1), &[Input::default()])
            .unwrap();
        assert!(sim.drain_step_observations::<u64>().is_err());
        let drained = sim.drain_step_observations::<String>().unwrap();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].value, "t2");
    }

    #[test]
    fn portable_entity_key_rejects_rollback_local_symmetrically() {
        let mut app = nara_app::App::new();
        let id = nara_scene_data::EntityIdentity(
            "97ff874b-ee5c-4757-929b-fd069e1c62bf".parse().unwrap(),
        );
        let local = app
            .world_mut()
            .unwrap()
            .spawn((nara_net::rollback::RollbackLocal, id))
            .id();
        assert!(PortableSetup::entity_key(app.world(), local).is_err());
        assert!(PortableSetup::entity_map(app.world()).unwrap().is_empty());
    }
}
