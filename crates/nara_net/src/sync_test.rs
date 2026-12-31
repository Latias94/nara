//! Headless comparisons at every completed tick, including the final tail.
use crate::{
    NetError,
    input::NetworkInput,
    rollback::{DesyncForensicsRecorder, ForensicsConfig, NaraSimulation},
};
use reelback_core::*;
#[derive(Debug, Clone)]
pub struct SyncLog {
    pub basis: ChecksumBasis,
    pub samples: Vec<(CompletedTick, [u8; 32])>,
}
#[derive(Debug, thiserror::Error)]
pub enum SyncFailure {
    #[error("incomplete or incompatible sync logs")]
    Coverage,
    #[error("simulation diverged at {0:?}")]
    Diverged(CompletedTick),
    #[error("invalid or divergent diagnostics at step {step}, stage {stage}")]
    Stage { step: u64, stage: u8 },
    #[error("rollback harness: {0}")]
    Harness(String),
    #[error(transparent)]
    Backend(#[from] NetError),
}
#[derive(Debug)]
pub struct SyncReport {
    pub direct: SyncLog,
    pub planned_restores: u64,
    /// Replays caused by mispredictions only.
    pub rollback_count: u64,
}
#[derive(Clone, Copy)]
pub struct SyncTest {
    pub seed: u64,
    pub ticks: usize,
}
impl SyncTest {
    pub fn new(seed: u64, ticks: usize) -> Self {
        Self { seed, ticks }
    }

