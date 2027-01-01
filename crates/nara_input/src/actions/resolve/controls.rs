use super::*;

impl ActionState {
    pub(super) fn claims(
        &self,
        maps: &ActionMaps,
        seat: InputSeatId,
        updating: Option<Control>,
    ) -> Claims {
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

    pub(super) fn cancel_claimed(&mut self, maps: &ActionMaps, seat: InputSeatId, claims: &Claims) {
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

    pub(super) fn apply(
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
                .map_or(Vec2::ZERO, |contribution| contribution.vector.finite());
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
                self.held
                    .entry(key.clone())
                    .or_insert_with(|| HeldAction::new(neutral, map.generation, context))
            } else if let Some(held) = self.held.get_mut(&key) {
                held
            } else {
                continue;
            };
            let contribution = held
                .contributions
                .entry(ActionSource::Physical(source))
                .or_insert_with(|| Contribution::new(slot, neutral));
            contribution.vector = vector.into();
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
}
