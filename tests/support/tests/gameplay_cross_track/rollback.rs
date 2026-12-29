use super::*;
use nara_app::{
    ConfirmedEffectQueue, CueConfirmationPolicy, CueError, CuePresenter, CueReconcileAction,
    PresentationCue, PresentationCueKey, PresentationCueReconciler,
};
use nara_ecs::Resource;
use nara_input::{ActionContext, ActionValue, FixedActionState, InputPlugin, RecordedActions};
use nara_net::{
    NetError,
    input::{NaraInputPredictor, QuantizedInputFrame as Frame},
    participant::PortableParticipant,
    reelback_core::{
        AdvanceOutcome, BeforeFrame, CompletedTick, DesyncPolicy, EntityKey, NoopTelemetrySink,
        ReconcileOutcome, RollbackBackend, RollbackConfig, RollbackSession, SessionMode,
    },
    rollback::{NaraEffect, NaraSimulation, NaraSnapshot, RollbackWorldRunner, StagedEffects},
};

#[path = "stress.rs"]
mod stress;
type Sim = NaraSimulation<Frame>;
struct GameplaySection;
impl PortableParticipant for GameplaySection {
    fn section_id(&self) -> &'static str {
        PORTABLE_SECTION_ID
    }
    fn export(&self, w: &World) -> Result<Vec<u8>, NetError> {
        export_portable(
            w.resource::<GameplayState>(),
            w.resource::<GameplayRuntime>().catalog().unwrap(),
        )
        .map_err(|e| NetError::PortableCheckpoint(e.to_string()))
    }
    fn import(&self, w: &mut World, bytes: &[u8]) -> Result<(), NetError> {
        let catalog = w.resource::<GameplayRuntime>().catalog().unwrap();
        let state = import_portable(bytes, catalog)
            .map_err(|e| NetError::PortableCheckpoint(e.to_string()))?;
        w.insert_resource(state);
        Ok(())
    }
}
fn game(catalog: GameplayCatalogAsset, count: u8) -> App {
    let mut app = App::new();
    let mut state = GameplayState::new(catalog.binding());
    for key in (1..=count).map(actor) {
        state.actors.insert(key, GameplayActor::new(key, &catalog));
    }
    app.insert_resource(GameplayRuntime::new(catalog))
        .unwrap()
        .insert_resource(state)
        .unwrap()
        .add_plugins((InputPlugin, GameplayPlugin))
        .unwrap();
    assert!(!app.world().contains_resource::<nara_asset::AssetServer>());
    app
}
fn runner(app: App) -> Result<RollbackWorldRunner, NetError> {
    RollbackWorldRunner::new_with(app, |runner| {
        assert_eq!(PORTABLE_SECTION_ID, "nara.gameplay.state.v1");
        runner.register_portable(GameplaySection)?;
        runner.require_coverage(true)
    })
}
fn state(sim: &Sim) -> &GameplayState {
    sim.runner().app().world().resource()
}

