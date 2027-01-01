use super::*;

#[derive(Default)]
pub(super) struct FrameMotion(BTreeMap<(InputSeatId, Control, usize, usize), Motion>);

impl FrameMotion {
    pub(super) fn accumulate(
        &mut self,
        state: &mut ActionState,
        maps: &ActionMaps,
        times: &TriggerTimes,
        input: (InputSeatId, Control, Motion),
        slots: &mut Vec<usize>,
    ) {
        let (seat, control, delta) = input;
        let Some(map) = maps.get(seat) else {
            return;
        };
        let mut claims = state.claims(maps, seat, None);
        // Both relative axis events carry the full delta. Evaluate claims for
        // the pair before publishing only this event's primary bindings.
        let other = match control.binding {
            InputBinding::MouseMotionAxis(axis) => InputBinding::MouseMotionAxis(other_axis(axis)),
            InputBinding::MouseWheelAxis(axis) => InputBinding::MouseWheelAxis(other_axis(axis)),
            _ => return,
        };
        for slot in ordered(maps, seat, map, control.binding, Some(other), false) {
            if map.bindings()[slot].context.as_str() == crate::NAVIGATION_CONTEXT
                || token(maps, seat, map, slot).is_none()
                || (times.paused && map.binding_pause_policy(slot) == PausePolicy::Discard)
            {
                continue;
            }
            let binding = &map.bindings()[slot];
            let source = Control {
                binding: binding.input,
                ..control
            };
            if claims.suppresses(maps, seat, source, binding)
                || delta == Motion::ZERO
                || !chord_held(&state.pressed_controls, binding, seat, control)
            {
                continue;
            }
            if maps.consumes(seat, &binding.context)
                && relative_value(source, binding, delta).is_active()
            {
                claims.claim(maps, seat, source, binding, &state.pressed_controls);
            }
            if binding.input != control.binding {
                continue;
            }
            slots.push(slot);
            *self
                .0
                .entry((seat, control, routing::rank(maps, seat, map, slot), slot))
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
    pub(super) fn discard(&mut self, loss: crate::control::ControlLoss) {
        self.0
            .retain(|&(seat, control, _, _), _| !loss.affects(seat, control));
    }
    pub(super) fn publish(self, state: &mut ActionState, maps: &ActionMaps, frame: u64) {
        for ((seat, control, _, slot), delta) in self.0 {
            state.publish_relative(maps, seat, control, slot, delta, frame);
        }
        state.expire_relative(frame);
    }
}

impl ActionState {
    fn publish_relative(
        &mut self,
        maps: &ActionMaps,
        seat: InputSeatId,
        control: Control,
        slot: usize,
        delta: Motion,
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
            HeldAction::new(ActionValue::neutral(value.kind()), map.generation, context)
        });
        let contribution = held
            .contributions
            .entry(ActionSource::Physical(control))
            .or_insert_with(|| Contribution::new(slot, ActionValue::neutral(value.kind())));
        contribution.set_input(binding.trigger(), Duration::ZERO, frame, value, true);
        held.publish(&mut self.edges, &key, Some(control.binding));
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
