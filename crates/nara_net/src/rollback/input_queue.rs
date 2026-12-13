use std::collections::BTreeMap;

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

    /// Inserts one seat's authoritative input. Repeated confirmations are idempotent.
    pub fn confirm(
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

    /// Resolves one tick, using the last earlier input for each unavailable seat. Resolving
    /// the next tick extends the history by one. Resolving a retained tick supports replay.
    pub fn resolve_tick(&mut self, tick: NetTick) -> Result<RecordedActions, NetError> {
        self.check_tick(tick)?;
        if tick.0 > self.latest.0.saturating_add(1) {
            return Err(NetError::InvalidConfig(
                "resolve rollback ticks in simulation order",
            ));
        }
        let values: Vec<_> = self
            .seats
            .iter()
            .enumerate()
            .map(|(index, seat)| {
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
            .collect();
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
                seat.preceding = match seat.ticks.pop_first().expect("old input").1 {
                    RollbackInput::Confirmed(value) | RollbackInput::Predicted(value) => value,
                };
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