// Host scratch is discarded on errors, never part of the checkpoint.
#[derive(Resource, Default)]
struct Interval(Vec<GameplayTickOutput>, Option<GameplayState>);
const REMOTE: InputSeatId = InputSeatId::new(1);
fn fight(
    runtime: Res<GameplayRuntime>,
    mut state: ResMut<GameplayState>,
    fixed: Res<FixedActionState>,
    mut interval: ResMut<Interval>,
    mut journal: ResMut<StagedEffects>,
) {
    let mut frame = tick(&state);
    let t = frame.sim_tick.0;
    let remote = fixed.for_seat(REMOTE);
    let a = actor(1);
    let b = actor(2);
    if t == 0 {
        frame
            .commands
            .extend([transition(a, "strike", None), transition(b, "strike", None)]);
    } else {
        frame.combat.hurtboxes = vec![hurt(a), hurt(b)];
    }
    if remote.pressed("advance") {
        frame.combat.origins.push((
            b,
            Position3 {
                x: SpatialUnits::new(256).unwrap(),
                ..Default::default()
            },
        ));
    }
    frame.input = super::input::project(&fixed);
    if let Some(intent) = state.input.seats.get(&REMOTE).and_then(|q| {
        q.iter()
            .find(|i| i.action_id.as_str() == "dash" && i.phase == GameplayInputPhase::Started)
    }) {
        frame
            .commands
            .push(transition(b, "dash", Some(intent.token)));
    }
    let out = runtime.step(&mut state, &frame).unwrap();
    if t == 1 {
        assert_eq!(out.hits.hits.len(), 2);
        for key in [a, b] {
            assert_eq!(
                state.actors[&key].attributes.current[&"health".into()],
                value(90)
            );
            assert_eq!(state.actors[&key].clock.pending_freeze, TickSpan(2));
            assert_eq!(state.actors[&key].combat.consumed_hits.len(), 1);
        }
    }
    if matches!(t, 2 | 3) {
        assert!(out.hits.hits.is_empty());
        for player in state.actors.values() {
            assert_eq!(player.clock.tick, ActorTick(2));
            assert_eq!(
                player.combat.active_attack.as_ref().unwrap().cursor,
                ActionTick(2)
            );
        }
        if remote.pressed("dash") {
            assert_eq!(
                state.input.seats[&REMOTE]
                    .front()
                    .unwrap()
                    .action_id
                    .as_str(),
                "dash"
            );
        }
    }
    if t == 4 && remote.pressed("dash") {
        assert!(out.events.iter().any(|event| matches!(
            event, GameplayEvent::Transition { actor, outcome: TransitionOutcome::Cancelled { .. } } if *actor == b
        )));
        assert!(state.input.seats[&REMOTE].is_empty());
        assert!(out.hits.hits.is_empty());
        assert!(
            state.actors[&a]
                .combat
                .consumed_hits
                .iter()
                .all(|h| h.pulse == 0)
        );
    }
    interval.0.push(out);
    if remote.pressed("fail") {
        interval.1 = Some(state.clone());
        assert!(
            journal
                .emit(EntityKey::try_from_raw(1, 1).unwrap(), "", vec![])
                .is_err()
        );
    }
}
fn late(t: u64, fail: bool) -> Frame {
    let action = match t {
        1 => "advance",
        5 if fail => "fail",
        _ => "dash",
    };
    let edges = (t == 2).then(|| super::input::dash(REMOTE, nara_input::ActionPhase::Started));
    let actions = RecordedActions::from_parts(
        [(
            REMOTE,
            nara_input::ActionId::new(action).unwrap(),
            ActionContext::gameplay(),
            ActionValue::pressed(),
        )],
        edges,
        [],
    )
    .unwrap();
    Frame::from_recorded_actions(&actions, false, vec![]).unwrap()
}
#[derive(Clone, PartialEq)]
struct Cue(PresentationIntent);
impl PresentationCue for Cue {
    fn key(&self) -> PresentationCueKey {
        let slot = if self.0.actor == actor(1) {
            1
        } else {
            assert_eq!(self.0.actor, actor(2));
            2
        };
        PresentationCueKey {
            sim_tick: self.0.sim_tick.0,
            source: (slot << 32) | u128::from(self.0.actor.incarnation),
            cue: self.0.ordinal.into(),
        }
    }
    fn policy(&self) -> CueConfirmationPolicy {
        CueConfirmationPolicy::Speculative
    }
}
#[derive(Default)]
struct Presenter(Vec<(CueReconcileAction, PresentationCueKey)>);
impl CuePresenter<Cue, ()> for Presenter {
    type Error = std::convert::Infallible;
    fn admit(&mut self, action: CueReconcileAction, cue: &Cue) -> Result<(), Self::Error> {
        self.0.push((action, cue.key()));
        Ok(())
    }
    fn correct(&mut self, action: CueReconcileAction, cue: &Cue, binding: Option<&mut ()>) {
        assert!(binding.is_some());
        self.0.push((action, cue.key()));
    }
}
#[derive(Default)]
pub(super) struct Host {
    cues: PresentationCueReconciler<Cue>,
    presenter: Presenter,
    effects: ConfirmedEffectQueue<PendingSettledEffect, (SimTick, ActorKey, u32)>,
}
impl Host {
    pub(super) fn record_before_save(&mut self, state: &GameplayState, out: &GameplayTickOutput) {
        let t = out.sim_tick.0;
        self.cues.begin_replay_batch(t, t, 0).unwrap();
        self.cues
            .record_tick_cues(
                t,
                &out.presentation
                    .iter()
                    .cloned()
                    .map(Cue)
                    .collect::<Vec<_>>(),
            )
            .unwrap();
        self.cues.finish_replay_batch(&mut self.presenter).unwrap();
        self.replace_branch(state, t);
        self.settle(CompletedTick(t));
    }
    pub(super) fn reload(
        &mut self,
        snapshot: &GameplaySnapshot,
        catalog: &GameplayCatalogAsset,
    ) -> Result<GameplayState, GameplayError> {
        let candidate = restore_snapshot(snapshot, catalog)?;
        *self = Self::default();
        Ok(candidate)
    }
    pub(super) fn history(&self) -> (Option<u64>, usize, u64) {
        (
            self.cues.confirmed_tick(),
            self.presenter.0.len(),
            self.effects.delivery_sequence(),
        )
    }
    fn publish(&mut self, sim: &mut Sim, first: u64, last: u64) {
        let rows = std::mem::take(
            &mut sim
                .runner_mut()
                .app_mut()
                .world_mut()
                .unwrap()
                .resource_mut::<Interval>()
                .0,
        );
        assert!(rows.iter().map(|r| r.sim_tick.0).eq(first..=last));
        self.cues
            .begin_replay_batch(first, last, sim.restore_generation())
            .unwrap();
        for row in rows {
            let cues: Vec<_> = row.presentation.into_iter().map(Cue).collect();
            self.cues.record_tick_cues(row.sim_tick.0, &cues).unwrap();
        }
        self.cues.finish_replay_batch(&mut self.presenter).unwrap();
        self.replace_branch(state(sim), first);
    }
    fn replace_branch(&mut self, state: &GameplayState, first: u64) {
        self.effects.rollback_from(first);
        for e in &state.pending_settled_effects {
            self.effects
                .enqueue(e.sim_tick.0, (e.sim_tick, e.actor, e.ordinal), e.clone());
        }
    }
    fn settle(&mut self, through: CompletedTick) -> Vec<PendingSettledEffect> {
        let t = through.get();
        self.cues.settle_confirmed(t, &mut self.presenter).unwrap();
        let batch = self.effects.prepare_through(t, 16).unwrap();
        self.effects.abort_prepared(batch.token).unwrap();
        let retry = self.effects.prepare_through(t, 16).unwrap();
        assert_eq!(batch.records, retry.records);
        let committed = self.effects.commit_prepared(retry.token).unwrap();
        assert_eq!(committed, batch.records);
        committed.into_iter().map(|r| r.payload).collect()
    }
}
fn correction(fail: bool) {
    let mut app = game(catalog(&sword()), 2);
    app.init_resource::<Interval>()
        .unwrap()
        .add_systems(CoreStage::FixedUpdate, fight.in_set(GameplaySet::Simulate))
        .unwrap();
    let mut sim = Sim::new(runner(app).unwrap()).unwrap();
    let config = RollbackConfig {
        mode: SessionMode::DeterministicRollback,
        player_count: 2,
        local_player: 0,
        max_prediction: 8,
        initial_input_delay: 0,
        max_input_delay: 0,
        snapshot_capacity: 16,
        input_capacity: 16,
        settled_log_capacity: 16,
        digest_interval: 1,
        match_seed: 1,
        desync_policy: DesyncPolicy::Halt,
    };
    let mut session =
        RollbackSession::<NaraSnapshot, Frame, NaraEffect>::new(config, Frame::default()).unwrap();
    session.initialize_from_host(&mut sim).unwrap();
    let mut host = Host::default();
    for t in 0..=5 {
        let (frame, _) = session.submit_local_input(Frame::default()).unwrap();
        if t == 0 {
            session
                .try_receive_remote_input(1, frame, Frame::default())
                .unwrap();
        }
        let advance = session
            .execute_advance_effectful(&mut sim, &NaraInputPredictor, &mut NoopTelemetrySink)
            .unwrap();
        assert!(
            matches!(advance, AdvanceOutcome::Advanced { stepped_frame, replayed_steps: 0, .. } if stepped_frame == BeforeFrame(t))
        );
        host.publish(&mut sim, t, t);
    }
    let horizon = session.frontier().committed.unwrap();
    assert_eq!(horizon, CompletedTick(0));
    let starts = host.settle(horizon);
    assert_eq!(starts.len(), 2);
    assert!(starts.iter().all(|e| e.effect_id.as_str() == "start"));
    assert_eq!(host.effects.pending_count(), 2);
    let before = state(&sim).clone();
    assert_eq!(
        before.actors[&actor(1)].attributes.current[&"health".into()],
        value(80)
    );
    let keys: Vec<_> = host.presenter.0.iter().map(|(_, k)| *k).collect();
    assert_eq!(keys.len(), 4);
    let obsolete = plan_tick(&catalog(&sword()), &before, &tick(&before)).unwrap();
    let mut saved = None;
    sim.capture(&mut saved).unwrap();
    for t in 1..=5 {
        session
            .try_receive_remote_input(1, BeforeFrame(t), late(t, fail))
            .unwrap();
    }
    let result =
        session.execute_reconcile_effectful(&mut sim, &NaraInputPredictor, &mut NoopTelemetrySink);
    if fail {
        assert!(result.is_err());
        let partial = std::mem::take(
            &mut sim
                .runner_mut()
                .app_mut()
                .world_mut()
                .unwrap()
                .resource_mut::<Interval>()
                .0,
        );
        assert!(
            partial
                .iter()
                .any(|r| r.presentation.iter().any(|i| i.cue.as_str() == "dash"))
        );
        // The session rescues automatically before returning the error. Observe the
        // failed tick from host scratch and verify rescue before any manual restore.
        let failed_branch = sim
            .runner_mut()
            .app_mut()
            .world_mut()
            .unwrap()
            .resource_mut::<Interval>()
            .1
            .take()
            .unwrap();
        assert_eq!(state(&sim), &before);
        assert_ne!(failed_branch, before);
        assert_eq!(
            failed_branch.actors[&actor(1)].attributes.current[&"health".into()],
            value(90)
        );
        let pending = host.cues.pending();
        let starts_before = host.presenter.0.clone();
        let generation = sim.restore_generation();
        host.cues.begin_replay_batch(1, 5, generation).unwrap();
        let mut staged = Vec::new();
        for row in partial {
            let cues: Vec<_> = row.presentation.into_iter().map(Cue).collect();
            staged.extend(cues.iter().map(|cue| cue.key()));
            host.cues.record_tick_cues(row.sim_tick.0, &cues).unwrap();
        }
        let dash = *staged.iter().find(|k| !keys.contains(k)).unwrap();
        host.cues.discard_replay_batch();
        assert_eq!(host.cues.pending(), pending);
        assert_eq!(host.presenter.0, starts_before);
        assert_eq!(host.cues.physical_starts(dash), 0);
        assert!(host.cues.binding(dash).is_none());
        for &key in &keys {
            assert_eq!(host.cues.physical_starts(key), 1);
        }
        sim.restore(saved.as_ref().unwrap()).unwrap();
        assert_eq!(state(&sim), &before);
        host.cues
            .begin_replay_batch(6, 6, sim.restore_generation())
            .unwrap();
        host.cues.record_tick_cues(6, &[]).unwrap();
        host.cues.finish_replay_batch(&mut host.presenter).unwrap();
        assert_eq!(host.cues.pending(), pending);
        assert_eq!(host.presenter.0, starts_before);
        host.replace_branch(state(&sim), 1);
        assert!(host.settle(horizon).is_empty());
        assert_eq!(host.effects.delivery_sequence(), 2);
        assert_eq!(host.effects.pending_count(), 2);
        assert_eq!(host.presenter.0.len(), 4);
    } else {
        assert!(matches!(
            result.unwrap(),
            ReconcileOutcome::Replayed {
                restore_frame: BeforeFrame(1),
                replayed_steps: 5,
                ..
            }
        ));
        assert_eq!(sim.restore_generation(), 1);
        let s = state(&sim);
        assert_eq!(
            s.actors[&actor(1)].attributes.current[&"health".into()],
            value(90)
        );
        assert_eq!(
            s.actors[&actor(2)].attributes.current[&"health".into()],
            value(80)
        );
        assert!(
            s.actors[&actor(1)]
                .combat
                .consumed_hits
                .iter()
                .any(|h| h.target == actor(2) && h.pulse == 1)
        );
        assert_eq!((s.sim_tick, s.revision), (before.sim_tick, before.revision));
        let mut expected = starts;
        expected.push(PendingSettledEffect {
            sim_tick: SimTick(4),
            actor: actor(1),
            ordinal: 6,
            effect_id: "reward".into(),
            payload: Vec::new(),
        });
        assert_eq!(s.pending_settled_effects, expected);
        let mut corrected = s.clone();
        assert_eq!(
            commit_tick(&mut corrected, obsolete),
            Err(GameplayError::StaleRevision)
        );
        assert_eq!(&corrected, s);
        host.publish(&mut sim, 1, 5);
        for (i, k) in keys.into_iter().enumerate() {
            assert_eq!(host.cues.physical_starts(k), 1);
            let action = if i == 3 {
                CueReconcileAction::CancelGraceFade
            } else {
                CueReconcileAction::ReuseExisting
            };
            assert!(host.presenter.0.contains(&(action, k)));
        }
        let confirmed = session.frontier().committed.unwrap();
        assert_eq!(confirmed, CompletedTick(5));
        let rewards = host.settle(confirmed);
        assert_eq!(rewards.len(), 1);
        assert_eq!(rewards[0].actor, actor(1));
        assert_eq!(rewards[0].effect_id.as_str(), "reward");
        assert!(host.settle(confirmed).is_empty());
        assert_eq!(host.effects.delivery_sequence(), 3);
        assert_eq!(
            host.cues.begin_replay_batch(5, 6, sim.restore_generation()),
            Err(CueError::Rejected(CueReconcileAction::ReportInvalidHorizon))
        );
    }
    sim.recycle_slot(&mut saved);
    session.close(&mut sim);
}
#[test]
fn five_late_inputs_reconcile_the_sword_trade_and_dash() {
    correction(false);
}
#[test]
fn failed_resimulation_restores_branch_without_redelivery() {
    correction(true);
}

