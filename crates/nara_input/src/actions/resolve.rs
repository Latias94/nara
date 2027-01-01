mod controls;
mod motion;
mod virtual_controls;

use super::*;
use crate::{
    ActionBuffer, ButtonTransitionPhase, InputFrame,
    calibration::pipeline::{CalibratedEdge, CalibratedInput, CalibratedSample},
};
use nara_app::{
    FixedTime, FrameExecutionStart, RealTime, RuntimeFrameStatus, RuntimeTimeSettings, SimClock,
    VirtualTime,
};
use nara_ecs::{Res, ResMut, SystemParam};

#[derive(SystemParam)]
pub(crate) struct ActionTime<'w> {
    real: Res<'w, RealTime>,
    virtual_time: Res<'w, VirtualTime>,
    fixed: Res<'w, FixedTime>,
    status: Res<'w, RuntimeFrameStatus>,
    settings: Res<'w, RuntimeTimeSettings>,
    start: Option<Res<'w, FrameExecutionStart>>,
}

impl ActionTime<'_> {
    fn clocks(&self, paused_real_time: &mut Duration) -> TriggerTimes {
        // A paused host frame resolves input during cleanup, when this frame's status is known.
        // Zero time scale still runs PreUpdate. Exact steps can advance even at zero time scale.
        let paused = (self.status.frame == self.real.frame && self.status.simulation_paused)
            || (self
                .start
                .as_ref()
                .is_some_and(|start| start.frame() == self.real.frame)
                && self.settings.time_scale() == 0.0
                && self.virtual_time.delta.is_zero());
        if paused {
            *paused_real_time = paused_real_time.saturating_add(self.real.delta);
        }
        TriggerTimes {
            frame: self.real.frame,
            real: self.real.elapsed,
            unpaused_real: self.real.elapsed.saturating_sub(*paused_real_time),
            virtual_time: self.virtual_time.elapsed,
            fixed: self.fixed.elapsed(),
            paused,
        }
    }
}

struct TriggerTimes {
    frame: u64,
    real: Duration,
    unpaused_real: Duration,
    virtual_time: Duration,
    fixed: Duration,
    paused: bool,
}

impl TriggerTimes {
    fn now(&self, trigger: &ActionTrigger, policy: PausePolicy) -> Duration {
        match trigger.clock() {
            Some(SimClock::Real) if policy == PausePolicy::Continue => self.real,
            Some(SimClock::Real) => self.unpaused_real,
            Some(SimClock::Virtual) => self.virtual_time,
            Some(SimClock::Fixed) => self.fixed,
            None => Duration::ZERO,
        }
    }
}

