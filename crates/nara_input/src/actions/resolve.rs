use super::*;
use crate::{
    ButtonTransitionPhase, InputFrame,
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
    fn claims(&self, maps: &ActionMaps, seat: InputSeatId, updating: Option<Control>) -> Claims {
        let mut claims = Claims::default();
        if !maps.layered(seat) {
            return claims;
        }
        let Some(map) = maps.get(seat) else {
            return claims;
        };
        for (key, held) in &self.held {
            if key.seat != seat
                || !maps.consumes(seat, &key.context)
                || !held.matches_map(key, map, maps)
            {
                continue;
            }
            for (&source, c) in &held.contributions {
                let ActionSource::Physical(source) = source else {
                    continue;
                };
                let binding = &map.bindings()[c.slot];
                // The incoming sample decides this binding's claim anew, including
                // when it crosses back inside a dead zone or releases a chord.
                if updating.is_some_and(|control| {
                    source.window == control.window
                        && source.device == control.device
                        && (source.binding == control.binding
                            || secondary_axis(binding) == Some(control.binding))
                }) {
                    continue;
                }
                if !source.binding.is_relative()
                    && c.input.is_active()
                    && chord_held(&self.pressed_controls, binding, seat, source)
                {
                    claims.claim(maps, seat, source, binding, &self.pressed_controls);
                }
            }
        }
        claims
    }

    fn cancel_claimed(&mut self, maps: &ActionMaps, seat: InputSeatId, claims: &Claims) {
        if claims.0.is_empty() {
            return;
        }
        let Some(map) = maps.get(seat) else {
            return;
        };
        self.held.retain(|key, held| {
            if key.seat != seat || !held.matches_map(key, map, maps) {
                return true;
            }
            let count = held.contributions.len();
            held.contributions.retain(|&source, c| {
                let ActionSource::Physical(source) = source else {
                    return true;
                };
                !claims.suppresses(maps, seat, source, &map.bindings()[c.slot])
            });
            if count != held.contributions.len() {
                held.publish(&mut self.edges, key, None);
            }
            !held.contributions.is_empty()
        });
    }

    fn publish_relative(
        &mut self,
        maps: &ActionMaps,
        seat: InputSeatId,
        control: Control,
        slot: usize,
        delta: Vec2,
        frame: u64,
    ) {
        let Some(map) = maps.get(seat) else {
            return;
        };
        let binding = &map.bindings()[slot];
        let value = relative_value(control, binding, delta);
        if !value.is_active() {
            return;
        }
        let Some(context) = maps.effective_token(seat, &binding.context) else {
            return;
        };
        let key = ActionKey {
            seat,
            context: binding.context.clone(),
            action: binding.action.clone(),
        };
        let held = self.held.entry(key.clone()).or_insert_with(|| {
            HeldAction::new(
                ActionValue::neutral(value.kind()),
                Arc::downgrade(&map.revision),
                Arc::downgrade(context),
            )
        });
        let contribution = held
            .contributions
            .entry(ActionSource::Physical(control))
            .or_insert_with(|| Contribution::new(slot, ActionValue::neutral(value.kind())));
        contribution.set_input(binding.trigger(), Duration::ZERO, frame, value, true);
        held.publish(&mut self.edges, &key, Some(control.binding));
    }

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

    pub(crate) fn advance_fixed(&mut self, maps: &ActionMaps, now: Duration) {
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
            maps.buffered.visit(|seat| {
                if cancelled(&seat) {
                    pending.discard_buffers([seat]);
                }
            });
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

    pub(crate) fn suppressed(&self, seat: InputSeatId, control: Control) -> bool {
        self.suppressed.contains(&(seat, control))
    }
    pub(crate) fn release(
        &mut self,
        maps: &ActionMaps,
        matches: impl Fn(InputSeatId, Control) -> bool,
    ) {
        self.suppressed
            .retain(|&(seat, control)| !matches(seat, control));
        self.pressed_controls
            .retain(|&(seat, control)| !matches(seat, control));
        self.held.retain(|key, held| {
            let map = maps
                .get(key.seat)
                .filter(|map| held.matches_map(key, map, maps));
            held.contributions.retain(|&control, contribution| {
                let ActionSource::Physical(control) = control else {
                    return true;
                };
                if matches(key.seat, control) {
                    return false;
                }
                // A suppressed modifier still sustains an existing chord until
                // physical release, but can never start a new one.
                if contribution.value.is_active()
                    && !control.binding.is_relative()
                    && let Some(binding) = map.and_then(|map| map.binding_at(contribution.slot))
                    && binding.trigger().modifiers().iter().any(|modifier| {
                        !self
                            .pressed_controls
                            .iter()
                            .chain(&self.suppressed)
                            .any(|&(seat, c)| {
                                seat == key.seat
                                    && c.window == control.window
                                    && c.binding == *modifier
                            })
                    })
                {
                    contribution.update_chord(false);
                }
                true
            });
            held.publish(&mut self.edges, key, None);
            !held.contributions.is_empty()
        });
    }

    fn apply(
        &mut self,
        maps: &ActionMaps,
        input: ControlSample,
        times: &TriggerTimes,
        matched_slots: &mut Vec<usize>,
    ) {
        let ControlSample {
            seat,
            control,
            mut sample,
            physical,
            consumed,
        } = input;
        if maps.policy_blocks(seat) {
            self.pressed_controls.remove(&(seat, control));
            if !control.binding.is_relative() {
                self.suppressed.insert((seat, control));
            } else {
                return;
            }
        }
        let suppressed = self.suppressed(seat, control);
        if suppressed {
            match sample {
                CalibratedSample::Button(ButtonTransitionPhase::Released) => {
                    // A higher layer can still own this hold. Tear down the source
                    // and its chords without sampling a tap or double-tap release.
                    self.release(maps, |owner, source| (owner, source) == (seat, control));
                    return;
                }
                CalibratedSample::Axis(AxisValue::ZERO, companion)
                    if physical && !companion.is_some_and(|c| c.secondary) =>
                {
                    self.suppressed.remove(&(seat, control));
                }
                _ => return,
            }
        }
        let consumed = consumed || suppressed;
        // A fresh axis can carry a still-suppressed companion in a paired sample.
        if let CalibratedSample::Axis(_, Some(other)) = &mut sample
            && self.suppressed.contains(&(
                seat,
                Control {
                    binding: other.input,
                    ..control
                },
            ))
        {
            other.value = AxisValue::ZERO;
        }
        match sample {
            CalibratedSample::Button(ButtonTransitionPhase::Pressed) if !consumed => {
                self.pressed_controls.insert((seat, control));
            }
            CalibratedSample::Button(ButtonTransitionPhase::Released) => {
                self.pressed_controls.remove(&(seat, control));
            }
            _ => {}
        }
        let Some(map) = maps.get(seat) else { return };
        let secondary =
            matches!(sample,CalibratedSample::Axis(_,Some(companion)) if companion.secondary);
        let mut claims = self.claims(maps, seat, (!consumed && !secondary).then_some(control));
        for candidate in
            BindingEvaluator::new(maps).candidates(seat, control.binding, BindingPurpose::Gameplay)
        {
            let slot = candidate.slot;
            let context = candidate.token;
            let policy = map.binding_pause_policy(slot);
            if times.paused && policy == PausePolicy::Discard {
                continue;
            }
            let binding = &map.bindings()[slot];
            let key = ActionKey {
                seat,
                context: binding.context.clone(),
                action: binding.action.clone(),
            };
            let source = Control {
                binding: binding.input,
                ..control
            };
            if binding.trigger().modifiers().contains(&control.binding) {
                if !binding.input.is_relative()
                    && let Some(held) = self.held.get_mut(&key)
                {
                    // Modifiers can change after the primary input is held, including across devices.
                    for (&source, contribution) in &mut held.contributions {
                        let ActionSource::Physical(source) = source else {
                            continue;
                        };
                        if contribution.slot == slot
                            && source.window == control.window
                            && !self.suppressed.contains(&(seat, source))
                            && !claims.suppresses(maps, seat, source, binding)
                        {
                            matched_slots.push(slot);
                            contribution.update_chord(chord_held(
                                &self.pressed_controls,
                                binding,
                                seat,
                                source,
                            ));
                            if contribution.value.is_active() {
                                claims.claim(maps, seat, source, binding, &self.pressed_controls);
                            }
                        }
                    }
                    held.publish(&mut self.edges, &key, Some(control.binding));
                }
                continue;
            }

            if claims.suppresses(maps, seat, source, binding) {
                continue;
            }
            let vector = self
                .held
                .get(&key)
                .and_then(|held| held.contributions.get(&ActionSource::Physical(source)))
                .map_or(Vec2::ZERO, |contribution| contribution.vector);
            let Some((value, vector)) = sample.value(control, binding, vector) else {
                continue;
            };
            let consumed = consumed
                || (times.paused && policy == PausePolicy::Freeze && binding.trigger().is_timed());
            if consumed {
                let clear_axis_component = matches!(
                    binding.base_transform(),
                    ActionTransform::Axis2d { .. }
                ) && matches!(sample, CalibratedSample::Axis(value, _) if value == AxisValue::ZERO);
                if !clear_axis_component && (value.is_active() || vector != Vec2::ZERO) {
                    continue;
                }
            }
            let neutral = ActionValue::neutral(binding.value_kind());
            let held = if value.is_active() || vector != Vec2::ZERO {
                self.held.entry(key.clone()).or_insert_with(|| {
                    HeldAction::new(
                        neutral,
                        Arc::downgrade(&map.revision),
                        Arc::downgrade(context),
                    )
                })
            } else if let Some(held) = self.held.get_mut(&key) {
                held
            } else {
                continue;
            };
            let contribution = held
                .contributions
                .entry(ActionSource::Physical(source))
                .or_insert_with(|| Contribution::new(slot, neutral));
            contribution.vector = vector;
            contribution.secondary_axis = secondary_axis(binding);
            if consumed && !value.is_active() {
                // A routed release clears gameplay state without activating a tap.
                contribution.timing = TriggerTiming::default();
            }
            if !consumed {
                matched_slots.push(slot);
            }
            let matched = chord_held(&self.pressed_controls, binding, seat, source);
            contribution.set_input(
                binding.trigger(),
                times.now(binding.trigger(), policy),
                times.frame,
                value,
                matched,
            );
            if !consumed && value.is_active() && matched {
                claims.claim(maps, seat, source, binding, &self.pressed_controls);
            }
            if contribution.pulse
                && contribution.value.is_active()
                && let Some(pending) = &mut self.edges.pending
            {
                pending.push(PendingEvent::Pulse {
                    sequence: crate::state::next_revision().0,
                    key: key.clone(),
                    value: contribution.value,
                    binding: Some(source.binding),
                });
            }
            if !contribution.is_retained() {
                held.contributions.remove(&ActionSource::Physical(source));
            }
            held.publish(&mut self.edges, &key, Some(control.binding));
            if held.contributions.is_empty() {
                self.held.remove(&key);
            }
        }
        self.cancel_claimed(maps, seat, &claims);
    }

    fn expire_relative(&mut self, frame: u64) {
        self.held.retain(|key, held| {
            let count = held.contributions.len();
            held.contributions.retain(|control, contribution| {
                !matches!(control,ActionSource::Physical(c) if c.binding.is_relative())
                    && !matches!(control,ActionSource::Virtual{..} if contribution.pulse)
                    || contribution.last_frame == frame
            });
            if held.contributions.len() != count {
                held.publish(&mut self.edges, key, None);
            }
            !held.contributions.is_empty()
        });
    }
}

fn other_axis(axis: crate::MouseAxis) -> crate::MouseAxis {
    match axis {
        crate::MouseAxis::X => crate::MouseAxis::Y,
        crate::MouseAxis::Y => crate::MouseAxis::X,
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
    let mut relative = BTreeMap::<(InputSeatId, Control, usize, usize), Vec2>::new();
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
                    relative.retain(|&(seat, control, _, _), _| !loss.affects(seat, control));
                    if let Some(pending) = &mut state.edges.pending {
                        pending.events.retain(|event| !matches!(event, PendingEvent::Relative { key, control, .. } if loss.affects(key.seat, *control)));
                    }
                }
                CalibratedEdge::Relative(seat, control, delta) => {
                    let state = &mut *state;
                    let Some(map) = maps.get(seat) else {
                        continue;
                    };
                    let mut claims = state.claims(&maps, seat, None);
                    // Both relative axis events carry the full delta. Evaluate claims for
                    // the pair before publishing only this event's primary bindings.
                    let other = match control.binding {
                        InputBinding::MouseMotionAxis(axis) => {
                            InputBinding::MouseMotionAxis(other_axis(axis))
                        }
                        InputBinding::MouseWheelAxis(axis) => {
                            InputBinding::MouseWheelAxis(other_axis(axis))
                        }
                        _ => continue,
                    };
                    for slot in ordered(&maps, seat, map, control.binding, Some(other), false) {
                        if map.bindings()[slot].context.as_str() == crate::NAVIGATION_CONTEXT
                            || token(&maps, seat, map, slot).is_none()
                            || (times.paused
                                && map.binding_pause_policy(slot) == PausePolicy::Discard)
                        {
                            continue;
                        }
                        let binding = &map.bindings()[slot];
                        let source = Control {
                            binding: binding.input,
                            ..control
                        };
                        if claims.suppresses(&maps, seat, source, binding)
                            || delta == Vec2::ZERO
                            || !chord_held(&state.pressed_controls, binding, seat, control)
                        {
                            continue;
                        }
                        if maps.consumes(seat, &binding.context)
                            && relative_value(source, binding, delta).is_active()
                        {
                            claims.claim(&maps, seat, source, binding, &state.pressed_controls);
                        }
                        if binding.input != control.binding {
                            continue;
                        }
                        slots.push(slot);
                        *relative
                            .entry((seat, control, routing::rank(&maps, seat, map, slot), slot))
                            .or_default() += delta;
                        if let Some(pending) = &mut state.edges.pending {
                            pending.relative(
                                ActionKey {
                                    seat,
                                    context: binding.context.clone(),
                                    action: binding.action.clone(),
                                },
                                control,
                                binding,
                                delta,
                            );
                        }
                    }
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
    for ((seat, control, _, slot), delta) in relative {
        state.publish_relative(&maps, seat, control, slot, delta, times.frame);
    }
    state.expire_relative(times.frame);
}
impl ActionState {
    pub(crate) fn cancel_virtual(
        &mut self,
        matches: impl Fn(crate::TouchKey, crate::VirtualControlId) -> bool,
    ) {
        if let Some(pending) = &mut self.edges.pending {
            pending.events.retain(
                |e| !matches!(e,PendingEvent::Look{touch,control,..} if matches(*touch,*control)),
            );
        }
        self.held.retain(|key, held| {
            let count = held.contributions.len();
            held.contributions.retain(|source, _| match *source {
                ActionSource::Physical(_) => true,
                ActionSource::Virtual { control, touch } => !matches(touch, control),
            });
            if count == held.contributions.len() {
                return true;
            }
            held.publish(&mut self.edges, key, None);
            !held.contributions.is_empty()
        });
    }
    fn apply_virtual(
        &mut self,
        maps: &ActionMaps,
        s: &crate::virtual_controls::VirtualSample,
        times: &TriggerTimes,
    ) {
        let seat = s.touch.seat;
        let Some(map) = maps.get(seat) else { return };
        let Some(context) = maps.effective_token(seat, &s.context) else {
            return;
        };
        if times.paused && map.pause_policy(&s.context) == Some(PausePolicy::Discard) {
            return;
        }
        if s.cancelled {
            self.cancel_virtual(|key, id| key == s.touch && id == s.control);
            return;
        }
        let key = ActionKey {
            seat,
            context: s.context.clone(),
            action: s.action.clone(),
        };
        let source = ActionSource::Virtual {
            control: s.control,
            touch: s.touch,
        };
        let neutral = ActionValue::neutral(s.value.kind());
        let held = self.held.entry(key.clone()).or_insert_with(|| {
            HeldAction::new(
                neutral,
                Arc::downgrade(&map.revision),
                Arc::downgrade(context),
            )
        });
        if s.relative
            && let ActionValue::Axis2d(delta) = s.value
        {
            if delta != Vec2::ZERO {
                let c = held
                    .contributions
                    .entry(source)
                    .or_insert_with(|| Contribution::new(0, neutral));
                if c.last_frame != times.frame {
                    c.vector = Vec2::ZERO;
                }
                c.vector += delta;
                c.value = ActionValue::Axis2d(c.vector);
                c.pulse = true;
                c.last_frame = times.frame;
                if let Some(pending) = &mut self.edges.pending {
                    pending.push(PendingEvent::Look {
                        key: key.clone(),
                        control: s.control,
                        touch: s.touch,
                        delta,
                    });
                }
            }
        } else if s.value.is_active() {
            let mut c = Contribution::new(0, neutral);
            c.value = s.value;
            held.contributions.insert(source, c);
        } else {
            held.contributions.remove(&source);
        }
        held.publish(&mut self.edges, &key, None);
        if held.contributions.is_empty() {
            self.held.remove(&key);
        }
    }
}
