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

type PressedControls = BTreeSet<(InputSeatId, Control)>;

fn chord_held(
    pressed: &PressedControls,
    binding: &ActionBinding,
    seat: InputSeatId,
    source: Control,
) -> bool {
    binding.trigger().modifiers().iter().all(|modifier| {
        pressed.iter().any(|&(owner, control)| {
            (seat, source.window, *modifier) == (owner, control.window, control.binding)
        })
    })
}

pub(super) fn relative_value(
    control: Control,
    binding: &ActionBinding,
    delta: Vec2,
) -> ActionValue {
    if delta.is_finite()
        && let Some((value, _)) =
            CalibratedSample::Relative(delta).value(control, binding, Vec2::ZERO)
    {
        return value;
    }
    ActionValue::neutral(binding.value_kind())
}

impl CalibratedSample {
    fn value(
        &self,
        control: Control,
        binding: &ActionBinding,
        vector: Vec2,
    ) -> Option<(ActionValue, Vec2)> {
        if let ActionTransform::Axis2d { y, dead_zone } = *binding.base_transform() {
            let vector = match *self {
                Self::Axis(value, companion) => {
                    let primary = control.binding == binding.input;
                    let other_input = if primary { y } else { binding.input };
                    let previous = if primary { vector.y } else { vector.x };
                    let other = match companion.filter(|axis| axis.input == other_input) {
                        Some(axis) if axis.secondary => return None,
                        Some(axis) => axis.value.get(),
                        None => previous,
                    };
                    if primary {
                        Vec2::new(value.get(), other)
                    } else {
                        Vec2::new(other, value.get())
                    }
                }
                Self::Relative(delta) if control.binding == binding.input => Vec2::new(
                    binding.input.relative_component(delta)?,
                    y.relative_component(delta)?,
                ),
                _ => return None,
            };
            // Relative pairs receive both components in this sample. Only gamepad pairs need a
            // cache for the next single-component update.
            let retained = if matches!(self, Self::Relative(_)) {
                Vec2::ZERO
            } else {
                vector
            };
            return Some((ActionValue::axis2d(dead_zone.apply(vector)), retained));
        }
        let value = match *self {
            Self::Button(phase) => binding.value_for_button(phase)?,
            Self::Axis(value, _) => binding.value_for_axis(value)?,
            Self::Relative(delta) => {
                let value = control.binding.relative_component(delta)?;
                binding.value_for_axis(AxisValue::new(value.clamp(-1.0, 1.0)).ok()?)?
            }
        };
        Some((value, Vec2::ZERO))
    }
}

fn token<'a>(
    maps: &'a ActionMaps,
    seat: InputSeatId,
    map: &'a ActionMap,
    slot: usize,
) -> Option<&'a Arc<()>> {
    if maps.layered(seat) {
        maps.effective_token(seat, &map.bindings()[slot].context)
    } else {
        map.binding_context_token(slot)
    }
}

// Leave the compiled slot order and allocation-free iteration intact for base maps.
fn ordered(
    maps: &ActionMaps,
    seat: InputSeatId,
    map: &ActionMap,
    mut slots: impl Iterator<Item = usize>,
) -> impl Iterator<Item = usize> {
    let mut sorted = Vec::<usize>::new();
    if maps.layered(seat) {
        sorted.extend(slots.by_ref());
        sorted.sort_by_key(|&slot| maps.order(seat, &map.bindings()[slot].context));
    }
    sorted.into_iter().chain(slots)
}

fn secondary_axis(binding: &ActionBinding) -> Option<InputBinding> {
    match *binding.base_transform() {
        ActionTransform::Axis2d { y, .. } => Some(y),
        _ => None,
    }
}

#[derive(Default)]
struct Claims(BTreeMap<Control, ActionContext>);

impl Claims {
    fn claim(
        &mut self,
        maps: &ActionMaps,
        seat: InputSeatId,
        source: Control,
        binding: &ActionBinding,
        pressed: &PressedControls,
    ) {
        if !maps.consumes(seat, &binding.context) {
            return;
        }
        let mut insert = |control| {
            let owner = self
                .0
                .entry(control)
                .or_insert_with(|| binding.context.clone());
            if maps.order(seat, &binding.context) < maps.order(seat, owner) {
                owner.clone_from(&binding.context);
            }
        };
        insert(source);
        if let Some(y) = secondary_axis(binding) {
            insert(Control {
                binding: y,
                ..source
            });
        }
        if binding.trigger().modifiers().is_empty() {
            return;
        }
        for &(player, control) in pressed {
            if player == seat
                && control.window == source.window
                && binding.trigger().modifiers().contains(&control.binding)
            {
                insert(control);
            }
        }
    }

