use std::collections::{BTreeMap, BTreeSet};

use nara_input::{InputSeatId, RecordedActions, predict_next_tick_input};

use crate::{NetError, NetTick};

use super::RollbackConfig;

#[derive(Clone, Debug, PartialEq)]
pub enum RollbackInput {
    Predicted(RecordedActions),
    Confirmed(RecordedActions),
}

impl RollbackInput {
    pub const fn actions(&self) -> &RecordedActions {
        match self {
            Self::Predicted(actions) | Self::Confirmed(actions) => actions,
        }
    }

    fn into_actions(self) -> RecordedActions {
        match self {
            Self::Predicted(actions) | Self::Confirmed(actions) => actions,
        }
    }
}

#[derive(Clone, Default)]
struct SeatHistory {
    ticks: BTreeMap<NetTick, RollbackInput>,
    // The most recent evicted input supplies continuous values when prediction starts at
    // the first tick still in the ring.
    preceding: RecordedActions,
}

/// Bounded, per-seat tick history. Confirmation may arrive out of order. Only confirmation
/// of an input that was already simulated can report a misprediction.
#[derive(Clone)]
pub struct RollbackInputQueue {
    config: RollbackConfig,
    seats: Vec<SeatHistory>,
    neutral_through: NetTick,
    first: NetTick,
    latest: NetTick,
}

impl RollbackInputQueue {
    pub fn new(config: RollbackConfig, initial_tick: NetTick) -> Result<Self, NetError> {
        config.validate()?;
        Ok(Self {
            config,
            seats: vec![SeatHistory::default(); config.seat_count as usize],
            neutral_through: NetTick(
                initial_tick
                    .0
                    .saturating_add(u64::from(config.input_delay_ticks)),
            ),
            first: next_tick(initial_tick)?,
            latest: initial_tick,
        })
    }

    pub fn input(&self, seat: InputSeatId, tick: NetTick) -> Option<&RollbackInput> {
        self.seats.get(seat.get() as usize)?.ticks.get(&tick)
    }

    pub fn oldest_tick(&self) -> NetTick {
        self.first.max(NetTick(
            self.latest
                .0
                .saturating_sub(u64::from(self.config.max_rollback_ticks) - 1),
        ))
    }

    pub const fn latest_tick(&self) -> NetTick {
        self.latest
    }

    pub fn is_confirmed(&self, tick: NetTick) -> bool {
        tick >= self.oldest_tick()
            && (tick <= self.neutral_through
                || self
                    .seats
                    .iter()
                    .all(|seat| matches!(seat.ticks.get(&tick), Some(RollbackInput::Confirmed(_)))))
    }

    /// Inserts one seat's authoritative input. Repeated confirmations are idempotent. A
    /// correction expires subsequent predictions. A failed confirmation leaves the queue intact.
    pub fn confirm(
        &mut self,
        seat: InputSeatId,
        tick: NetTick,
        actions: RecordedActions,
    ) -> Result<Option<NetTick>, NetError> {
        let (queue, earliest) = self.with_confirmed([(seat, tick, actions)])?;
        *self = queue;
        Ok(earliest)
    }

    pub(super) fn with_confirmed(
        &self,
        inputs: impl IntoIterator<Item = (InputSeatId, NetTick, RecordedActions)>,
    ) -> Result<(Self, Option<NetTick>), NetError> {
        let mut queue = self.clone();
        let mut first_affected: Option<NetTick> = None;
        let mut earliest: Option<NetTick> = None;
        for (seat, tick, actions) in inputs {
            first_affected = Some(first_affected.map_or(tick, |first| first.min(tick)));
            if let Some(tick) = queue.stage_confirmation(seat, tick, actions)? {
                earliest = Some(earliest.map_or(tick, |first| first.min(tick)));
            }
        }
        if let Some(tick) = earliest {
            queue.invalidate_predictions_from(tick);
        }
        if let Some(first) = first_affected {
            queue.validate_from(first)?;
        }
        Ok((queue, earliest))
    }

