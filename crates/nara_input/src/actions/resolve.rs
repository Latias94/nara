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
            return Some((ActionValue::Axis2d(dead_zone.apply(vector)), retained));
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

impl ActionState {
    fn publish_relative(
        &mut self,
        map: &ActionMap,
        seat: InputSeatId,
        control: Control,
        slot: usize,
        delta: Vec2,
        frame: u64,
    ) {
        let binding = &map.bindings()[slot];
        let value = relative_value(control, binding, delta);
        if !value.is_active() {
            return;
        }
        let Some(context) = map.binding_context_token(slot) else {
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

    fn advance(&mut self, maps: &ActionMaps, times: &TriggerTimes) {
        self.held.retain(|key, held| {
            let map = maps.get(key.seat).filter(|map| held.matches_map(key, map));
            let policy = map
                .and_then(|map| map.pause_policy(&key.context))
                .unwrap_or_default();
            let Some(map) = map.filter(|_| !times.paused || policy != PausePolicy::Discard) else {
                let neutral = ActionValue::neutral(held.value.kind());
                record(&mut self.edges.frame, key, held.value, neutral, None);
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
        self.held.retain(|key, held| {
            let Some(map) = maps.get(key.seat).filter(|map| held.matches_map(key, map)) else {
                return true;
            };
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
    }

    pub(crate) fn release(
        &mut self,
        maps: &ActionMaps,
        matches: impl Fn(InputSeatId, Control) -> bool,
    ) {
        self.pressed_controls
            .retain(|&(seat, control)| !matches(seat, control));
        self.held.retain(|key, held| {
            let map = maps.get(key.seat).filter(|map| held.matches_map(key, map));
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
        for slot in map.definition().affected_by_input(control.binding) {
            let Some(context) = map.binding_context_token(slot) else {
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
            if binding.trigger().modifiers().contains(&control.binding) {
                if !binding.input.is_relative()
                    && let Some(held) = self.held.get_mut(&key)
                {
                    // Modifiers can change after the primary input is held, including across devices.
                    for (&source, contribution) in &mut held.contributions {
                        if contribution.slot == slot && source.window == control.window {
                            contribution.update_chord(chord_held(
                                &self.pressed_controls,
                                binding,
                                seat,
                                source,
                            ));
                        }
                    }
                    held.publish(&mut self.edges, &key, Some(control.binding));
                }
                continue;
            }

            let source = Control {
                binding: binding.input,
                ..control
            };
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
            contribution.set_input(
                binding.trigger(),
                times.now(binding.trigger(), policy),
                times.frame,
                value,
                chord_held(&self.pressed_controls, binding, seat, source),
            );
            if contribution.pulse
                && contribution.value.is_active()
                && let Some(pending) = &mut self.edges.pending
            {
                pending.push(PendingEvent::Pulse {
                    key: key.clone(),
                    value: contribution.value,
                    binding: source.binding,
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

pub(crate) fn resolve_actions(
    mut frame: ResMut<InputFrame>,
    maps: Res<ActionMaps>,
    mut state: ResMut<ActionState>,
    calibrated: Res<CalibratedInput>,
    time: ActionTime,
    mut buffer: ResMut<ActionBuffer>,
) {
    if frame.resolved {
        return;
    }
    frame.resolved = true;
    let times = time.clocks(&mut state.paused_real_time);
    state.advance(&maps, &times);
    if times.paused {
        if let Some(pending) = &mut state.edges.pending {
            pending.discard_paused(&maps);
        }
        buffer.discard_paused(&maps);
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
                for slot in map.binding_indices_for_input(control.binding) {
                    if map.binding_context_token(slot).is_none()
                        || (times.paused && map.binding_pause_policy(slot) == PausePolicy::Discard)
                    {
                        continue;
                    }
                    let binding = &map.bindings()[slot];
                    if delta == Vec2::ZERO
                        || !chord_held(&state.pressed_controls, binding, seat, control)
                    {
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
    for ((seat, control, slot), delta) in relative {
        if let Some(map) = maps.get(seat) {
            state.publish_relative(map, seat, control, slot, delta, times.frame);
        }
    }
    state.expire_relative(times.frame);
}
