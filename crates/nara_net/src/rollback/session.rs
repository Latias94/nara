use std::collections::{BTreeMap, BTreeSet, VecDeque};

use nara_app::AppFrameOutcome;
use nara_input::{InputSeatId, RecordedActions};

use crate::{NetError, NetTick};

use super::{
    DesyncReport, RollbackCheckpoint, RollbackConfig, RollbackInput, RollbackInputQueue,
    RollbackWorldRunner, SyncDigestRecord, input_queue::next_tick,
};

struct SimulatedTick {
    tick: NetTick,
    before: RollbackCheckpoint,
    local: [u8; 32],
    predicted: Option<[u8; 32]>,
}

/// Owns a fixed simulation timeline. Incoming input is confirmed by seat and tick. Batch
/// confirmations from the same receive pass to restore once, at the earliest misprediction.
pub struct RollbackSession {
    config: RollbackConfig,
    runner: RollbackWorldRunner,
    inputs: RollbackInputQueue,
    history: VecDeque<SimulatedTick>,
    confirmed_through: NetTick,
    remote_digests: BTreeMap<NetTick, [u8; 32]>,
    verified_through: NetTick,
    desync: Option<DesyncReport>,
}

impl RollbackSession {
    pub fn new(config: RollbackConfig, runner: RollbackWorldRunner) -> Result<Self, NetError> {
        let tick = runner.tick()?;
        Ok(Self {
            config,
            runner,
            inputs: RollbackInputQueue::new(config, tick)?,
            history: VecDeque::new(),
            confirmed_through: tick,
            remote_digests: BTreeMap::new(),
            verified_through: tick,
            desync: None,
        })
    }

    pub const fn config(&self) -> RollbackConfig {
        self.config
    }

    pub const fn app(&self) -> &nara_app::App {
        self.runner.app()
    }

    /// Access the app for host work at the fixed boundary.
    pub fn app_mut(&mut self) -> &mut nara_app::App {
        self.runner.app_mut()
    }

    pub const fn current_tick(&self) -> NetTick {
        self.inputs.latest_tick()
    }

    pub const fn confirmed_through(&self) -> NetTick {
        self.confirmed_through
    }

    pub const fn desync(&self) -> Option<DesyncReport> {
        self.desync
    }

    pub fn digest_record(&self, tick: NetTick) -> Option<SyncDigestRecord> {
        let local = self.history.get(self.index(tick)?)?;
        Some(SyncDigestRecord {
            tick,
            predicted: local.predicted,
            confirmed: (tick <= self.confirmed_through).then_some(local.local),
            authoritative: self.remote_digests.get(&tick).copied(),
        })
    }

    /// Advances once. If the earliest unconfirmed tick would be evicted, the session waits for
    /// its input and returns `RollbackWindowExceeded` without advancing the world.
    pub fn advance(&mut self) -> Result<AppFrameOutcome, NetError> {
        self.check_ready()?;
        let tick = next_tick(self.current_tick())?;
        let to_evict = NetTick(
            tick.0
                .saturating_sub(u64::from(self.config.max_rollback_ticks)),
        );
        if to_evict > self.confirmed_through {
            return Err(NetError::RollbackWindowExceeded {
                tick: next_tick(self.confirmed_through)?,
                oldest: next_tick(to_evict)?,
            });
        }
        let mut queue = self.inputs.clone();
        let (entry, outcome) = self.simulate(&mut queue, tick, self.confirmed_through)?;
        self.inputs = queue;
        self.history.push_back(entry);
        let oldest = self.inputs.oldest_tick();
        while self
            .history
            .front()
            .is_some_and(|entry| entry.tick < oldest)
        {
            self.history.pop_front();
        }
        self.remote_digests.retain(|&tick, _| tick >= oldest);
        self.mark_confirmed();
        self.compare_digests()?;
        Ok(outcome)
    }

    pub fn submit_input(
        &mut self,
        seat: InputSeatId,
        tick: NetTick,
        actions: RecordedActions,
    ) -> Result<Option<NetTick>, NetError> {
        self.submit_inputs([(seat, tick, actions)])
    }

    /// Validates a batch before applying any of its inputs. Returns the first tick replayed.
    pub fn submit_inputs(
        &mut self,
        inputs: impl IntoIterator<Item = (InputSeatId, NetTick, RecordedActions)>,
    ) -> Result<Option<NetTick>, NetError> {
        self.check_ready()?;
        let mut queue = self.inputs.clone();
        let mut earliest: Option<NetTick> = None;
        for (seat, tick, actions) in inputs {
            if let Some(tick) = queue.confirm(seat, tick, actions)? {
                earliest = Some(earliest.map_or(tick, |earliest| earliest.min(tick)));
            }
        }
        if let Some(tick) = earliest {
            let index = self.index(tick).ok_or(NetError::RollbackWindowExceeded {
                tick,
                oldest: self.inputs.oldest_tick(),
            })?;
            self.replay(&mut queue, index, tick)?;
        }
        self.inputs = queue;
        self.mark_confirmed();
        self.compare_digests()?;
        Ok(earliest)
    }

    /// Assigns the next capture's input to the simulation tick after the configured delay.
    pub fn submit_local_input(
        &mut self,
        seat: InputSeatId,
        actions: RecordedActions,
    ) -> Result<NetTick, NetError> {
        let target = self.local_input_tick()?;
        self.submit_input(seat, target, actions)?;
        Ok(target)
    }