fn reward(tick: u64, ordinal: u32) -> PendingSettledEffect {
    PendingSettledEffect {
        sim_tick: SimTick(tick),
        actor: actor(1),
        ordinal,
        effect_id: "reward".into(),
        payload: vec![],
    }
}
#[test]
fn peer_digest_ignores_thirty_ticks_of_confirmation_lag() {
    let mut peers = [0, 30].map(|_| runner(game(catalog(&sword()), 1)).unwrap());
    for tick in 0..60 {
        for (peer, delay) in peers.iter_mut().zip([0, 30]) {
            let mut state = peer
                .app_mut()
                .world_mut()
                .unwrap()
                .resource_mut::<GameplayState>();
            state.sim_tick = SimTick(tick + 1);
            state.pending_settled_effects.push(reward(tick, 0));
            state.retire_settled(nara_app::SettlementBoundary {
                completed_fixed_tick: (tick + 1).saturating_sub(delay),
                restore_generation: 0,
            });
            assert_eq!(
                state.pending_settled_effects.len() as u64,
                delay.min(tick + 1)
            );
        }
        assert_eq!(
            peers[0].canonical_digest().unwrap(),
            peers[1].canonical_digest().unwrap()
        );
    }
}

#[test]
fn partial_publish_retires_only_acknowledged_prefix_across_plan_and_restore() {
    let catalog = catalog(&sword());
    let mut state = GameplayState::new(catalog.binding());
    state.sim_tick = SimTick(1);
    state.pending_settled_effects = (0..17).map(|ordinal| reward(0, ordinal)).collect();
    let saved = capture_checkpoint(&state, &catalog).unwrap();
    let plan = plan_tick(&catalog, &state, &tick(&state)).unwrap();
    let mut host = Host::default();
    host.replace_branch(&state, 0);
    let first = host.effects.prepare_through(0, 16).unwrap();
    host.effects.abort_prepared(first.token).unwrap();
    let retry = host.effects.prepare_through(0, 16).unwrap();
    let committed = host.effects.commit_prepared(retry.token).unwrap();
    assert_eq!(committed, first.records);
    let cursor = committed.last().unwrap().key;
    assert_eq!(cursor, (SimTick(0), actor(1), 15));
    assert_eq!(state.retire_settled_prefix(cursor), 16);
    assert_eq!(state.retire_settled_prefix(cursor), 0);
    commit_tick(&mut state, plan).unwrap();
    assert_eq!(
        state.pending_settled_effects,
        saved.state.pending_settled_effects[16..]
    );
    state = saved.state;
    host.replace_branch(&state, 0);
    assert_eq!(state.retire_settled_prefix(cursor), 16);
    let last = host.effects.prepare_through(0, 16).unwrap();
    let committed = host.effects.commit_prepared(last.token).unwrap();
    assert_eq!(committed.len(), 1);
    assert_eq!(committed[0].payload, reward(0, 16));
    assert_eq!(host.effects.delivery_sequence(), 17);
    let boundary = nara_app::SettlementBoundary {
        completed_fixed_tick: 1,
        restore_generation: 1,
    };
    assert_eq!(state.retire_settled(boundary), 1);
    assert_eq!(state.retire_settled(boundary), 0);
}
