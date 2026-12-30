//! The peer selecting the dialogue branch sees its own input immediately. The other peer
//! stops polling for six steps so the choice, quest completion and exit all need replay.
use super::{STEP, fixed_narrative_game_system, product_ref, reactor_app};
use nara_app::{AppExit, AppExitRequests, FixedEventLog, FixedTime};
use nara_ecs::{IntoScheduleConfigs, Res, ResMut, Resource, World};
use nara_narrative::{
    NarrativeCommand, NarrativeCommandEvent, NarrativeConfirmedEffects, NarrativeEffectSource,
    NarrativeState, QuestEvent,
};
use nara_net::{
    NetError,
    input::{NaraInputPredictor, QuantizedActionEdge, QuantizedActionValue, QuantizedInputFrame},
    nara_input::{ActionPhase, InputPlugin},
    reelback_core::{
        AbortDisposition, AdvanceOutcome, ArenaRoomEvent, BeforeFrame, DesyncPolicy,
        InMemoryClientDriver, InMemoryServerDriver, RollbackAbortReason, RollbackBackend,
        RollbackConfig, SequentialAuthHook, SessionMode, Timestamp, TransportDriver,
        wire::SchemaTable,
    },
    rollback::{NaraEffect, NaraSimulation, RollbackWorldRunner},
    rooms::ArenaHost,
    schema::{HostManifest, NetMode},
    timeline::settled_to_nara_tick,
};

type ReactorHost<D> =
    ArenaHost<NaraSimulation<QuantizedInputFrame>, QuantizedInputFrame, D, NaraInputPredictor>;

#[derive(Resource)]
struct FailReplay;

fn simulation(exit_flag: &'static str) -> NaraSimulation<QuantizedInputFrame> {
    let mut app = reactor_app("choice_override");
    app.add_plugins(InputPlugin).unwrap();
    app.insert_resource(FixedTime::new(STEP).unwrap()).unwrap();
    app.add_systems(
        nara_app::CoreStage::FixedUpdate,
        (move |time: Res<FixedTime>,
               state: Res<NarrativeState>,
               mut exit: ResMut<AppExitRequests>| {
            if time.tick() == 100 && state.blackboard().get_bool(exit_flag) == Some(true) {
                exit.request_exit();
            }
        })
        .after(fixed_narrative_game_system),
    )
    .unwrap();
    let mut runner = RollbackWorldRunner::new(app).unwrap();
    runner
        .register_digest("test.replay_fault", |world, _| {
            let state = world.resource::<NarrativeState>();
            if world.contains_resource::<FailReplay>()
                && world.resource::<FixedTime>().tick() == 102
                && state.blackboard().get_bool("branch_b_selected") == Some(true)
            {
                return Err(NetError::InvalidConfig("injected replay failure"));
            }
            Ok(())
        })
        .unwrap();
    let mut sim = NaraSimulation::<QuantizedInputFrame>::new(runner).unwrap();
    let coverage = sim.runner().coverage_audit();
    assert!(coverage.uncovered_checkpointable_plugins.is_empty());
    assert!(
        coverage
            .missing_digest
            .contains(&std::any::type_name::<NarrativeCommandEvent>())
    );
    assert!(
        coverage
            .missing_digest
            .contains(&std::any::type_name::<QuestEvent>())
    );
    sim.register_message::<NarrativeCommandEvent>(1, "reactor.command.v1")
        .unwrap();
    sim.register_message::<QuestEvent>(2, "reactor.quest.v1")
        .unwrap();
    sim.runner().require_coverage(false).unwrap();
    sim
}

#[test]
fn fixed_command_message_preserves_graph_identity_and_arguments() {
    let mut sim = simulation("branch_b_selected");
    let command = NarrativeCommandEvent {
        tick: 1,
        source: NarrativeEffectSource::DialogueCommand {
            graph: product_ref(500),
            node_id: "briefing".into(),
        },
        sequence: 1,
        command: NarrativeCommand::new("ambient").with_arg("level", 2_i64),
    };
    sim.queue_fixed_message(command.clone()).unwrap();
    let input = sim.local_frame(Default::default()).unwrap();
    sim.step(BeforeFrame(0), std::slice::from_ref(&input))
        .unwrap();
    sim.commit_local(&input).unwrap();
    assert_eq!(
        sim.runner()
            .app()
            .world()
            .resource::<FixedEventLog<NarrativeCommandEvent>>()
            .at(1),
        [command]
    );
}