    /// Captures the host's live inputs once, assigns participating local seats to their delayed
    /// tick, and returns those snapshots for sending to peers.
    pub fn capture_local_inputs(
        &mut self,
        seats: &[InputSeatId],
    ) -> Result<(NetTick, BTreeMap<InputSeatId, RecordedActions>), NetError> {
        self.check_ready()?;
        let tick = self.local_input_tick()?;
        let mut local = BTreeSet::new();
        for &seat in seats {
            if seat.get() >= self.config.seat_count {
                return Err(NetError::InvalidSeat(seat));
            }
            if !local.insert(seat)
                || matches!(
                    self.inputs.input(seat, tick),
                    Some(RollbackInput::Confirmed(_))
                )
            {
                return Err(NetError::ConflictingInput { seat, tick });
            }
        }
        if local.is_empty() {
            return Ok((tick, BTreeMap::new()));
        }
        let mut captured = self
            .runner
            .capture_live_input(self.config.fixed_dt)?
            .split_by_seat();
        let inputs: BTreeMap<_, _> = local
            .into_iter()
            .map(|seat| (seat, captured.remove(&seat).unwrap_or_default()))
            .collect();
        self.submit_inputs(
            inputs
                .iter()
                .map(|(&seat, actions)| (seat, tick, actions.clone())),
        )?;
        Ok((tick, inputs))
    }

    /// Accepts a peer's confirmed digest. Comparisons advance in tick order through the
    /// retained, locally confirmed range. Send one digest per tick for first-divergence checks.
    pub fn receive_authoritative_digest(
        &mut self,
        tick: NetTick,
        digest: [u8; 32],
    ) -> Result<(), NetError> {
        self.check_ready()?;
        self.inputs.check_tick(tick)?;
        if self
            .remote_digests
            .get(&tick)
            .is_some_and(|previous| previous != &digest)
        {
            return Err(NetError::Malformed("conflicting authoritative digest"));
        }
        self.remote_digests.insert(tick, digest);
        self.compare_digests()
    }

    fn simulate(
        &mut self,
        queue: &mut RollbackInputQueue,
        tick: NetTick,
        confirmed_through: NetTick,
    ) -> Result<(SimulatedTick, AppFrameOutcome), NetError> {
        let input = queue.resolve_tick(tick)?;
        let before = self.runner.capture_checkpoint()?;
        let result = self
            .runner
            .step(self.config.fixed_dt, input)
            .and_then(|outcome| Ok((self.runner.canonical_digest()?, outcome)));
        let (local, outcome) = match result {
            Ok(result) => result,
            Err(error) => {
                self.runner.restore_checkpoint(&before)?;
                return Err(error);
            }
        };
        let predicted = (tick.0 != confirmed_through.0.saturating_add(1)
            || !queue.is_confirmed(tick))
        .then_some(local);
        Ok((
            SimulatedTick {
                tick,
                before,
                local,
                predicted,
            },
            outcome,
        ))
    }

    fn replay(
        &mut self,
        queue: &mut RollbackInputQueue,
        index: usize,
        tick: NetTick,
    ) -> Result<(), NetError> {
        let original = self.runner.capture_checkpoint()?;
        self.runner
            .restore_checkpoint(&self.history[index].before)?;
        let current = self.current_tick();
        queue.invalidate_predictions_from(tick);
        let replayed = (|| {
            let mut entries = Vec::new();
            let mut confirmed = self.confirmed_through;
            for at in tick.0..=current.0 {
                let at = NetTick(at);
                let (mut entry, _) = self.simulate(queue, at, confirmed)?;
                entry.predicted = self.history[index + entries.len()].predicted;
                entries.push(entry);
                if at.0 == confirmed.0.saturating_add(1) && queue.is_confirmed(at) {
                    confirmed = at;
                }
            }
            Ok::<_, NetError>(entries)
        })();
        match replayed {
            Ok(entries) => {
                self.history.truncate(index);
                self.history.extend(entries);
                Ok(())
            }
            Err(error) => {
                self.runner.restore_checkpoint(&original)?;
                Err(error)
            }
        }
    }

    fn mark_confirmed(&mut self) {
        while self.confirmed_through < self.current_tick() {
            let tick = NetTick(self.confirmed_through.0 + 1);
            if !self.inputs.is_confirmed(tick) {
                break;
            }
            self.confirmed_through = tick;
        }
    }

    fn compare_digests(&mut self) -> Result<(), NetError> {
        let mut next = self
            .verified_through
            .0
            .saturating_add(1)
            .max(self.inputs.oldest_tick().0);
        while let Some(record) = self.digest_record(NetTick(next)) {
            let (Some(local_digest), Some(remote_digest)) =
                (record.confirmed, record.authoritative)
            else {
                break;
            };
            if local_digest != remote_digest {
                let report = DesyncReport {
                    tick: record.tick,
                    local_digest,
                    remote_digest,
                };
                self.desync = Some(report);
                return Err(report.into());
            }
            self.verified_through = record.tick;
            let Some(following) = next.checked_add(1) else {
                break;
            };
            next = following;
        }
        Ok(())
    }

    fn local_input_tick(&self) -> Result<NetTick, NetError> {
        let tick = next_tick(self.current_tick())?;
        tick.0
            .checked_add(u64::from(self.config.input_delay_ticks))
            .map(NetTick)
            .ok_or(NetError::InvalidConfig("delayed input tick overflow"))
    }

    fn index(&self, tick: NetTick) -> Option<usize> {
        usize::try_from(tick.0.checked_sub(self.history.front()?.tick.0)?).ok()
    }

    fn check_ready(&self) -> Result<(), NetError> {
        if let Some(report) = self.desync {
            return Err(report.into());
        }
        if self.runner.tick()? != self.current_tick() {
            return Err(NetError::InvalidConfig(
                "the app's fixed timeline advanced outside the rollback session",
            ));
        }
        Ok(())
    }
}
