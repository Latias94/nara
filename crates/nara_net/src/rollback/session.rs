use std::{
    any::type_name,
    collections::{BTreeMap, BTreeSet, VecDeque},
    num::NonZeroU32,
};

use nara_app::{AppFrameOutcome, FixedEventLog};
use nara_ecs::{Message, Messages, World};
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
    outcome: AppFrameOutcome,
    replay_buffer_clear: bool,
}

type HostFixedMessage = Box<dyn Fn(&mut World) -> Result<(), NetError> + Send + Sync>;

/// Owns a fixed simulation timeline. Incoming input is confirmed by seat and tick. Batch
/// confirmations from the same receive pass to restore once, at the earliest misprediction.
pub struct RollbackSession {
    config: RollbackConfig,
    runner: RollbackWorldRunner,
    inputs: RollbackInputQueue,
    host_messages: BTreeMap<NetTick, Vec<HostFixedMessage>>,
    local_capture: Option<(NetTick, BTreeMap<InputSeatId, RecordedActions>)>,
    history: VecDeque<SimulatedTick>,
    confirmed_through: NetTick,
    confirmed_exits: VecDeque<(NetTick, AppFrameOutcome)>,
    remote_digests: BTreeMap<NetTick, [u8; 32]>,
    verified_through: NetTick,
    digest_interval: NonZeroU32,
    desync: Option<DesyncReport>,
}

impl RollbackSession {
    pub fn new(config: RollbackConfig, runner: RollbackWorldRunner) -> Result<Self, NetError> {
        let tick = runner.tick()?;
        Ok(Self {
            config,
            runner,
            inputs: RollbackInputQueue::new(config, tick)?,
            host_messages: BTreeMap::new(),
            local_capture: None,
            history: VecDeque::new(),
            confirmed_through: tick,
            confirmed_exits: VecDeque::new(),
            remote_digests: BTreeMap::new(),
            verified_through: tick,
            digest_interval: NonZeroU32::MIN,
            desync: None,
        })
    }

    pub const fn config(&self) -> RollbackConfig {
        self.config
    }

    pub const fn app(&self) -> &nara_app::App {
        self.runner.app()
    }

    /// Access the app for input collection, presentation, and other host work at a fixed
    /// boundary. Host writes to Bevy's fixed message buffers are unsupported because a rewind
    /// restores those buffers from the simulation checkpoint. Use [`Self::queue_fixed_message`]
    /// to record messages from the host on the session timeline.
    pub fn app_mut(&mut self) -> &mut nara_app::App {
        self.runner.app_mut()
    }

    /// Queues a host message for the next simulation tick, in the order it was queued. Install
    /// the message with [`nara_app::App::add_rollback_message`] and read it by tick through
    /// [`FixedEventLog`]. Supply equivalent messages at the same ticks on all peers.
    pub fn queue_fixed_message<M: Message + Clone>(
        &mut self,
        message: M,
    ) -> Result<NetTick, NetError> {
        self.check_ready()?;
        let tick = next_tick(self.current_tick())?;
        let world = self.app().world();
        let unregistered = || NetError::UnregisteredHostFixedMessage {
            message: type_name::<M>(),
        };
        if !world.contains_resource::<FixedEventLog<M>>()
            || !world.contains_resource::<Messages<M>>()
        {
            return Err(unregistered());
        }
        self.host_messages
            .entry(tick)
            .or_default()
            .push(Box::new(move |world| {
                world
                    .get_resource_mut::<Messages<M>>()
                    .ok_or_else(unregistered)?
                    .write(message.clone());
                Ok(())
            }));
        Ok(tick)
    }

