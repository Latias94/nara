//! Deterministic test driver. All retained input and state live in Reelback.
use nara_app::App;
use nara_input::{InputSeatId, RecordedActions};
use nara_net::{
    NetError,
    input::{NaraInputPredictor, QuantizedInputFrame},
    rollback::{NaraEffect, NaraSimulation, NaraSnapshot, RollbackWorldRunner},
};
use reelback_core::*;
use std::time::Duration;

pub(super) const fn setup(
    dt: Duration,
    players: usize,
    prediction: u16,
    delay: u8,
) -> (Duration, RollbackConfig) {
    (
        dt,
        RollbackConfig {
            player_count: players,
            local_player: 0,
            max_prediction: prediction,
            max_input_delay: 8,
            initial_input_delay: delay,
            snapshot_capacity: prediction as usize + 1,
            input_capacity: prediction as usize + 9,
            settled_log_capacity: prediction as usize,
            digest_interval: std::num::NonZeroU32::new(1),
            desync_policy: DesyncPolicy::Halt,
        },
    )
}
pub(super) struct Scenario {
    pub sim: NaraSimulation<QuantizedInputFrame>,
    pub core: DeterministicSession<NaraSnapshot, QuantizedInputFrame, NaraEffect>,
}
impl Drop for Scenario {
    fn drop(&mut self) {
        self.core.close(&mut self.sim)
    }
}
impl Scenario {
    pub fn start(
        (dt, cfg): (Duration, RollbackConfig),
        runner: RollbackWorldRunner,
    ) -> Result<Self, NetError> {
        Self::start_with((dt, cfg), runner, |_| Ok(()))
    }
    pub fn start_with(
        (dt, cfg): (Duration, RollbackConfig),
        runner: RollbackWorldRunner,
        configure: impl FnOnce(&mut NaraSimulation<QuantizedInputFrame>) -> Result<(), NetError>,
    ) -> Result<Self, NetError> {
        let mut sim = NaraSimulation::with_step(runner, dt)?;
        configure(&mut sim)?;
        let mut core = DeterministicSession::new(cfg, QuantizedInputFrame::default()).unwrap();
        core.initialize(&mut sim, 5).unwrap();
        Ok(Self { sim, core })
    }
    pub fn app(&self) -> &App {
        self.sim.runner().app()
    }
    pub fn app_mut(&mut self) -> &mut App {
        self.sim.runner_mut().app_mut()
    }
    pub fn fixed_tick(&self) -> u64 {
        self.core.current_frame().get()
    }
    pub fn committed(&self) -> u64 {
        self.core.frontier().committed().map_or(0, |t| t.get() + 1)
    }
    pub fn settled(&self, tick: u64) -> Option<[u8; 32]> {
        self.core
            .settled_log()
            .get(CompletedTick(tick - 1))
            .map(|e| e.state_digest)
    }
    pub fn confirm(
        &mut self,
        seat: InputSeatId,
        tick: u64,
        a: RecordedActions,
    ) -> Result<Option<u64>, NetError> {
        self.confirm_batch([(seat, tick, a)])
    }
    pub fn confirm_batch(
        &mut self,
        rows: impl IntoIterator<Item = (InputSeatId, u64, RecordedActions)>,
    ) -> Result<Option<u64>, NetError> {
        for (seat, tick, a) in rows {
            let input = QuantizedInputFrame::from_recorded_actions(&a, false, vec![])?;
            self.core
                .receive_remote_input(seat.get() as usize, BeforeFrame(tick - 1), input)
                .unwrap();
        }
        Ok(
            match self
                .core
                .execute_reconcile(&mut self.sim, &NaraInputPredictor, &mut NoopTelemetrySink)
                .unwrap()
            {
                ReconcileOutcome::UpToDate { .. } => None,
                ReconcileOutcome::Replayed { restore_frame, .. } => Some(restore_frame.get() + 1),
            },
        )
    }
    pub fn send_local(&mut self, a: RecordedActions) -> Result<u64, NetError> {
        let frame = self.sim.local_frame(a)?;
        Ok(self.core.submit_local_input(frame).unwrap().0.get() + 1)
    }
    pub fn step(&mut self) -> Result<[u8; 32], NetError> {
        let frame = self.core.current_frame();
        let local = self.core.local_input(frame).cloned();
        let result = self
            .core
            .execute_advance(&mut self.sim, &NaraInputPredictor, &mut NoopTelemetrySink)
            .map_err(|a| NetError::Rollback(Box::new(a)))?;
        let AdvanceOutcome::Advanced {
            digest: Some(d), ..
        } = result
        else {
            panic!("unexpected step {result:?}")
        };
        if let Some(input) = local {
            self.sim.commit_local(&input)?
        }
        Ok(d)
    }
    pub fn verify(&mut self, tick: u64, digest: [u8; 32]) -> DigestVerifyOutcome {
        self.core.verify_remote_digest(
            RemoteDigestSample {
                peer: PeerId(1),
                tick: CompletedTick(tick - 1),
                digest: DigestKind::PerTick(digest),
                basis_token: self.core.basis().token,
                stage_digests: None,
            },
            None,
            &mut NoopTelemetrySink,
        )
    }
}
