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

// Only replaced slots and invalidated predictions move into the journal. Confirmed
// history stays in place even when a correction requires replaying the entire window.
#[derive(Default)]
pub(super) struct Confirmation {
    slots: Vec<(usize, NetTick, Option<RollbackInput>)>,
    pub(super) earliest: Option<NetTick>,
}

impl Confirmation {
    pub(super) fn undo(self, queue: &mut RollbackInputQueue) {
        if let Some(tick) = self.earliest {
            queue.invalidate_predictions_from(tick);
        }
        for (index, tick, old) in self.slots.into_iter().rev() {
            let history = &mut queue.seats[index].ticks;
            if let Some(old) = old {
                history.insert(tick, old);
            } else {
                history.remove(&tick);
            }
        }
    }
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
        Ok(self.with_confirmed([(seat, tick, actions)])?.earliest)
    }

    pub(super) fn with_confirmed(
        &mut self,
        inputs: impl IntoIterator<Item = (InputSeatId, NetTick, RecordedActions)>,
    ) -> Result<Confirmation, NetError> {
        let mut journal = Confirmation::default();
        let mut first_affected: Option<NetTick> = None;
        let mut earliest: Option<NetTick> = None;
        for (seat, tick, actions) in inputs {
            first_affected = Some(first_affected.map_or(tick, |first| first.min(tick)));
            match self.stage_confirmation(seat, tick, actions, &mut journal) {
                Ok(true) => earliest = Some(earliest.map_or(tick, |first| first.min(tick))),
                Ok(false) => {}
                Err(error) => {
                    journal.undo(self);
                    return Err(error);
                }
            }
        }
        journal.earliest = earliest;
        if let Some(tick) = earliest {
            for (index, seat) in self.seats.iter_mut().enumerate() {
                let removed = seat.ticks.extract_if(tick.., |_, input| {
                    matches!(input, RollbackInput::Predicted(_))
                });
                journal
                    .slots
                    .extend(removed.map(|(at, input)| (index, at, Some(input))));
            }
        }
        if !journal.slots.is_empty()
            && let Some(first) = first_affected
            && let Err(error) = self.validate_from(first)
        {
            journal.undo(self);
            return Err(error);
        }
        Ok(journal)
    }

    fn stage_confirmation(
        &mut self,
        seat: InputSeatId,
        tick: NetTick,
        actions: RecordedActions,
        journal: &mut Confirmation,
    ) -> Result<bool, NetError> {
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
            Some(RollbackInput::Confirmed(previous)) if previous == &actions => return Ok(false),
            Some(RollbackInput::Confirmed(_)) => {
                return Err(NetError::ConflictingInput { seat, tick });
            }
            Some(RollbackInput::Predicted(previous)) => previous != &actions,
            None => false,
        };
        let old = history
            .ticks
            .insert(tick, RollbackInput::Confirmed(actions));
        journal.slots.push((seat.get() as usize, tick, old));
        Ok(differs)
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
        let (input, values) = self.prepare_tick(tick)?;
        self.commit_tick(tick, values);
        Ok(input)
    }

    pub(super) fn prepare_tick(
        &self,
        tick: NetTick,
    ) -> Result<(RecordedActions, Vec<RollbackInput>), NetError> {
        self.check_tick(tick)?;
        if tick.0 > self.latest.0.saturating_add(1) {
            return Err(NetError::InvalidConfig(
                "resolve rollback ticks in simulation order",
            ));
        }
        let mut values = Vec::with_capacity(self.seats.len());
        let merged =
            RecordedActions::merge_seats(self.resolved_inputs(tick).map(|(seat, input)| {
                let actions = input.actions().clone();
                values.push(input);
                (seat, actions)
            }))?;
        Ok((merged, values))
    }

    pub(super) fn commit_tick(&mut self, tick: NetTick, values: Vec<RollbackInput>) {
        for (seat, value) in self.seats.iter_mut().zip(values) {
            seat.ticks.entry(tick).or_insert(value);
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
