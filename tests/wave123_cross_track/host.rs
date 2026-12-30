use super::{
    pose::DecorativeRig,
    scenario::{self, DETOUR, DT, Fault, PASSAGE, SEED, TICKS, TOGGLE_FRAME},
};
use nara_animation::timeline::{TimelineOutput, TimelineOutputs};
use nara_animation::timeline::{TimelinePlaybackState, TimelinePlayer};
use nara_asset::{Assets, allocate_anonymous_handle};
use nara_audio::{
    AudioClip, AudioConfirmationPolicy, AudioCueIntent, AudioCueKey, AudioMixer,
    AudioRollbackReconciler, AudioSourceId, CueId,
};
use nara_camera_rig::CameraBrain;
use nara_nav::{NavMesh2dQuery, NavQueryFilter};
use nara_net::{
    drivers::{BulkSendStatus, FramedEndpoint},
    input::{NaraInputPredictor, QUANTIZED_INPUT_LAYOUT_VERSION, QuantizedInputFrame},
    participant::AuthorityDomain,
    portable::PortableState,
    reelback::{
        simnet::{LinkProfile, SimDriver, SimNetwork},
        wire::SchemaTable,
    },
    reelback_core::{
        AdvanceOutcome, ArenaRoomEvent, BeforeFrame, CheckpointAnchor, ChecksumBasis,
        CompletedTick, DesyncPolicy, RollbackConfig, SessionId, SessionMode, Timestamp,
    },
    rollback::{
        DesyncForensicsReport, ForensicsConfig, NaraSimulation, PortableSetup, RollbackFrameBudget,
        RollbackIdentity, SubsystemRawKey,
    },
    rooms::{ArenaHost, ArenaRosterPolicy},
    schema::{HostManifest, NetMode},
};
use nara_scene::DespawnAfter;

const ANCHOR: u64 = 120;
const PUMP_LIMIT: usize = 64;
const FRAME_US: u64 = 16_667;

type Sim = NaraSimulation<QuantizedInputFrame>;
type Host = ArenaHost<Sim, QuantizedInputFrame, FramedEndpoint<SimDriver>, NaraInputPredictor>;

fn manifest() -> HostManifest {
    HostManifest {
        mode: NetMode::Arena,
        fixed_dt_nanos: DT.as_nanos() as u64,
        seed: SEED,
        input_layout_version: QUANTIZED_INPUT_LAYOUT_VERSION,
        max_seats: 3,
        schema_fingerprint: SchemaTable::new().fingerprint(),
        content_digest: [1; 32],
        ai_nav_digest: [2; 32],
        dictionary_digest: [3; 32],
        quantization_version: 1,
        physics_backend_tag: 1,
        physics_ppm_2d: 0.,
        capacity_3d: Default::default(),
    }
}