    fn suppresses(
        &self,
        maps: &ActionMaps,
        seat: InputSeatId,
        source: Control,
        binding: &ActionBinding,
    ) -> bool {
        if self.0.is_empty() {
            return false;
        }
        let higher =
            |owner: &ActionContext| maps.order(seat, owner) < maps.order(seat, &binding.context);
        self.0.get(&source).is_some_and(higher)
            || secondary_axis(binding).is_some_and(|binding| {
                self.0
                    .get(&Control { binding, ..source })
                    .is_some_and(higher)
            })
            || self.0.iter().any(|(c, owner)| {
                c.window == source.window
                    && binding.trigger().modifiers().contains(&c.binding)
                    && higher(owner)
            })
    }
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
            .entry(control)
            .or_insert_with(|| Contribution::new(slot, ActionValue::neutral(value.kind())));
        contribution.set_input(binding.trigger(), Duration::ZERO, frame, value, true);
        held.publish(&mut self.edges, &key, Some(control.binding));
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
                    for slot in ordered(
                        maps,
                        seat,
                        map,
                        map.binding_indices_for_input(source.binding),
                    ) {
                        let binding = &map.bindings()[slot];
                        if maps.consumes(seat, &binding.context)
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
            held.contributions.retain(|_, contribution| {
                if let Some(binding) = map.binding_at(contribution.slot) {
                    contribution.advance(binding.trigger(), times.now(binding.trigger(), policy));
                }
                contribution.is_retained()
            });
            held.publish(&mut self.edges, key, None);
            !held.contributions.is_empty()
        });
    }

    pub(crate) fn advance_fixed(&mut self, maps: &ActionMaps, now: Duration) {
        self.reconcile_layers(maps);
        self.held.retain(|key, held| {
            let Some(map) = maps.get(key.seat) else {
                return true;
            };
            if !held.matches_map(key, map, maps) {
                // Scripted snapshots have no live contributions. Keep replay independent
                // of the host's current context stack and mapping lifetime.
                if held.contributions.is_empty() || !matches_token(&held.map, &map.revision) {
                    return true;
                }
                held.contributions.clear();
                held.publish(&mut self.edges, key, None);
                return false;
            }
            let mut sampled = false;
            held.contributions.retain(|_, contribution| {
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
        if !maps.context_stack().is_empty()
            && let Some(pending) = &mut self.edges.pending
        {
            for seat in maps.blocked_gameplay_seats() {
                if pending.buffer_discards.len() == MAX_SEAT_ACTION_MAPS
                    && !pending.buffer_discards.contains(&seat)
                {
                    pending.overflowed = true;
                    break;
                }
                pending.buffer_discards.insert(seat);
            }
            let mut seen = BTreeSet::new();
            pending.events.retain_mut(|event| match event {
                PendingEvent::Pulse { key, .. } | PendingEvent::Relative { key, .. } => {
                    !maps.blocked(key.seat, &key.context)
                }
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

    pub(crate) fn release(
        &mut self,
        maps: &ActionMaps,
        matches: impl Fn(InputSeatId, Control) -> bool,
    ) {
        self.pressed_controls
            .retain(|&(seat, control)| !matches(seat, control));
        self.held.retain(|key, held| {
            let map = maps
                .get(key.seat)
                .filter(|map| held.matches_map(key, map, maps));
            held.contributions.retain(|&control, contribution| {
                if matches(key.seat, control) {
                    return false;
                }
                if let Some(binding) = map.and_then(|map| map.binding_at(contribution.slot))
                    && matches!(binding.trigger(), ActionTrigger::Chord { .. })
                    && !control.binding.is_relative()
                {
                    contribution.update_chord(chord_held(
                        &self.pressed_controls,
                        binding,
                        key.seat,
                        control,
                    ));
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
        seat: InputSeatId,
        control: Control,
        sample: CalibratedSample,
        consumed: bool,
        times: &TriggerTimes,
    ) {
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
        for slot in ordered(
            maps,
            seat,
            map,
            map.definition().affected_by_input(control.binding),
        ) {
            let Some(context) = token(maps, seat, map, slot) else {
                continue;
            };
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
                        if contribution.slot == slot
                            && source.window == control.window
                            && !claims.suppresses(maps, seat, source, binding)
                        {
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
                .and_then(|held| held.contributions.get(&source))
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
                .entry(source)
                .or_insert_with(|| Contribution::new(slot, neutral));
            contribution.vector = vector;
            if consumed && !value.is_active() {
                // A routed release clears gameplay state without activating a tap.
                contribution.timing = TriggerTiming::default();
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
                    key: key.clone(),
                    value: contribution.value,
                    binding: Some(source.binding),
                });
            }
            if !contribution.is_retained() {
                held.contributions.remove(&source);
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
                !control.binding.is_relative() || contribution.last_frame == frame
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
    time: ActionTime,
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
    let mut relative = BTreeMap::<(InputSeatId, Control, usize), Vec2>::new();
    for edge in &calibrated.edges {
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
                state.apply(&maps, seat, control, sample, consumed, &times);
            }
            CalibratedEdge::Loss(loss) => {
                state.release(&maps, |seat, control| loss.affects(seat, control));
                relative.retain(|&(seat, control, _), _| !loss.affects(seat, control));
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
                let paired = maps
                    .layered(seat)
                    .then(|| map.binding_indices_for_input(other));
                let slots = map
                    .binding_indices_for_input(control.binding)
                    .chain(paired.into_iter().flatten());
                for slot in ordered(&maps, seat, map, slots) {
                    if token(&maps, seat, map, slot).is_none()
                        || (times.paused && map.binding_pause_policy(slot) == PausePolicy::Discard)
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
                    *relative.entry((seat, control, slot)).or_default() += delta;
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
    let mut relative: Vec<_> = relative.into_iter().collect();
    relative.sort_by(|((seat, control, a), _), ((other, source, b), _)| {
        (seat, control).cmp(&(other, source)).then_with(|| {
            if !maps.layered(*seat) {
                return a.cmp(b);
            }
            let map = maps.get(*seat).expect("relative bindings have a seat map");
            maps.order(*seat, &map.bindings()[*a].context)
                .cmp(&maps.order(*seat, &map.bindings()[*b].context))
        })
    });
    for ((seat, control, slot), delta) in relative {
        state.publish_relative(&maps, seat, control, slot, delta, times.frame);
    }
    state.expire_relative(times.frame);
}
