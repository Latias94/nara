use super::*;
use crate::virtual_controls::VirtualValue;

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
    pub(super) fn apply_virtual(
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
        let neutral = ActionValue::neutral(match s.value {
            VirtualValue::Held(value) => value.kind(),
            VirtualValue::Look(_) => ActionValueKind::Axis2d,
        });
        let held = self
            .held
            .entry(key.clone())
            .or_insert_with(|| HeldAction::new(neutral, map.generation, context));
        match s.value {
            VirtualValue::Look(delta) => {
                if delta != Motion::ZERO {
                    let c = held
                        .contributions
                        .entry(source)
                        .or_insert_with(|| Contribution::new(0, neutral));
                    if c.last_frame != times.frame {
                        c.vector = Motion::ZERO;
                    }
                    c.vector += delta;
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
            }
            VirtualValue::Held(value) if value.is_active() => {
                let mut c = Contribution::new(0, neutral);
                c.value = value;
                held.contributions.insert(source, c);
            }
            VirtualValue::Held(_) => {
                held.contributions.remove(&source);
            }
        }
        held.publish(&mut self.edges, &key, None);
        if held.contributions.is_empty() {
            self.held.remove(&key);
        }
    }
}