fn host(
    seat: usize,
    predict: bool,
    driver: SimDriver,
    fault: Fault,
    forensics: bool,
) -> (Host, Option<AudioPresentation>) {
    let presentation = seat != 0 && !forensics;
    let mut sim = Sim::new(scenario::build(false, presentation, fault)).unwrap();
    sim.enable_portable(PortableSetup {
        manifest: manifest(),
        state: PortableState {
            match_id: SEED,
            domain: AuthorityDomain::ArenaCommitted,
            delivered_through: 0,
            anchor: CheckpointAnchor {
                basis: ChecksumBasis::new(SEED, BeforeFrame(0)),
                running_prefix: [0; 32],
            },
            rng: [1; 4],
            identities: vec![],
        },
        limits: Default::default(),
        factory: Box::new(move |_| Ok(scenario::build(true, presentation, fault))),
    })
    .unwrap();
    let mut host = ArenaHost::new(
        sim,
        FramedEndpoint::wrap(driver, Default::default()),
        NaraInputPredictor,
        QuantizedInputFrame::default(),
        RollbackConfig {
            mode: SessionMode::DeterministicRollback,
            player_count: 3,
            local_player: seat,
            max_prediction: if predict { 12 } else { 0 },
            max_input_delay: 0,
            initial_input_delay: 0,
            snapshot_capacity: 64,
            input_capacity: 512,
            settled_log_capacity: 512,
            digest_interval: 1,
            match_seed: SEED,
            desync_policy: DesyncPolicy::DetectAndReport,
        },
        manifest(),
        1200,
    )
    .unwrap();
    if forensics {
        host.enable_forensics(ForensicsConfig::default());
    }
    let audio = if presentation {
        let handles = [1_u8, 2, 3, 4].map(|_| allocate_anonymous_handle().unwrap());
        let mut clips = Assets::default();
        for handle in handles {
            clips.insert(
                handle,
                AudioClip::from_mono_f32(
                    48_000,
                    &(0..4096)
                        .map(|i| (i as f32 * 0.03).sin() * 0.25)
                        .collect::<Vec<_>>(),
                )
                .unwrap(),
            );
        }
        let handles_for_observer = handles;
        host.set_step_observer(move |world, step| {
            let outputs = world.resource::<TimelineOutputs>();
            outputs
                .events()
                .iter()
                .filter_map(|(occurrence, output)| {
                    let TimelineOutput::AudioCue(event) = output else {
                        return None;
                    };
                    let source = world
                        .get::<RollbackIdentity>(event.entity)
                        .map_or(1, |id| id.0.network_id.get());
                    let cue = event.marker.clip.as_uuid().as_bytes()[0] as u64;
                    let clip = match cue {
                        1 => handles_for_observer[0],
                        2 => handles_for_observer[1],
                        3 => handles_for_observer[2],
                        _ => handles_for_observer[3],
                    };
                    Some(AudioCueIntent {
                        key: AudioCueKey {
                            sim_tick: step.completed_tick.0,
                            source: AudioSourceId(source as u128),
                            cue: CueId(cue),
                        },
                        clip,
                        bus: nara_audio::AudioBusId::SFX,
                        volume: event.marker.volume,
                        pitch: event.marker.pitch,
                        priority: 1,
                        policy: if cue == 3 {
                            AudioConfirmationPolicy::ConfirmedOnly
                        } else {
                            AudioConfirmationPolicy::Speculative {
                                grace_frames: 0,
                                fade_frames: 32,
                            }
                        },
                        payload_fingerprint: occurrence.marker_index as u64,
                    })
                })
                .collect::<Vec<_>>()
        });
        Some(AudioPresentation {
            reconciler: AudioRollbackReconciler::default(),
            mixer: AudioMixer::mock().unwrap(),
            clips,
            saw_confirmed_only_deferred: false,
            saw_nonzero_pcm: false,
        })
    } else {
        None
    };
    (host, audio)
}

const KEY_KEPT: AudioCueKey = AudioCueKey {
    sim_tick: 35,
    source: AudioSourceId(1),
    cue: CueId(1),
};
const KEY_ALARM: AudioCueKey = AudioCueKey {
    sim_tick: 35,
    source: AudioSourceId(5),
    cue: CueId(2),
};
const KEY_CONFIRMED_ONLY: AudioCueKey = AudioCueKey {
    sim_tick: 36,
    source: AudioSourceId(1),
    cue: CueId(3),
};
const KEY_POST_ANCHOR: AudioCueKey = AudioCueKey {
    sim_tick: 149,
    source: AudioSourceId(1),
    cue: CueId(4),
};

struct AudioPresentation {
    reconciler: AudioRollbackReconciler,
    mixer: AudioMixer,
    clips: Assets<AudioClip>,
    saw_confirmed_only_deferred: bool,
    saw_nonzero_pcm: bool,
}

impl AudioPresentation {
    fn reset_at_anchor(&mut self, anchor_frame: u64) {
        self.reconciler = AudioRollbackReconciler::default();
        self.mixer = AudioMixer::mock().unwrap();
        self.saw_nonzero_pcm = false;
        if anchor_frame > 0 {
            self.reconciler
                .settle_confirmed(anchor_frame - 1, &mut self.mixer, &self.clips)
                .unwrap();
        }
    }

