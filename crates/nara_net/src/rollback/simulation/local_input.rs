use super::{NaraSimulation, NetError, NetworkInput, QuantizedInputFrame};
use nara_input::{InputSeatId, RecordedActions};
use reelback_core::{BeforeFrame, RollbackBackend};
use std::collections::BTreeMap;
pub(super) struct Sample<I> {
    frame: BeforeFrame,
    live: Option<RecordedActions>,
    reset: Option<u64>,
    frozen: BTreeMap<(BeforeFrame, Vec<InputSeatId>), I>,
}

impl NaraSimulation<QuantizedInputFrame> {
    /// Freeze the first live sample for this boundary, including all seats, across retries.
    pub fn sample_local(
        &mut self,
        delay: u8,
        seats: &[InputSeatId],
    ) -> Result<QuantizedInputFrame, NetError> {
        let frame = self.tick()?;
        if self.sample.as_ref().is_none_or(|s| s.frame != frame) {
            self.sample = Some(Sample {
                frame,
                frozen: Default::default(),
                live: Some(self.runner.capture_live_input(self.dt)?),
                reset: self.runner.reset_sequence(),
            });
        }
        let sample = self.sample.as_mut().expect("captured");
        let mut seats = seats.to_vec();
        seats.sort_unstable();
        seats.dedup();
        let key = (
            frame
                .checked_add(delay.into())
                .ok_or(NetError::TimelineOverflow("local delay"))?,
            seats,
        );
        if let Some(input) = sample.frozen.get(&key) {
            return Ok(input.clone());
        }
        if sample.live.is_none() {
            sample.live = Some(self.runner.capture_live_input(self.dt)?);
        }
        let live = sample.live.as_ref().expect("captured live input");
        let actions =
            RecordedActions::merge_seats(key.1.iter().map(|&seat| (seat, live.for_seat(seat))))?;
        self.freeze_local(key, actions)
    }
    /// Freeze explicit actions at zero delay, using the primary seat for an empty frame.
    pub fn local_frame(
        &mut self,
        actions: RecordedActions,
    ) -> Result<QuantizedInputFrame, NetError> {
        let frame = self.tick()?;
        let mut seats = actions.seats().collect::<Vec<_>>();
        seats.sort_unstable();
        seats.dedup();
        if seats.is_empty() {
            seats.push(InputSeatId::PRIMARY);
        }
        if self.sample.as_ref().is_none_or(|s| s.frame != frame) {
            self.sample = Some(Sample {
                frame,
                live: None,
                reset: self.runner.reset_sequence(),
                frozen: Default::default(),
            });
        }
        self.freeze_local((frame, seats), actions)
    }
    fn freeze_local(
        &mut self,
        key: (BeforeFrame, Vec<InputSeatId>),
        actions: RecordedActions,
    ) -> Result<QuantizedInputFrame, NetError> {
        let sample = self.sample.as_mut().expect("captured");
        if let Some(input) = sample.frozen.get(&key) {
            return Ok(input.clone());
        }
        if sample.frozen.len() >= nara_input::MAX_SEAT_ACTION_MAPS {
            return Err(NetError::InvalidConfig("too many local seat bundles"));
        }
        let clear = sample.reset.is_some()
            && sample.reset == self.runner.reset_sequence()
            && !key.1.is_empty();
        let actions = if clear {
            actions.with_buffer_discards(key.1.iter().copied())?
        } else {
            actions
        };
        // The first eligible uncommitted bundle owns this boundary's queue prefix,
        // independent of commit order. Once that owning bundle commits and drains its
        // prefix, subsequent bundles on the same frame may claim newly queued messages.
        let messages_claimed = sample
            .frozen
            .values()
            .any(|bundle| !bundle.host_messages().is_empty());
        let messages = if !messages_claimed && !key.1.is_empty() {
            self.pending.clone()
        } else {
            Vec::new()
        };
        let mut input = QuantizedInputFrame::from_recorded_actions(&actions, clear, messages)?;
        if !input.host_messages.is_empty() {
            // Each freeze identifies one queue prefix even if the same bytes are queued
            // again at the same frame, target and seat after confirmation.
            input.receipt = Some(crate::input::LocalMessageReceipt(std::sync::Arc::new(())));
        }
        sample.frozen.insert(key, input.clone());
        Ok(input)
    }
}
impl<I: NetworkInput> NaraSimulation<I> {
    /// Call only once the containing forward transaction has succeeded. For hosts
    /// with multiple frozen bundles use commit_local_at to disambiguate the target.
    pub fn commit_local(&mut self, input: &I) -> Result<(), NetError> {
        self.finish_local(input, None)
    }
    pub fn commit_local_at(
        &mut self,
        input: &I,
        seat: InputSeatId,
        target: BeforeFrame,
    ) -> Result<(), NetError> {
        self.finish_local(input, Some((seat, target)))
    }
    fn finish_local(
        &mut self,
        input: &I,
        key: Option<(InputSeatId, BeforeFrame)>,
    ) -> Result<(), NetError> {
        let reset = input.replay_buffer_clear().unwrap_or(false);
        let messages = input.host_messages();
        let requires_receipt = reset || !messages.is_empty();
        let mut matches = self
            .sample
            .iter()
            .flat_map(|sample| sample.frozen.iter())
            .filter(|((at, seats), value)| {
                key.is_none_or(|(seat, target)| *at == target && seats.contains(&seat))
                    && input.same_local_sample(value)
            });
        let Some((frozen_key, _)) = matches.next() else {
            // Hosts may submit ordinary, already-quantized input without sampling locally.
            return if requires_receipt {
                Err(NetError::InvalidConfig("local submission mismatch"))
            } else {
                Ok(())
            };
        };
        if requires_receipt && matches.next().is_some() {
            return Err(NetError::InvalidConfig("ambiguous local submission"));
        }
        let frozen_key = frozen_key.clone();
        let frame = self.tick()?;
        let sample = self.sample.as_mut().expect("matched frozen input");
        if requires_receipt {
            // Queue and reset receipts are valid at submission or just after the step.
            // Ordinary inputs can be confirmed later, after their delay window.
            if !(frame == sample.frame || Some(frame) == sample.frame.checked_add(1))
                || !self.pending.starts_with(messages)
            {
                return Err(NetError::InvalidConfig("local submission mismatch"));
            }
            if reset {
                let sequence = sample
                    .reset
                    .ok_or(NetError::InvalidConfig("missing reset sequence"))?;
                self.runner.acknowledge_reset(sequence)?;
            }
            self.pending.drain(..messages.len());
        }
        sample.frozen.remove(&frozen_key);
        if sample.frozen.is_empty() {
            self.sample = None;
        }
        Ok(())
    }
}