fn host<D: TransportDriver>(
    driver: D,
    local_player: usize,
    manifest: &HostManifest,
    exit_flag: &'static str,
) -> ReactorHost<D> {
    let config = RollbackConfig {
        mode: SessionMode::DeterministicRollback,
        player_count: 2,
        local_player,
        max_prediction: 10,
        max_input_delay: 0,
        initial_input_delay: 0,
        snapshot_capacity: 16,
        input_capacity: 32,
        settled_log_capacity: 128,
        digest_interval: 1,
        match_seed: manifest.seed,
        desync_policy: DesyncPolicy::Halt,
    };
    ArenaHost::new(
        simulation(exit_flag),
        driver,
        NaraInputPredictor,
        QuantizedInputFrame::default(),
        config,
        manifest.clone(),
        1200,
    )
    .unwrap()
}

fn world<D: TransportDriver>(host: &ReactorHost<D>) -> &World {
    host.simulation().unwrap().runner().app().world()
}

fn world_mut<D: TransportDriver>(host: &mut ReactorHost<D>) -> &mut World {
    host.simulation_mut()
        .unwrap()
        .runner_mut()
        .app_mut()
        .world_mut()
        .unwrap()
}

fn settle<D: TransportDriver>(host: &mut ReactorHost<D>) -> Vec<NaraEffect> {
    let generation = host.simulation().unwrap().restore_generation();
    let mut output = Vec::new();
    host.settle(
        generation,
        |sim| Ok(sim.runner_mut().app_mut().world_mut()?),
        |batch| {
            output.extend_from_slice(batch);
            Ok(())
        },
    )
    .unwrap();
    output
}

fn confirm_commands<D: TransportDriver>(host: &mut ReactorHost<D>) -> Vec<String> {
    let through = settled_to_nara_tick(host.session().frontier().committed.unwrap()).unwrap();
    world_mut(host)
        .resource_mut::<NarrativeConfirmedEffects>()
        .confirm_through(through)
        .into_iter()
        .map(|record| record.payload.command.id)
        .collect()
}

struct Peers {
    delayed: ReactorHost<InMemoryServerDriver>,
    direct: ReactorHost<InMemoryClientDriver>,
}

impl Peers {
    fn predict(exit_flag: &'static str) -> Self {
        let server = InMemoryServerDriver::new(Default::default(), SequentialAuthHook::default());
        let client = server.connect_local_client(Vec::new());
        let id = client.session_id();
        let manifest = HostManifest {
            mode: NetMode::Arena,
            fixed_dt_nanos: STEP.as_nanos() as u64,
            seed: 7,
            max_seats: 2,
            input_layout_version: 1,
            quantization_version: 1,
            schema_fingerprint: SchemaTable::new().fingerprint(),
            content_digest: [0; 32],
            ai_nav_digest: [0; 32],
            dictionary_digest: [0; 32],
            physics_backend_tag: 0,
            physics_ppm_2d: 0.,
            capacity_3d: Default::default(),
        };
        let mut delayed = host(server, 1, &manifest, exit_flag);
        let mut direct = host(client, 0, &manifest, exit_flag);
        delayed.poll(Timestamp(0), Default::default());
        direct.poll(Timestamp(0), Default::default());
        delayed.bind_peer_player(id, 0, &manifest).unwrap();
        direct.bind_peer_player(id, 1, &manifest).unwrap();
        let mut peers = Self { delayed, direct };
        for tick in 1..=105 {
            peers.step(tick);
        }
        assert_eq!(peers.direct.session().total_replay_steps(), 0);
        assert_eq!(peers.delayed.session().current_frame(), BeforeFrame(105));
        assert_eq!(
            settled_to_nara_tick(peers.delayed.session().frontier().committed.unwrap()).unwrap(),
            99
        );
        assert!(confirm_commands(&mut peers.delayed).is_empty());
        assert!(settle(&mut peers.delayed).is_empty());
        assert_eq!(
            world(&peers.delayed)
                .resource::<NarrativeConfirmedEffects>()
                .pending_count(),
            2
        );
        assert_eq!(
            world(&peers.delayed)
                .resource::<NarrativeState>()
                .blackboard()
                .get_bool("alpha_escaped"),
            Some(true)
        );
        peers
    }