use super::evaluation::{BindingEvaluator, chord_held};
use super::routing::*;
use crate::BindingPurpose;
struct ControlSample {
    seat: InputSeatId,
    control: Control,
    sample: CalibratedSample,
    physical: bool,
    consumed: bool,
}
impl ActionState {
    /// Call after editing maps in an intent system that also reads live actions.
    /// Both live fixed capture paths perform this check independently.
    pub fn invalidate_mappings(&mut self, maps: &ActionMaps) {
        if self.restored {
            return;
        }
        let mut changed = BTreeMap::new();
        for (&seat, &old) in &self.generations {
            if maps.get(seat).map(|m| m.generation) != Some(old) {
                changed.insert(
                    seat,
                    maps.get(seat)
                        .map_or_else(|| maps.cancellation_fence(seat), |m| m.generation.0),
                );
            }
        }
        self.generations.retain(|&seat, _| maps.get(seat).is_some());
        for seat in maps.seats() {
            self.generations
                .insert(seat, maps.get(seat).unwrap().generation);
        }
        let previous = self.last_barrier;
        let mut discarded = BTreeSet::new();
        for b in maps.barriers.values().filter(|b| b.sequence > previous) {
            self.last_barrier = self.last_barrier.max(b.sequence);
            discarded.insert(b.seat);
        }
        if let Some(pending) = &mut self.edges.pending {
            pending.events.retain(|event| match event {
                PendingEvent::Pulse { key, sequence, .. }
                    if key.context.as_str() == ActionContext::GAMEPLAY_NAME =>
                {
                    let keep = *sequence > maps.cancellation_fence(key.seat);
                    if !keep {
                        discarded.insert(key.seat);
                    }
                    keep
                }
                _ => true,
            });
        }
        if changed.is_empty() && discarded.is_empty() {
            return;
        }
        let affected = |seat, context: &ActionContext| {
            changed.contains_key(&seat)
                || (discarded.contains(&seat) && context.as_str() == ActionContext::GAMEPLAY_NAME)
        };
        self.pressed_controls.retain(|&(seat, c)| {
            if changed.contains_key(&seat) || discarded.contains(&seat) {
                self.suppressed.insert((seat, c));
                false
            } else {
                true
            }
        });
        let mut frame = std::mem::take(&mut self.edges.frame);
        self.edges.by_phase.clear();
        for edge in frame.drain(..) {
            if !affected(edge.seat, &edge.context) || edge.phase == ActionPhase::Released {
                self.edges.push(edge);
            }
        }
        self.held.retain(|key, held| {
            if held.contributions.is_empty() || !affected(key.seat, &key.context) {
                return true;
            }
            for (&c, contribution) in &held.contributions {
                let ActionSource::Physical(c) = c else {
                    continue;
                };
                if let Some(y) = contribution.secondary_axis {
                    for (binding, component) in [
                        (c.binding, contribution.vector.x),
                        (y, contribution.vector.y),
                    ] {
                        if component != 0.0 {
                            self.suppressed.insert((key.seat, Control { binding, ..c }));
                        }
                    }
                } else if !c.binding.is_relative() && contribution.input.is_active() {
                    self.suppressed.insert((key.seat, c));
                }
            }
            held.contributions.clear();
            held.publish(&mut self.edges, key, None);
            false
        });
        let pending = self.edges.pending.get_or_insert_default();
        let mut seen = BTreeSet::new();
        pending.events.retain_mut(|e| match e {
            PendingEvent::Pulse { key, sequence, .. } if affected(key.seat, &key.context) => {
                let fence = changed.get(&key.seat).copied().unwrap_or_default();
                *sequence > fence && !maps.blocked(key.seat, &key.context)
            }
            PendingEvent::Look { key, .. } | PendingEvent::Relative { key, .. } => {
                !affected(key.seat, &key.context)
            }
            PendingEvent::Continuous {
                key, before, after, ..
            } if affected(key.seat, &key.context) => {
                *after = ActionTotals::default();
                seen.insert(key.clone()) && before.is_visible()
            }
            _ => true,
        });
        pending.relative_tail_open = false;
        pending.discard_buffers(discarded.into_iter().chain(changed.keys().copied()));
    }

    fn reconcile_layers(&mut self, maps: &ActionMaps) {
        if maps.context_stack().is_empty() {
            return;
        }
        let seats: BTreeSet<_> = self
            .held
            .keys()
            .map(|k| k.seat)
            .filter(|&seat| maps.layered(seat))
            .collect();
        for seat in seats {
            let mut claims = self.claims(maps, seat, None);
            // Opening a consuming layer over a down button cancels the old hold
            // without synthesizing a fresh UI press from the opening gesture.
            if let Some(map) = maps.get(seat) {
                for &(owner, source) in &self.pressed_controls {
                    if owner != seat {
                        continue;
                    }
                    for slot in ordered(maps, seat, map, source.binding, None, false) {
                        let binding = &map.bindings()[slot];
                        if binding.input == source.binding
                            && maps.consumes(seat, &binding.context)
                            && token(maps, seat, map, slot).is_some()
                            && !claims.suppresses(maps, seat, source, binding)
                            && chord_held(&self.pressed_controls, binding, seat, source)
                        {
                            claims.claim(maps, seat, source, binding, &self.pressed_controls);
                        }
                    }
                }
            }
            self.cancel_claimed(maps, seat, &claims);
        }
    }