    fn observe(
        &mut self,
        observations: Vec<nara_net::rollback::StepObservation<Vec<AudioCueIntent>>>,
    ) {
        let confirmed = self.reconciler.snapshot().confirmed_tick;
        let observations: Vec<_> = observations
            .into_iter()
            .filter(|observation| Some(observation.tick.completed_tick.0) > confirmed)
            .collect();
        let Some(first) = observations.first() else {
            return;
        };
        let first_tick = first.tick.completed_tick.0;
        let last_tick = observations.last().unwrap().tick.completed_tick.0;
        self.reconciler
            .begin_replay_batch(first_tick, last_tick, first.tick.restore_generation)
            .unwrap_or_else(|error| {
                panic!(
                    "audio batch {first_tick}..{last_tick} generation {}: {error:?}",
                    first.tick.restore_generation
                )
            });
        let has_speculative_audio = observations.iter().any(|observation| {
            observation
                .value
                .iter()
                .any(|cue| !matches!(cue.policy, AudioConfirmationPolicy::ConfirmedOnly))
        });
        let saw_confirmed_only_in_batch = observations.iter().any(|observation| {
            observation
                .value
                .iter()
                .any(|cue| cue.key == KEY_CONFIRMED_ONLY)
        });
        for observation in observations {
            let tick = observation.tick.completed_tick.0;
            self.reconciler
                .record_tick_cues(tick, &observation.value)
                .unwrap_or_else(|error| {
                    panic!("audio tick {tick} in {first_tick}..{last_tick}: {error:?}")
                });
        }
        self.reconciler
            .finish_replay_batch(&mut self.mixer, &self.clips)
            .unwrap();
        if saw_confirmed_only_in_batch && confirmed.is_none_or(|c| c < KEY_CONFIRMED_ONLY.sim_tick)
        {
            assert_eq!(
                self.reconciler.physical_starts(KEY_CONFIRMED_ONLY),
                0,
                "ConfirmedOnly cue must not start speculatively before settlement"
            );
            self.saw_confirmed_only_deferred = true;
        }
        if has_speculative_audio {
            let mut pcm = [0.; 256];
            assert!(self.mixer.render_mock_pcm(&mut pcm));
            if pcm.iter().any(|sample| sample.abs() > 1e-6) {
                self.saw_nonzero_pcm = true;
            }
        }
    }
    fn settle(&mut self, tick: u64) {
        self.reconciler
            .settle_confirmed(tick, &mut self.mixer, &self.clips)
            .unwrap();
        let mut pcm = [0.; 256];
        if self.mixer.render_mock_pcm(&mut pcm) && pcm.iter().any(|sample| sample.abs() > 1e-6) {
            self.saw_nonzero_pcm = true;
        }
    }
    fn proof_peer_b(&mut self) {
        let before = self.reconciler.snapshot();
        // Repeated settlement at the already-settled horizon must be a strict no-op.
        self.settle(TICKS - 1);
        let after = self.reconciler.snapshot();
        assert_eq!(before.admissions, after.admissions);
        assert_eq!(
            after.duplicate_starts, 0,
            "duplicate audio starts: {after:?}"
        );
        assert!(self.saw_nonzero_pcm, "expected non-silent Kira PCM output");
        assert!(
            self.saw_confirmed_only_deferred,
            "expected ConfirmedOnly cue to be observed speculatively and held until commit"
        );
        assert_eq!(
            self.reconciler.physical_starts(KEY_KEPT),
            1,
            "kept speculative cue must start exact-once"
        );
        assert_eq!(
            self.reconciler.physical_starts(KEY_CONFIRMED_ONLY),
            1,
            "ConfirmedOnly cue must start exact-once upon settlement"
        );
        assert_eq!(
            self.reconciler.physical_starts(KEY_POST_ANCHOR),
            1,
            "post-anchor cue must start exact-once"
        );
        assert!(
            after.cancelled >= 1 && after.grace_fades >= 1,
            "expected delayed vault toggle rollback to cancel speculative alarm via grace fade, stats={after:?}"
        );
        assert!(
            self.reconciler
                .voice(KEY_ALARM)
                .is_none_or(|shot| shot.state() == nara_audio::PlaybackState::Stopped),
            "cancelled alarm voice must report Stopped after rollback grace fade"
        );
    }
    fn proof_peer_c_post_anchor(&mut self) {
        let before = self.reconciler.snapshot();
        self.settle(TICKS - 1);
        let after = self.reconciler.snapshot();
        assert_eq!(before.admissions, after.admissions);
        assert_eq!(
            after.duplicate_starts, 0,
            "duplicate audio starts: {after:?}"
        );
        assert!(self.saw_nonzero_pcm, "expected post-anchor Kira PCM output");
        for pre_anchor in [KEY_KEPT, KEY_ALARM, KEY_CONFIRMED_ONLY] {
            assert_eq!(
                self.reconciler.physical_starts(pre_anchor),
                0,
                "pre-anchor cue {pre_anchor:?} must never replay after tick-120 bulk recovery"
            );
        }
        assert_eq!(
            self.reconciler.physical_starts(KEY_POST_ANCHOR),
            1,
            "post-anchor cue must play exact-once on recovered Peer C"
        );
    }
}