    pub(super) fn oldest_input_tick(&self) -> NetTick {
        self.inputs.oldest_tick()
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

    /// Delivers a confirmed exit and its original tick outcome once. Check after submitting
    /// input, which can confirm an exit on an earlier tick or produce one during replay.
    pub fn take_confirmed_exit(&mut self) -> Option<(NetTick, AppFrameOutcome)> {
        self.confirmed_exits.pop_front()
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
    /// An exit from this tick can be returned immediately when confirmed. Exits confirmed by
    /// late input are delivered in tick order through [`Self::take_confirmed_exit`].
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
        let entry = self.simulate(tick, self.confirmed_through, None)?;
        let mut outcome = entry.outcome;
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
        self.host_messages.retain(|&tick, _| tick >= oldest);
        self.mark_confirmed();
        self.compare_digests()?;
        outcome.exit = self
            .confirmed_exits
            .front()
            .filter(|(at, _)| *at == tick)
            .and_then(|(_, confirmed)| confirmed.exit);
        if outcome.exit.is_some() {
            self.confirmed_exits.pop_front();
        }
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
        let journal = self.inputs.with_confirmed(inputs)?;
        let earliest = journal.earliest;
        if let Some(tick) = earliest {
            let result = self
                .index(tick)
                .ok_or(NetError::RollbackWindowExceeded {
                    tick,
                    oldest: self.inputs.oldest_tick(),
                })
                .and_then(|index| self.replay(index, tick));
            if let Err(error) = result {
                journal.undo(&mut self.inputs);
                return Err(error);
            }
        }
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

    /// Captures the host's live inputs once per tick. Subsequent calls for additional local
    /// seats share that capture, including accumulated edges, motion, and buffer discards.
    /// The returned snapshots can be sent to peers for the assigned delayed tick.
    pub fn capture_local_inputs(
        &mut self,
        seats: &[InputSeatId],
    ) -> Result<(NetTick, BTreeMap<InputSeatId, RecordedActions>), NetError> {
        let (tick, inputs) = self.prepare_local_inputs(seats)?;
        self.submit_inputs(
            inputs
                .iter()
                .map(|(&seat, actions)| (seat, tick, actions.clone())),
        )?;
        Ok((tick, inputs))
    }

    pub(super) fn prepare_local_inputs(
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
        if self
            .local_capture
            .as_ref()
            .is_none_or(|(at, _)| *at != tick)
        {
            self.local_capture = Some((
                tick,
                self.runner
                    .capture_live_input(self.config.fixed_dt)?
                    .split_by_seat(),
            ));
        }
        let (_, captured) = self.local_capture.as_ref().expect("captured this tick");
        let inputs: BTreeMap<_, _> = local
            .into_iter()
            .map(|seat| (seat, captured.get(&seat).cloned().unwrap_or_default()))
            .collect();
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
        tick: NetTick,
        confirmed_through: NetTick,
        replay_buffer_clear: Option<bool>,
    ) -> Result<SimulatedTick, NetError> {
        let (input, values) = self.inputs.prepare_tick(tick)?;
        let before = self.runner.capture_checkpoint()?;
        let cleared =
            replay_buffer_clear.unwrap_or_else(|| self.runner.replay_buffer_clear_pending());
        let result = (|| {
            // The checkpoint precedes host injection, so rewinding to it can publish the
            // same input once even when the app retains pending simulation messages.
            if let Some(messages) = self.host_messages.get(&tick) {
                let world = self.runner.app_mut().world_mut()?;
                for write in messages {
                    write(world)?;
                }
            }
            let outcome = self.runner.step_with_replay_buffer_clear(
                self.config.fixed_dt,
                input,
                Some(cleared),
            )?;
            Ok((self.runner.canonical_digest()?, outcome))
        })();
        let (local, outcome) = match result {
            Ok(result) => result,
            Err(error) => {
                self.runner.restore_checkpoint(&before)?;
                return Err(error);
            }
        };
        if replay_buffer_clear.is_none() && cleared {
            self.runner.commit_buffer_clear()?;
        }
        self.inputs.commit_tick(tick, values);
        let predicted = (tick.0 != confirmed_through.0.saturating_add(1)
            || !self.inputs.is_confirmed(tick))
        .then_some(local);
        Ok(SimulatedTick {
            tick,
            before,
            local,
            predicted,
            outcome,
            replay_buffer_clear: cleared,
        })
    }

    fn replay(&mut self, index: usize, tick: NetTick) -> Result<(), NetError> {
        let original = self.runner.capture_checkpoint()?;
        let current = self.current_tick();
        let replayed = (|| {
            self.runner
                .restore_checkpoint(&self.history[index].before)?;
            let mut entries = Vec::new();
            let mut confirmed = self.confirmed_through;
            for at in tick.0..=current.0 {
                let at = NetTick(at);
                let previous = &self.history[index + entries.len()];
                let predicted = previous.predicted;
                let cleared = previous.replay_buffer_clear;
                let mut entry = self.simulate(at, confirmed, Some(cleared))?;
                entry.predicted = predicted;
                entries.push(entry);
                if at.0 == confirmed.0.saturating_add(1) && self.inputs.is_confirmed(at) {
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
            if let Some(outcome) = self.index(tick).map(|index| self.history[index].outcome)
                && outcome.exit.is_some()
            {
                self.confirmed_exits.push_back((tick, outcome));
            }
        }
    }

    pub(super) fn set_digest_interval(&mut self, interval: NonZeroU32) {
        self.digest_interval = interval;
        self.verified_through = self.current_tick();
        self.remote_digests.clear();
    }
    pub(super) fn digest_interval(&self) -> NonZeroU32 {
        self.digest_interval
    }
    pub fn verified_through(&self) -> NetTick {
        self.verified_through
    }

    fn compare_digests(&mut self) -> Result<(), NetError> {
        let mut next = self
            .verified_through
            .0
            .saturating_add(self.digest_interval.get().into())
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
            let Some(following) = next.checked_add(self.digest_interval.get().into()) else {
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