    fn step(&mut self, tick: u64) {
        let now = Timestamp(tick);
        self.direct.poll(now, Default::default());
        let mut input = QuantizedInputFrame::default();
        if tick == 100 {
            input.edges.push(QuantizedActionEdge {
                seat: 0,
                action: "stabilize".into(),
                context: "gameplay".into(),
                phase: ActionPhase::Started,
                value: QuantizedActionValue::Button(true),
            });
        }
        assert!(matches!(
            self.direct.advance(input, now).unwrap(),
            AdvanceOutcome::Advanced { .. }
        ));
        if !(100..=105).contains(&tick) {
            self.delayed.poll(now, Default::default());
        }
        assert!(matches!(
            self.delayed
                .advance(QuantizedInputFrame::default(), now)
                .unwrap(),
            AdvanceOutcome::Advanced { .. }
        ));
    }

    fn finish(&mut self) {
        for tick in 106..=110 {
            self.step(tick);
        }
        assert_eq!(self.delayed.session().total_replay_steps(), 6);
        assert_eq!(self.direct.session().total_replay_steps(), 0);
        assert_eq!(
            self.delayed.simulation().unwrap().state_digest().unwrap(),
            self.direct.simulation().unwrap().state_digest().unwrap()
        );
        assert_eq!(
            world(&self.delayed).resource::<NarrativeState>(),
            world(&self.direct).resource::<NarrativeState>()
        );
        let commands = confirm_commands(&mut self.delayed);
        assert_eq!(commands, ["grant_stabilizer_cell", "unlock_campaign_beta"]);
        assert_eq!(commands, confirm_commands(&mut self.direct));
        assert!(confirm_commands(&mut self.delayed).is_empty());
    }
}

#[test]
fn replay_abort_rescues_pending_branch_and_retry_revokes_predicted_exit() {
    let mut peers = Peers::predict("branch_a_selected");
    let delayed = &mut peers.delayed;
    assert_eq!(delayed.session().effects().pending_len(), 1);
    let before = delayed.simulation().unwrap().state_digest().unwrap();
    world_mut(delayed).insert_resource(FailReplay);
    let now = Timestamp(106);
    delayed.poll(now, Default::default());
    assert!(
        delayed
            .advance(QuantizedInputFrame::default(), now)
            .is_err()
    );
    let poll = delayed.poll(now, Default::default());
    let abort = poll
        .events
        .into_iter()
        .find_map(|event| match event {
            ArenaRoomEvent::RollbackAborted(abort) => Some(abort),
            _ => None,
        })
        .expect("replay aborted");
    assert!(matches!(
        abort.reason,
        RollbackAbortReason::Backend(NetError::InvalidConfig("injected replay failure"))
    ));
    assert_eq!(abort.disposition, AbortDisposition::RescuedToPrePlan);
    assert!(abort.rescue_failure.is_none());
    assert_eq!(delayed.session().current_frame(), BeforeFrame(105));
    assert_eq!(
        delayed.simulation().unwrap().state_digest().unwrap(),
        before
    );
    assert_eq!(
        world(delayed)
            .resource::<NarrativeConfirmedEffects>()
            .pending_count(),
        2
    );
    assert_eq!(delayed.session().effects().pending_len(), 1);
    assert!(settle(delayed).is_empty());
    world_mut(delayed).remove_resource::<FailReplay>();
    peers.finish();
    assert!(settle(&mut peers.delayed).is_empty());
    assert_eq!(peers.delayed.session().effects().pending_len(), 0);
}

#[test]
fn late_choice_creates_one_confirmed_exit_with_its_original_tick_and_outcome() {
    let mut peers = Peers::predict("branch_b_selected");
    assert_eq!(peers.delayed.session().effects().pending_len(), 0);
    peers.finish();
    let exits = settle(&mut peers.delayed);
    assert_eq!(exits, settle(&mut peers.direct));
    assert_eq!(exits.len(), 1);
    assert_eq!(exits[0].source, "nara.exit");
    assert_eq!(exits[0].settled_nara_tick, 100);
    let outcome = exits[0].exit_outcome().unwrap();
    assert_eq!(outcome.exit, Some(AppExit::Requested));
    assert_eq!(outcome.status.fixed_tick, 100);
    assert!(settle(&mut peers.delayed).is_empty());
}