struct Relay {
    net: SimNetwork,
    drivers: [SimDriver; 3],
    peers: [Host; 3],
    audio: [Option<AudioPresentation>; 3],
    ac: SessionId,
    ab: SessionId,
    cb: SessionId,
    now: Timestamp,
    inputs: Vec<[QuantizedInputFrame; 3]>,
    last_arrival: [Option<BeforeFrame>; 3],
    out_of_order: bool,
    waiting: bool,
    max_replay: u64,
}

const IMPAIRED: LinkProfile = LinkProfile {
    one_way_latency_us: 12_000,
    jitter_us: 8_000,
    random_loss_ppm: 45_000,
    reorder_ppm: 200_000,
    reorder_extra_delay_us: 45_000,
    duplicate_ppm: 80_000,
    ..LinkProfile::lan()
};

impl Relay {
    fn new(impaired: bool, fault: Fault) -> Self {
        let net = SimNetwork::new(SEED);
        let drivers = std::array::from_fn(|_| net.create_endpoint());
        let clean = LinkProfile {
            max_reliable_message: 4096,
            ..LinkProfile::lan()
        };
        let inbound_b = if impaired { IMPAIRED } else { clean };
        let (ab, ba) = net
            .try_connect_pair(&drivers[0], &drivers[1], inbound_b, clean)
            .unwrap();
        let (ac, ca) = net
            .try_connect_pair(&drivers[0], &drivers[2], clean, clean)
            .unwrap();
        let (bc, cb) = net
            .try_connect_pair(&drivers[1], &drivers[2], clean, inbound_b)
            .unwrap();
        let made = std::array::from_fn(|seat| {
            host(
                seat,
                impaired && seat == 1,
                drivers[seat].clone(),
                if seat == 1 { fault } else { Fault::None },
                !impaired,
            )
        });
        let [(peer_a, audio_a), (peer_b, audio_b), (peer_c, audio_c)] = made;
        let mut peers = [peer_a, peer_b, peer_c];
        let audio = [audio_a, audio_b, audio_c];
        let now = Timestamp::ZERO;
        let roster = [[(ab, 1), (ac, 2)], [(ba, 0), (bc, 2)], [(ca, 0), (cb, 1)]];
        for (peer, slots) in peers.iter_mut().zip(roster) {
            let poll = peer
                .poll_paced(&mut RollbackFrameBudget::default().begin(now), || now)
                .unwrap();
            assert_eq!(
                poll.events
                    .iter()
                    .filter(|e| matches!(e, ArenaRoomEvent::PeerConnected { .. }))
                    .count(),
                2
            );
            for (session, seat) in slots {
                peer.bind_peer_player(session, seat, &manifest()).unwrap();
            }
        }
        Self {
            net,
            drivers,
            peers,
            audio,
            ac,
            ab,
            cb,
            now,
            inputs: scenario::inputs(),
            last_arrival: [None; 3],
            out_of_order: false,
            waiting: false,
            max_replay: 0,
        }
    }