    fn advance(&mut self, maps: &ActionMaps, times: &TriggerTimes) {
        self.invalidate_mappings(maps);
        self.reconcile_layers(maps);
        self.held.retain(|key, held| {
            let map = maps
                .get(key.seat)
                .filter(|map| held.matches_map(key, map, maps));
            let policy = map
                .and_then(|map| map.pause_policy(&key.context))
                .unwrap_or_default();
            let Some(map) = map.filter(|_| !times.paused || policy != PausePolicy::Discard) else {
                let neutral = ActionValue::neutral(held.value.kind());
                self.edges.record(key, held.value, neutral, None);
                if let Some(pending) = &mut self.edges.pending {
                    pending.record(
                        key,
                        neutral.kind(),
                        held.continuous,
                        ActionTotals::default(),
                        None,
                    );
                }
                return false;
            };
            held.contributions.retain(|source, contribution| {
                if matches!(source, ActionSource::Virtual { .. }) {
                    return true;
                }
                if let Some(binding) = map.binding_at(contribution.slot) {
                    contribution.advance(binding.trigger(), times.now(binding.trigger(), policy));
                }
                contribution.is_retained()
            });
            held.publish(&mut self.edges, key, None);
            !held.contributions.is_empty()
        });
    }

    pub(crate) fn remember_submitted_presses(
        &mut self,
        maps: &ActionMaps,
        actions: &RecordedActions,
    ) -> bool {
        for edge in actions.edges() {
            if edge.phase == ActionPhase::Started
                && edge.context.as_str() == ActionContext::GAMEPLAY_NAME
                && maps.get(edge.seat).is_none()
            {
                if self.submitted_seats.len() == MAX_FIXED_EDGES
                    && !self.submitted_seats.contains(&edge.seat)
                {
                    return false;
                }
                self.submitted_seats.insert(edge.seat);
            }
        }
        true
    }

    pub(crate) fn advance_fixed(
        &mut self,
        maps: &ActionMaps,
        buffer: Option<&ActionBuffer>,
        now: Duration,
    ) {
        if self.restored {
            return;
        }
        self.invalidate_mappings(maps);
        // Display frames can observe a barrier before the buffer is available.
        // Acknowledge its watermark only when we publish the next fixed snapshot.
        let pending = self.edges.pending.get_or_insert_default();
        let watermark = maps.cancellation_watermark();
        if watermark > self.fixed_barrier {
            let cancelled =
                |seat: &InputSeatId| maps.cancellation_fence(*seat) > self.fixed_barrier;
            pending.discard_buffers(self.submitted_seats.iter().copied().filter(cancelled));
            self.submitted_seats.retain(|seat| !cancelled(seat));
            if let Some(buffer) = buffer {
                pending.discard_buffers(buffer.pending_seats().filter(cancelled));
            }
            // A standalone consumer may also have seeded its own buffer. Include
            // retired seats after known presses so idle seat churn cannot crowd them out.
            for seat in maps.retired_seats().filter(cancelled) {
                if pending.buffer_discards.len() == MAX_SEAT_ACTION_MAPS {
                    break;
                }
                pending.buffer_discards.insert(seat);
            }
            self.fixed_barrier = watermark;
        }
        if maps.take_retirement_overflow() {
            pending.overflowed = true;
        }
        self.reconcile_layers(maps);
        self.held.retain(|key, held| {
            let Some(map) = maps.get(key.seat) else {
                return true;
            };
            if !held.matches_map(key, map, maps) {
                // Scripted snapshots have no live contributions. Keep replay independent
                // of the host's current context stack and mapping lifetime.
                if held.contributions.is_empty() {
                    return true;
                }
                held.contributions.clear();
                held.publish(&mut self.edges, key, None);
                return false;
            }
            let mut sampled = false;
            held.contributions.retain(|source, contribution| {
                if matches!(source, ActionSource::Virtual { .. }) {
                    return true;
                }
                if let Some(binding) = map.binding_at(contribution.slot)
                    && binding.trigger().clock() == Some(SimClock::Fixed)
                    && !(contribution.pulse && contribution.value.is_active())
                {
                    contribution.advance(binding.trigger(), now);
                    sampled = true;
                }
                contribution.is_retained()
            });
            if sampled {
                held.publish(&mut self.edges, key, None);
            }
            !held.contributions.is_empty()
        });
        // Multiple display frames may precede a fixed tick. A modal cancels
        // queued taps and motion, retaining only a release of a prior tick's hold.
        if maps.input_block.is_some() || !maps.context_stack().is_empty() {
            let pending = self.edges.pending.get_or_insert_default();
            let mut seen = BTreeSet::new();
            pending.events.retain_mut(|event| match event {
                PendingEvent::Pulse { key, .. }
                | PendingEvent::Look { key, .. }
                | PendingEvent::Relative { key, .. } => !maps.blocked(key.seat, &key.context),
                PendingEvent::Continuous {
                    key, before, after, ..
                } if maps.blocked(key.seat, &key.context) => {
                    *after = ActionTotals::default();
                    seen.insert(key.clone()) && before.is_visible()
                }
                _ => true,
            });
        }
    }
}