    /// Records a confirmed input tape for subsystem comparison with another run or an arena.
    pub fn record_forensics<I: NetworkInput>(
        &self,
        mut sim: NaraSimulation<I>,
        inputs: &[[I; 2]],
        config: ForensicsConfig,
    ) -> Result<DesyncForensicsRecorder, SyncFailure> {
        if self.ticks == 0 || inputs.len() != self.ticks {
            return Err(SyncFailure::Coverage);
        }
        let start = sim.tick()?;
        let basis = ChecksumBasis::new(self.seed, start);
        sim.enable_forensics(config);
        for row in inputs {
            sim.step_observed(basis, sim.tick()?, row)?;
        }
        sim.take_forensics().ok_or(SyncFailure::Coverage)
    }
    pub fn compare(&self, a: &SyncLog, b: &SyncLog) -> Result<(), SyncFailure> {
        if self.ticks == 0
            || a.basis != b.basis
            || a.basis != ChecksumBasis::new(self.seed, a.basis.origin_frame)
            || a.samples.len() != self.ticks
            || b.samples.len() != self.ticks
        {
            return Err(SyncFailure::Coverage);
        }
        for (i, ((x, _), (y, _))) in a.samples.iter().zip(&b.samples).enumerate() {
            if x != y
                || a.basis
                    .origin_frame
                    .checked_add(i as u64)
                    .map(BeforeFrame::after_step)
                    != Some(*x)
            {
                return Err(SyncFailure::Coverage);
            }
        }
        for ((t, x), (_, y)) in a.samples.iter().zip(&b.samples) {
            if x != y {
                return Err(SyncFailure::Diverged(*t));
            }
        }
        Ok(())
    }
    pub fn verify_diagnostics(
        step: u64,
        a: &impl DeterminismDiagnostics,
        b: &impl DeterminismDiagnostics,
    ) -> Result<(), SyncFailure> {
        let (a, b) = (a.stage_digests(), b.stage_digests());
        if a.len() != 6 || b.len() != 6 {
            return Err(SyncFailure::Coverage);
        }
        for (stage, (x, y)) in a.iter().zip(b).enumerate() {
            let stage = stage as u8;
            if x.stage_id != stage
                || y.stage_id != stage
                || x.step_index != step
                || y.step_index != step
                || x.digest != y.digest
            {
                return Err(SyncFailure::Stage { step, stage });
            }
        }
        Ok(())
    }
    /// A factory creates independent worlds. Each input row is local then remote.
    pub fn run<S: RollbackBackend<Error = NetError>>(
        &self,
        mut factory: impl FnMut() -> S,
        inputs: &[[S::Input; 2]],
    ) -> Result<SyncReport, SyncFailure> {
        if self.ticks == 0 || inputs.len() != self.ticks {
            return Err(SyncFailure::Coverage);
        }
        let direct = self.log(&mut factory(), inputs, false)?;
        let replay = self.log(&mut factory(), inputs, true)?;
        self.compare(&direct, &replay)?;
        Ok(SyncReport {
            direct,
            planned_restores: inputs.len().div_ceil(16) as u64,
            rollback_count: 0,
        })
    }
    fn log<S: RollbackBackend<Error = NetError>>(
        &self,
        sim: &mut S,
        inputs: &[[S::Input; 2]],
        replay: bool,
    ) -> Result<SyncLog, SyncFailure> {
        let start = sim.tick()?;
        let mut samples = Vec::new();
        let mut slot = None;
        let result = (|| {
            for batch in inputs.chunks(16) {
                if replay {
                    let boundary = (sim.tick()?, sim.state_digest()?);
                    sim.capture(&mut slot)?;
                    for row in batch {
                        let f = sim.tick()?;
                        sim.step(
                            f,
                            row,
                            &mut StepContext::new(
                                f,
                                SimulationPass::Live,
                                &mut ConfirmedEffectQueue::new(),
                            ),
                        )?
                    }
                    sim.restore(slot.as_ref().ok_or(SyncFailure::Coverage)?)?;
                    if (sim.tick()?, sim.state_digest()?) != boundary {
                        return Err(SyncFailure::Harness(format!(
                            "incorrect restore at {:?}",
                            boundary.0
                        )));
                    }
                }
                for row in batch {
                    let f = sim.tick()?;
                    let pass = if replay {
                        SimulationPass::Replay
                    } else {
                        SimulationPass::Live
                    };
                    sim.step(
                        f,
                        row,
                        &mut StepContext::new(f, pass, &mut ConfirmedEffectQueue::new()),
                    )?;
                    if f.checked_add(1) != Some(sim.tick()?) {
                        return Err(SyncFailure::Coverage);
                    }
                    samples.push((f.after_step(), sim.state_digest()?))
                }
            }
            Ok(SyncLog {
                basis: ChecksumBasis::new(self.seed, start),
                samples,
            })
        })();
        sim.recycle_slot(&mut slot);
        result
    }
}
#[cfg(feature = "simnet")]
mod chaos {
    use super::*;
    use reelback::simnet::{LinkProfile, SimNetwork};
    fn fail(e: impl std::fmt::Debug) -> SyncFailure {
        SyncFailure::Harness(format!("{e:?}"))
    }
    impl SyncTest {
        pub fn run_chaos<S>(
            &self,
            factory: impl FnMut() -> S,
            inputs: &[[S::Input; 2]],
        ) -> Result<SyncReport, SyncFailure>
        where
            S: RollbackBackend<Error = NetError>,
            S::Input: InputCodec + Default,
        {
            self.run_chaos_with(factory, inputs, &RepeatLastInputPredictor)
        }
        pub fn run_chaos_with<S>(
            &self,
            mut factory: impl FnMut() -> S,
            inputs: &[[S::Input; 2]],
            predictor: &impl InputPredictor<S::Input>,
        ) -> Result<SyncReport, SyncFailure>
        where
            S: RollbackBackend<Error = NetError>,
            S::Input: InputCodec + Default,
        {
            let mut report = self.run(&mut factory, inputs)?;
            let mut sim = factory();
            let cfg = RollbackConfig {
                player_count: 2,
                local_player: 0,
                max_prediction: 12,
                max_input_delay: 0,
                initial_input_delay: 0,
                snapshot_capacity: 32,
                input_capacity: 64,
                settled_log_capacity: self.ticks,
                digest_interval: std::num::NonZeroU32::new(1),
                desync_policy: DesyncPolicy::Halt,
            };
            let mut session =
                DeterministicSession::<_, _, S::Effect>::new(cfg, S::Input::default())
                    .map_err(fail)?;
            let result = (|| {
                let start = session.initialize(&mut sim, self.seed).map_err(fail)?;
                let net = SimNetwork::new(self.seed);
                let mut tx = net.create_endpoint();
                let mut rx = net.create_endpoint();
                let link = LinkProfile {
                    one_way_latency_us: 31000,
                    jitter_us: 12000,
                    random_loss_ppm: 80000,
                    duplicate_ppm: 70000,
                    reorder_ppm: 80000,
                    reorder_extra_delay_us: 35000,
                    ..LinkProfile::lan()
                };
                let (s, _) = net
                    .try_connect_pair(&tx, &rx, link, LinkProfile::lan())
                    .map_err(fail)?;
                let mut confirmed = vec![false; self.ticks];
                let mut first = 0;
                for step in 0..self.ticks.saturating_mul(16).saturating_add(100) {
                    let now = Timestamp::from_millis(step as u64 * 16);
                    let mut events = vec![];
                    let _ = rx.poll(now, &mut events, PollBudget::default());
                    for event in events {
                        if let TransportEvent::Message(m) = event {
                            let mut r = crate::schema::Reader(&m.payload);
                            let i = r.u64()? as usize;
                            if !confirmed[i] {
                                let input = S::Input::decode_input(r.0).map_err(fail)?;
                                session
                                    .receive_remote_input(
                                        1,
                                        start.checked_add(i as u64).ok_or(SyncFailure::Coverage)?,
                                        input,
                                    )
                                    .map_err(fail)?;
                                confirmed[i] = true
                            }
                        }
                    }
                    while first < self.ticks && confirmed[first] {
                        first += 1
                    }
                    if matches!(
                        session
                            .execute_reconcile(&mut sim, predictor, &mut NoopTelemetrySink)
                            .map_err(fail)?,
                        ReconcileOutcome::Replayed { .. }
                    ) {
                        report.rollback_count += 1
                    }
                    session.prune_confirmed_effects();
                    let local = (session.current_frame().get() - start.get()) as usize;
                    if local == self.ticks && first == self.ticks {
                        break;
                    }
                    // Resend holes through the same unreliable link, including after the last step.
                    for i in first..=local.min(self.ticks - 1) {
                        if confirmed[i] || i < local && step % 3 != 0 {
                            continue;
                        }
                        let mut bytes = (i as u64).to_le_bytes().to_vec();
                        S::Input::encode_input(&inputs[i][1], &mut bytes).map_err(fail)?;
                        tx.try_send(s, OutboundMessage::fast_input(bytes, None), now)
                            .map_err(fail)?
                    }
                    tx.flush(now);
                    if local < self.ticks {
                        if session.local_input(session.current_frame()).is_none() {
                            session
                                .submit_local_input(inputs[local][0].clone())
                                .map_err(fail)?;
                        }
                        session
                            .execute_advance(&mut sim, predictor, &mut NoopTelemetrySink)
                            .map_err(fail)?;
                        session.prune_confirmed_effects();
                    }
                }
                let mut samples = vec![];
                for (t, _) in &report.direct.samples {
                    let e = session.settled_log().get(*t).ok_or(SyncFailure::Coverage)?;
                    if e.basis_token != session.basis().token {
                        return Err(SyncFailure::Coverage);
                    }
                    samples.push((e.tick, e.state_digest))
                }
                self.compare(
                    &report.direct,
                    &SyncLog {
                        basis: session.basis(),
                        samples,
                    },
                )?;
                Ok(report)
            })();
            session.close(&mut sim);
            result
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[derive(Default)]
    struct Counter {
        tick: u64,
        value: u64,
        fault: bool,
        corrupt_restore: bool,
        payload: std::rc::Rc<Vec<u8>>,
        peak: std::rc::Rc<std::cell::Cell<usize>>,
    }
    impl RollbackBackend for Counter {
        type Snapshot = (u64, u64);
        type Effect = std::rc::Rc<Vec<u8>>;
        type Error = NetError;
        type Input = u32;
        fn tick(&self) -> Result<BeforeFrame, NetError> {
            Ok(BeforeFrame(self.tick))
        }
        fn capture(&mut self, slot: &mut Option<Self::Snapshot>) -> Result<(), NetError> {
            *slot = Some((self.tick, self.value));
            Ok(())
        }
        fn restore(&mut self, s: &Self::Snapshot) -> Result<(), NetError> {
            (self.tick, self.value) = *s;
            if self.corrupt_restore {
                self.value = 123;
            }
            Ok(())
        }
        fn step(
            &mut self,
            f: BeforeFrame,
            i: &[u32],
            ctx: &mut StepContext<'_, Self::Effect>,
        ) -> Result<(), NetError> {
            assert_eq!(f.get(), self.tick);
            ctx.emit(
                EntityKey::try_from_raw(1, 1).unwrap(),
                0,
                self.payload.clone(),
            );
            // A replay temporarily stages a replacement journal alongside the old one.
            // Measure retained payloads after reconciliation, at each live step.
            if ctx.pass() == SimulationPass::Live {
                let live = std::rc::Rc::strong_count(&self.payload) - 1;
                self.peak.set(self.peak.get().max(live));
            }
            if self.corrupt_restore {
                self.value = 0;
            }
            self.tick += 1;
            self.value = self
                .value
                .wrapping_mul(17)
                .wrapping_add((i[0] + i[1]) as u64)
                .wrapping_add(u64::from(self.fault && self.tick == 137));
            Ok(())
        }
        fn state_digest(&self) -> Result<[u8; 32], NetError> {
            Ok(*blake3::hash(&self.value.to_le_bytes()).as_bytes())
        }
    }
    fn rows() -> Vec<[u32; 2]> {
        (0..360).map(|i| [i, i + 1]).collect()
    }
    #[test]
    fn restore_damage_is_detected_before_step_overwrites_it() {
        let test = SyncTest::new(52, 360);
        assert!(matches!(
            test.run(
                || Counter {
                    corrupt_restore: true,
                    ..Default::default()
                },
                &rows()
            ),
            Err(SyncFailure::Harness(_))
        ));
        assert_eq!(
            test.run(Counter::default, &rows())
                .unwrap()
                .planned_restores,
            23
        );
    }
    #[test]
    #[cfg(feature = "simnet")]
    fn chaos_retains_only_prediction_window_effects() {
        let peak = std::rc::Rc::new(std::cell::Cell::new(0));
        let inputs = rows();
        let report = SyncTest::new(52, inputs.len())
            .run_chaos(
                || Counter {
                    peak: peak.clone(),
                    payload: std::rc::Rc::new(vec![42; 1024]),
                    ..Default::default()
                },
                &inputs,
            )
            .unwrap();
        assert!(report.rollback_count > 0);
        assert!((2..=12).contains(&peak.get()), "peak {}", peak.get());
    }
    #[test]
    fn clean_360_ticks() {
        let test = SyncTest::new(52, 360);
        let inputs = rows();
        assert_eq!(
            test.run(Counter::default, &inputs)
                .unwrap()
                .direct
                .samples
                .len(),
            360
        );
        #[cfg(feature = "simnet")]
        assert!(
            test.run_chaos(Counter::default, &inputs)
                .unwrap()
                .rollback_count
                > 0
        )
    }
    #[test]
    fn fault_is_localized() {
        let mut fault = false;
        let result = SyncTest::new(52, 360).run(
            || {
                let sim = Counter {
                    fault,
                    ..Default::default()
                };
                fault = true;
                sim
            },
            &rows(),
        );
        assert!(matches!(
            result,
            Err(SyncFailure::Diverged(CompletedTick(136)))
        ))
    }
    #[test]
    fn disjoint_logs_fail() {
        let test = SyncTest::new(52, 1);
        let mut a = SyncLog {
            basis: ChecksumBasis::new(52, BeforeFrame(0)),
            samples: vec![],
        };
        assert!(test.compare(&a, &a).is_err());
        a.samples.push((CompletedTick(0), [0; 32]));
        let mut b = a.clone();
        b.samples[0].0 = CompletedTick(1);
        assert!(test.compare(&a, &b).is_err())
    }
}
#[test]
fn validates_all_six_physics_stages() {
    #[derive(Clone)]
    struct Stages(Vec<StageDigestEntry>);
    impl DeterminismDiagnostics for Stages {
        fn stage_digests(&self) -> &[StageDigestEntry] {
            &self.0
        }
        fn parity_digest(&self) -> [u8; 32] {
            [0; 32]
        }
    }
    let a = Stages(
        (0..6)
            .map(|stage_id| StageDigestEntry {
                step_index: 137,
                stage_id,
                digest: [stage_id; 32],
            })
            .collect(),
    );
    let mut b = a.clone();
    SyncTest::verify_diagnostics(137, &a, &b).unwrap();
    b.0[4].digest[0] ^= 1;
    assert!(matches!(
        SyncTest::verify_diagnostics(137, &a, &b),
        Err(SyncFailure::Stage {
            step: 137,
            stage: 4
        })
    ));
    b.0[4] = a.0[4];
    b.0[1].step_index = 138;
    assert!(SyncTest::verify_diagnostics(137, &a, &b).is_err());
    b.0[1] = a.0[1];
    b.0[0].stage_id = 1;
    assert!(SyncTest::verify_diagnostics(137, &a, &b).is_err());
    b.0.pop();
    assert!(SyncTest::verify_diagnostics(137, &a, &b).is_err());
}