    fn pump(&mut self, target: [u64; 3]) {
        let now = self.now.saturating_add_micros(FRAME_US);
        self.now = now;
        for seat in [0, 2, 1] {
            let peer = &mut self.peers[seat];
            let mut frame = RollbackFrameBudget {
                max_live_steps: 1,
                ..Default::default()
            }
            .begin(now);
            let poll = peer.poll_paced(&mut frame, || now).unwrap();
            if seat == 1 {
                for event in poll.events {
                    if let ArenaRoomEvent::RemoteInputReceived {
                        player_idx, frame, ..
                    } = event
                    {
                        let highest = &mut self.last_arrival[player_idx];
                        self.out_of_order |= highest.is_some_and(|highest| frame < highest);
                        *highest = (*highest).max(Some(frame));
                    }
                }
            }
            let current = peer.session().current_frame().get();
            if current < target[seat] {
                let outcome = peer
                    .advance_paced(
                        &mut frame,
                        || now,
                        || {
                            self.inputs
                                .get(current as usize)
                                .cloned()
                                .unwrap_or_default()[seat]
                                .clone()
                        },
                    )
                    .unwrap_or_else(|error| panic!("seat {seat}, frame {current}: {error:?}"));
                assert!(matches!(
                    outcome,
                    Some(AdvanceOutcome::Advanced { .. } | AdvanceOutcome::WaitingForInputs)
                ));
                if seat == 1 {
                    self.max_replay = self.max_replay.max(frame.metrics().replay_steps);
                    self.waiting |= peer
                        .session()
                        .all_players_confirmed_through()
                        .is_none_or(|confirmed| confirmed < BeforeFrame(current));
                }
                if seat > 0
                    && let Some(audio) = self.audio[seat].as_mut()
                {
                    audio.observe(peer.drain_step_observations().unwrap());
                }
                if seat > 0 {
                    peer.simulation_mut()
                        .unwrap()
                        .runner_mut()
                        .app_mut()
                        .update_display_frame(DT, false)
                        .unwrap();
                }
            }
            if seat > 0 {
                let committed = peer.session().frontier().committed.map_or(0, |tick| tick.0);
                if let Some(audio) = self.audio[seat].as_mut() {
                    audio.settle(committed);
                }
            }
            peer.settle_confirmed(|_| Ok(())).unwrap();
        }
        for seat in [0, 2, 1] {
            let peer = &mut self.peers[seat];
            let mut frame = RollbackFrameBudget {
                max_live_steps: 1,
                ..Default::default()
            }
            .begin(now);
            peer.flush(now);
            peer.poll_paced(&mut frame, || now).unwrap();
            if seat > 0
                && let Some(audio) = self.audio[seat].as_mut()
            {
                audio.observe(peer.drain_step_observations().unwrap());
            }
            peer.settle_confirmed(|_| Ok(())).unwrap();
        }
    }

    fn reach(&mut self, target: [u64; 3]) {
        for _ in 0..PUMP_LIMIT {
            self.pump(target);
            if self
                .peers
                .iter()
                .zip(target)
                .all(|(peer, tick)| peer.session().current_frame() == BeforeFrame(tick))
            {
                return;
            }
        }
        panic!(
            "failed to reach {target:?}: {:?}",
            self.peers
                .each_ref()
                .map(|p| (p.session().current_frame(), p.session().frontier()))
        );
    }