pub(crate) fn resolve_actions(
    mut frame: ResMut<InputFrame>,
    maps: Res<ActionMaps>,
    mut state: ResMut<ActionState>,
    calibrated: Res<CalibratedInput>,
    controls: Res<crate::VirtualControls>,
    time: ActionTime,
    mut diagnostics: crate::trace::Diagnostics,
) {
    if frame.resolved {
        return;
    }
    frame.resolved = true;
    let times = time.clocks(&mut state.paused_real_time);
    state.advance(&maps, &times);
    if times.paused
        && let Some(pending) = &mut state.edges.pending
    {
        pending.discard_paused(&maps);
    }
    let mut relative = motion::FrameMotion::default();
    let mut cursor = 0;
    let mut slots = Vec::new();
    use crate::trace::Observation;
    let mut components = calibrated.edges.iter().zip(&calibrated.sources).peekable();
    while let Some((_, &source)) = components.peek().copied() {
        if let Some(index) = source {
            while cursor < index {
                diagnostics.observe(&frame, &maps, cursor, Observation::default());
                cursor += 1;
            }
        }
        let before = state.edges.frame.len();
        slots.clear();
        let mut observed = None;
        let mut suppressed = false;
        while let Some((edge, _)) = components.next_if(|(_, index)| **index == source) {
            if !matches!(edge, CalibratedEdge::Relative(..))
                && let Some(pending) = &mut state.edges.pending
            {
                pending.relative_tail_open = false;
            }
            match *edge {
                CalibratedEdge::Control {
                    seat,
                    control,
                    sample,
                    consumed,
                } => {
                    observed = Some(sample);
                    suppressed = state.suppressed(seat, control);
                    state.apply(
                        &maps,
                        ControlSample {
                            seat,
                            control,
                            sample,
                            physical: source.is_some(),
                            consumed,
                        },
                        &times,
                        &mut slots,
                    );
                }
                CalibratedEdge::Virtual(index) => {
                    let sample = &frame.virtual_samples[&index];
                    if controls.current(sample) {
                        state.apply_virtual(&maps, sample, &times);
                    }
                }
                CalibratedEdge::Loss(loss) => {
                    state.cancel_virtual(|key, _| crate::virtual_controls::lost(loss, key));
                    state.release(&maps, |seat, control| loss.affects(seat, control));
                    relative.discard(loss);
                    if let Some(pending) = &mut state.edges.pending {
                        pending.events.retain(|event| !matches!(event, PendingEvent::Relative { key, control, .. } if loss.affects(key.seat, *control)));
                    }
                }
                CalibratedEdge::Relative(seat, control, delta) => {
                    relative.accumulate(
                        &mut state,
                        &maps,
                        &times,
                        (seat, control, delta),
                        &mut slots,
                    );
                }
            }
        }
        if let Some(index) = source {
            diagnostics.observe(
                &frame,
                &maps,
                index,
                Observation {
                    sample: observed,
                    matches: &slots,
                    emitted: &state.edges.frame[before..],
                    suppressed,
                },
            );
            cursor = index + 1;
        }
    }
    while cursor < frame.edges().len() {
        diagnostics.observe(&frame, &maps, cursor, Observation::default());
        cursor += 1;
    }
    relative.publish(&mut state, &maps, times.frame);
}