    fn stage_confirmation(
        &mut self,
        seat: InputSeatId,
        tick: NetTick,
        actions: RecordedActions,
    ) -> Result<Option<NetTick>, NetError> {
        self.check_tick(tick)?;
        let actions = RecordedActions::merge_seats([(seat, actions)])?;
        let history = self
            .seats
            .get_mut(seat.get() as usize)
            .ok_or(NetError::InvalidSeat(seat))?;
        if tick <= self.neutral_through && actions != RecordedActions::default() {
            return Err(NetError::ConflictingInput { seat, tick });
        }
        let differs = match history.ticks.get(&tick) {
            Some(RollbackInput::Confirmed(previous)) if previous == &actions => return Ok(None),
            Some(RollbackInput::Confirmed(_)) => {
                return Err(NetError::ConflictingInput { seat, tick });
            }
            Some(RollbackInput::Predicted(previous)) => previous != &actions,
            None => false,
        };
        history
            .ticks
            .insert(tick, RollbackInput::Confirmed(actions));
        Ok(differs.then_some(tick))
    }

    fn validate_from(&self, first: NetTick) -> Result<(), NetError> {
        let ticks: BTreeSet<_> = self
            .seats
            .iter()
            .flat_map(|seat| seat.ticks.range(first..).map(|(&tick, _)| tick))
            .collect();
        // Between occupied ticks, only continuous values and progress propagate. Their merged
        // counts were checked at the start of the gap, so the validation can skip empty ticks.
        for tick in ticks {
            RecordedActions::merge_seats(
                self.resolved_inputs(tick)
                    .map(|(seat, input)| (seat, input.into_actions())),
            )?;
        }
        Ok(())
    }

    fn resolved_inputs(
        &self,
        tick: NetTick,
    ) -> impl Iterator<Item = (InputSeatId, RollbackInput)> + '_ {
        self.seats.iter().enumerate().map(move |(index, seat)| {
            let input = seat.ticks.get(&tick).cloned().unwrap_or_else(|| {
                if tick <= self.neutral_through {
                    RollbackInput::Confirmed(RecordedActions::default())
                } else {
                    let previous = seat
                        .ticks
                        .range(..tick)
                        .next_back()
                        .map_or(&seat.preceding, |(_, input)| input.actions());
                    RollbackInput::Predicted(predict_next_tick_input(previous))
                }
            });
            (InputSeatId::new(index as u32), input)
        })
    }

    /// Resolves one tick, using the last earlier input for each unavailable seat. Resolving
    /// the next tick extends the history by one. Resolving a retained tick supports replay.
    pub fn resolve_tick(&mut self, tick: NetTick) -> Result<RecordedActions, NetError> {
        self.check_tick(tick)?;
        if tick.0 > self.latest.0.saturating_add(1) {
            return Err(NetError::InvalidConfig(
                "resolve rollback ticks in simulation order",
            ));
        }
        let values: Vec<_> = self.resolved_inputs(tick).collect();
        let merged = RecordedActions::merge_seats(
            values
                .iter()
                .map(|(seat, input)| (*seat, input.actions().clone())),
        )?;
        for (seat, value) in values {
            self.seats[seat.get() as usize].ticks.insert(tick, value);
        }
        self.latest = self.latest.max(tick);
        let oldest = self.oldest_tick();
        for seat in &mut self.seats {
            while seat
                .ticks
                .first_key_value()
                .is_some_and(|(&tick, _)| tick < oldest)
            {
                seat.preceding = seat.ticks.pop_first().expect("old input").1.into_actions();
            }
        }
        Ok(merged)
    }

    /// Discards speculative inputs at and after `tick`; authoritative inputs are retained.
    pub fn invalidate_predictions_from(&mut self, tick: NetTick) {
        for seat in &mut self.seats {
            seat.ticks
                .retain(|at, value| *at < tick || matches!(value, RollbackInput::Confirmed(_)));
        }
    }

    pub(super) fn check_tick(&self, tick: NetTick) -> Result<(), NetError> {
        let oldest = self.oldest_tick();
        if tick < oldest {
            return Err(NetError::RollbackWindowExceeded { tick, oldest });
        }
        let newest = NetTick(self.latest.0.saturating_add(
            u64::from(self.config.max_rollback_ticks) + u64::from(self.config.input_delay_ticks),
        ));
        if tick > newest {
            return Err(NetError::FutureInput { tick, newest });
        }
        Ok(())
    }
}

pub(super) fn next_tick(tick: NetTick) -> Result<NetTick, NetError> {
    tick.0
        .checked_add(1)
        .map(NetTick)
        .ok_or(NetError::InvalidConfig("rollback tick overflow"))
}