    fn recover(&mut self) {
        let [source, _, receiver] = &mut self.peers;
        assert!(source.session().is_live_world_settled());
        let world = source.simulation().unwrap().runner().app().world();
        let actors = scenario::entities(world);
        let player = world.get::<TimelinePlayer>(actors.timeline).unwrap();
        assert!(
            player.state == TimelinePlaybackState::Playing
                && (1.5..2.5).contains(&player.time_secs)
        );
        let remaining = world.get::<DespawnAfter>(actors.timer).unwrap().remaining();
        assert!(remaining > std::time::Duration::ZERO && remaining < DT * 300);
        let root = root(source);
        let (frame, anchor) = source.cache_settled_checkpoint().unwrap();
        assert_eq!(frame, BeforeFrame(ANCHOR));
        const TRANSFER: u64 = 1;
        assert_eq!(
            source.queue_cached_checkpoint(self.ac, TRANSFER).unwrap(),
            (frame, anchor)
        );
        let budget = RollbackFrameBudget {
            max_bulk_chunks: 1,
            ..Default::default()
        };
        let mut pending = std::collections::VecDeque::new();
        let mut final_chunk_sent = false;
        let mut chunks = 0;
        let mut received = None;
        for _ in 0..512 {
            self.now = self.now.saturating_add_micros(FRAME_US);
            let now = self.now;
            if !final_chunk_sent {
                let status = source
                    .send_bulk_paced(&mut budget.begin(now), || now, self.ac, TRANSFER)
                    .unwrap();
                assert!(matches!(
                    status,
                    BulkSendStatus::Sent | BulkSendStatus::Completed
                ));
                final_chunk_sent = status == BulkSendStatus::Completed;
                chunks += 1;
            }
            source.poll_paced(&mut budget.begin(now), || now).unwrap();
            let mut receive = budget.begin(now);
            pending.extend(receiver.poll_paced(&mut receive, || now).unwrap().bulk);
            received = receiver
                .receive_bulk_paced(
                    &mut receive,
                    || now,
                    &mut std::iter::from_fn(|| pending.pop_front()),
                )
                .unwrap();
            if received.is_some() {
                break;
            }
        }
        assert!(final_chunk_sent && chunks > 1);
        let mut snapshot = received.expect("complete ReliableBulk checkpoint");
        let policy = ArenaRosterPolicy {
            reserved_players: 3,
            frame,
            anchor,
            bridge: vec![],
            delivered_through: ANCHOR,
        };
        let prior = self::root(receiver);
        let old_world = receiver.simulation().unwrap().runner().app().world();
        let old = scenario::entities(old_world);
        let old_players = [old.timeline, old.alarm].map(|entity| {
            old_world
                .get::<TimelinePlayer>(entity)
                .unwrap()
                .timeline
                .id()
                .raw()
        });
        snapshot.anchor.frame = BeforeFrame(ANCHOR - 1);
        assert!(receiver.resume_bulk(&snapshot, &policy).is_err());
        assert_eq!(self::root(receiver), prior);
        snapshot.anchor.frame = frame;
        assert_eq!(receiver.resume_bulk(&snapshot, &policy).unwrap(), frame);
        assert_eq!(self::root(receiver), root);
        let installed = receiver.simulation().unwrap().runner().app().world();
        let new = scenario::entities(installed);
        assert_ne!(old.anchor, new.anchor);
        let new_players = [new.timeline, new.alarm].map(|entity| {
            installed
                .get::<TimelinePlayer>(entity)
                .unwrap()
                .timeline
                .id()
                .raw()
        });
        assert!(old_players[0] < old_players[1] && new_players[0] > new_players[1]);
        assert_eq!(
            installed
                .get::<DespawnAfter>(new.timer)
                .unwrap()
                .remaining(),
            remaining
        );
        if let Some(audio) = self.audio[2].as_mut() {
            audio.reset_at_anchor(ANCHOR);
        }
    }
}

fn camera_brain_and_pose(host: &Host) -> (nara_ecs::Entity, &CameraBrain, Option<nara_core::Vec2>) {
    let world = host.simulation().unwrap().runner().app().world();
    let eye = world
        .archetypes()
        .iter()
        .flat_map(|a| a.entities())
        .find_map(|row| world.get::<CameraBrain>(row.id()).map(|_| row.id()))
        .expect("presentation peer must own a CameraBrain eye");
    let brain = world.get::<CameraBrain>(eye).unwrap();
    let pose = brain
        .current_shot()
        .and_then(|shot| shot.pose.flat())
        .map(|pose| pose.translation);
    (eye, brain, pose)
}

fn timeline_secs(host: &Host) -> f32 {
    let world = host.simulation().unwrap().runner().app().world();
    let actors = scenario::entities(world);
    world
        .get::<TimelinePlayer>(actors.timeline)
        .unwrap()
        .time_secs
}

fn root(host: &Host) -> [u8; 32] {
    host.simulation()
        .unwrap()
        .runner()
        .canonical_digest()
        .unwrap()
}

pub fn run_three_seat_proof() {
    let mut relay = Relay::new(true, Fault::None);
    let mut rerouted = false;
    let mut progressed_detour = false;
    let mut saw_peer_b_smooth_blend = false;
    let mut peer_b_blend_max = 0.0_f32;
    let mut peer_b_hard_cut_snapped = false;
    let mut peer_c_hard_cut_snapped = false;
    let mut rig_b = DecorativeRig::new();
    let mut rig_c = DecorativeRig::new();
    let mut rig_angle_30 = 0.0_f32;
    let mut rig_angle_120 = 0.0_f32;
    for tick in 1..=TICKS {
        if tick == TICKS - 10 {
            let clean = LinkProfile {
                max_reliable_message: 4096,
                ..LinkProfile::lan()
            };
            assert!(
                relay
                    .net
                    .set_link_profile(&relay.drivers[0], relay.ab, clean)
            );
            assert!(
                relay
                    .net
                    .set_link_profile(&relay.drivers[2], relay.cb, clean)
            );
        }
        if tick == TOGGLE_FRAME + 1 {
            let blackout = LinkProfile {
                random_loss_ppm: 1_000_000,
                ..IMPAIRED
            };
            assert!(
                relay
                    .net
                    .set_link_profile(&relay.drivers[2], relay.cb, blackout)
            );
        } else if tick == TOGGLE_FRAME + 7 {
            assert!(
                relay
                    .net
                    .set_link_profile(&relay.drivers[2], relay.cb, IMPAIRED)
            );
        }
        relay.reach([tick; 3]);
        if tick == TOGGLE_FRAME {
            let world = relay.peers[0].simulation().unwrap().runner().app().world();
            assert!(
                world
                    .resource::<NavMesh2dQuery>()
                    .contains_point(PASSAGE, &NavQueryFilter::default())
            );
        }
        if tick == TOGGLE_FRAME + 1 {
            let world = relay.peers[0].simulation().unwrap().runner().app().world();
            let guard = scenario::entities(world).guard;
            let agent = world.get::<nara_nav::NavAgent2d>(guard).unwrap();
            assert_eq!(agent.destination(), Some(DETOUR));
            rerouted = true;
        }
        if tick > TOGGLE_FRAME {
            let world = relay.peers[0].simulation().unwrap().runner().app().world();
            let guard = scenario::entities(world).guard;
            progressed_detour |= world
                .get::<nara_scene::spatial::Transform>(guard)
                .unwrap()
                .translation
                .y
                > scenario::START.y;
        }
        if (31..=55).contains(&tick) {
            let world_b = relay.peers[1].simulation().unwrap().runner().app().world();
            let anchor_b = scenario::entities(world_b).anchor;
            let (_, brain_b, _) = camera_brain_and_pose(&relay.peers[1]);
            if brain_b.active() == Some(anchor_b) {
                let p = brain_b.blend_progress();
                if p > 0.0 && p < 1.0 {
                    assert!(
                        p + 1e-5 >= peer_b_blend_max,
                        "smooth camera blend regressed across rollback: {p} < {peer_b_blend_max}"
                    );
                    peer_b_blend_max = peer_b_blend_max.max(p);
                    saw_peer_b_smooth_blend = true;
                }
            }
        }
        if tick == 30 {
            rig_angle_30 = rig_b.evaluate_angle(timeline_secs(&relay.peers[1]));
        }
        if tick == ANCHOR {
            relay.recover();
            let angle_b = rig_b.evaluate_angle(timeline_secs(&relay.peers[1]));
            let angle_c = rig_c.evaluate_angle(timeline_secs(&relay.peers[2]));
            assert!(
                (angle_b - angle_c).abs() < 1e-5,
                "post-swap Prepose->Afterpose angle mismatch: B={angle_b} C={angle_c}"
            );
            rig_angle_120 = angle_c;
        }
        if tick == 155 {
            for (seat, flag) in [
                (1usize, &mut peer_b_hard_cut_snapped),
                (2usize, &mut peer_c_hard_cut_snapped),
            ] {
                let world = relay.peers[seat]
                    .simulation()
                    .unwrap()
                    .runner()
                    .app()
                    .world();
                let gate = scenario::entities(world).gate;
                let gate_x = world
                    .get::<nara_scene::spatial::Transform>(gate)
                    .unwrap()
                    .translation
                    .x;
                let (_, brain, pose) = camera_brain_and_pose(&relay.peers[seat]);
                assert_eq!(
                    brain.active(),
                    Some(gate),
                    "seat {seat} expected hard-cut camera target to switch to vault gate"
                );
                assert!(
                    brain.transition().is_none(),
                    "seat {seat} hard cut (blend_secs=0) must snap with no active transition"
                );
                assert_eq!(
                    brain.blend_progress(),
                    1.0,
                    "seat {seat} settled hard cut must report blend_progress == 1.0"
                );
                let pos = pose.expect("presentation peer must publish flat camera shot pose");
                assert!(
                    (pos.x - gate_x).abs() < 0.25,
                    "seat {seat} hard-cut pose {pos:?} did not snap near gate x={gate_x}"
                );
                *flag = true;
            }
        }
    }
    for _ in 0..PUMP_LIMIT {
        relay.pump([TICKS; 3]);
        if relay
            .peers
            .iter()
            .all(|peer| peer.session().frontier().committed == Some(CompletedTick(TICKS - 1)))
        {
            break;
        }
    }
    relay.reach([TICKS + 1; 3]);
    for _ in 0..PUMP_LIMIT {
        for peer in &mut relay.peers {
            peer.settle_confirmed(|_| Ok(())).unwrap();
        }
    }
    assert!(
        relay.peers.iter().all(|peer| peer
            .session()
            .frontier()
            .committed
            .is_some_and(|tick| tick >= CompletedTick(TICKS - 1))),
        "tail {:?}",
        relay
            .peers
            .each_ref()
            .map(|peer| (peer.session().current_frame(), peer.session().frontier()))
    );
    assert!(
        rerouted && progressed_detour,
        "guard did not follow the post-carve detour"
    );
    assert!(
        saw_peer_b_smooth_blend && peer_b_blend_max > 0.05,
        "expected Peer B smooth CameraBrain blend across rollback, max={peer_b_blend_max}"
    );
    assert!(
        peer_b_hard_cut_snapped && peer_c_hard_cut_snapped,
        "expected tick-150 hard cut on both Peer B and post-swap Peer C"
    );
    let rig_angle_a = DecorativeRig::new().evaluate_angle(timeline_secs(&relay.peers[0]));
    let rig_angle_b_end = rig_b.evaluate_angle(timeline_secs(&relay.peers[1]));
    let rig_angle_c_end = rig_c.evaluate_angle(timeline_secs(&relay.peers[2]));
    assert!(
        rig_angle_30 < rig_angle_120 && rig_angle_120 < rig_angle_b_end,
        "decorative Prepose->Afterpose angle did not advance monotonically: 30={rig_angle_30}, 120={rig_angle_120}, end={rig_angle_b_end}"
    );
    assert!((rig_angle_a - rig_angle_b_end).abs() < 1e-5);
    assert!((rig_angle_a - rig_angle_c_end).abs() < 1e-5);

    relay.audio[1].as_mut().unwrap().proof_peer_b();
    relay.audio[2].as_mut().unwrap().proof_peer_c_post_anchor();
    assert!(
        relay.max_replay >= 5,
        "longest correction: {}",
        relay.max_replay
    );
    assert!(relay.waiting);
    assert!(relay.out_of_order);
    for tick in 0..TICKS {
        let completed = CompletedTick(tick);
        let settled = |seat: usize| {
            relay.peers[seat]
                .session()
                .settled_log()
                .get(completed)
                .unwrap_or_else(|| panic!("missing settled tick {tick} for seat {seat}"))
                .state_digest
        };
        assert_eq!(settled(0), settled(1), "B at {completed:?}");
        if tick >= ANCHOR {
            assert_eq!(settled(0), settled(2), "C at {completed:?}");
        }
    }
}

pub fn run_forensics_proof() {
    for (fault, subsystem, key) in [
        (
            Fault::Timeline,
            "timeline",
            SubsystemRawKey::FixedPlugin("nara.timeline.v1"),
        ),
        (
            Fault::Nav,
            "nav",
            SubsystemRawKey::Registration {
                kind: "navigation",
                key: "2d",
            },
        ),
    ] {
        let mut relay = Relay::new(false, fault);
        for tick in 1..=140 {
            relay.reach([tick; 3]);
        }
        let report = DesyncForensicsReport::compare(
            relay.peers[0].forensics().unwrap(),
            relay.peers[1].forensics().unwrap(),
        );
        assert_eq!(
            report.first_divergent_tick,
            Some(CompletedTick(136)),
            "{report:?}"
        );
        assert_eq!(report.last_matching_tick, Some(CompletedTick(135)));
        assert!(report.inputs_matched);
        assert_eq!(
            report
                .differing_leaves
                .iter()
                .map(|leaf| (leaf.subsystem, leaf.raw_key))
                .collect::<Vec<_>>(),
            [(subsystem, key)]
        );
    }
}
