use super::routing::{ordered, token};
use super::*;
use crate::{BindingId, BindingRevision, calibration::pipeline::CalibratedSample};
pub(super) type PressedControls = BTreeSet<(InputSeatId, Control)>;

pub(super) fn chord_held(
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
    pub(crate) fn value(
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BindingPurpose {
    Gameplay,
    Navigation,
}
#[derive(Clone, Copy, Debug)]
pub struct BindingCandidate<'a> {
    pub seat: InputSeatId,
    pub slot: usize,
    pub binding: &'a ActionBinding,
    pub binding_id: Option<&'a BindingId>,
    pub revision: BindingRevision,
    pub(crate) token: &'a Arc<()>,
}
pub type EffectiveBinding<'a> = BindingCandidate<'a>;
#[derive(Clone, Copy, Debug)]
pub struct BindingQuery<'a> {
    pub seat: InputSeatId,
    pub context: &'a ActionContext,
    pub action: &'a str,
    pub slot: Option<&'a BindingId>,
    pub include_inactive_contexts: bool,
}
impl<'a> BindingQuery<'a> {
    pub fn new(seat: InputSeatId, context: &'a ActionContext, action: &'a str) -> Self {
        Self {
            seat,
            context,
            action,
            slot: None,
            include_inactive_contexts: false,
        }
    }
}
#[derive(Clone, Copy)]
pub struct BindingEvaluator<'a> {
    pub(crate) maps: &'a ActionMaps,
}
impl<'a> BindingEvaluator<'a> {
    pub fn new(maps: &'a ActionMaps) -> Self {
        Self { maps }
    }
    pub fn revision(self, seat: InputSeatId) -> BindingRevision {
        self.maps
            .context_revision(seat)
            .max(self.maps.get(seat).map_or(BindingRevision::default(), |m| {
                m.generation.max(m.flags_revision)
            }))
            .max(self.maps.navigation_map(seat).generation)
    }
    fn candidate(
        self,
        seat: InputSeatId,
        map: &'a ActionMap,
        slot: usize,
        navigation: bool,
        inactive: bool,
    ) -> Option<BindingCandidate<'a>> {
        let binding = map.binding_at(slot)?;
        if (binding.context.as_str() == crate::NAVIGATION_CONTEXT) != navigation {
            return None;
        }
        if navigation && !crate::navigation::is_executable_navigation_binding(binding) {
            return None;
        }
        let token = if inactive {
            &map.revision
        } else if navigation {
            if self.maps.blocked(seat, &binding.context) {
                return None;
            }
            map.binding_context_token(slot)
                .or_else(|| self.maps.effective_token(seat, &binding.context))?
        } else {
            token(self.maps, seat, map, slot)?
        };
        Some(BindingCandidate {
            seat,
            slot,
            binding,
            binding_id: map.definition().binding_id(slot),
            revision: self.revision(seat),
            token,
        })
    }
    pub fn candidates(
        self,
        seat: InputSeatId,
        input: InputBinding,
        purpose: BindingPurpose,
    ) -> impl Iterator<Item = BindingCandidate<'a>> {
        let navigation = matches!(purpose, BindingPurpose::Navigation);
        let map = if navigation {
            Some(self.maps.navigation_map(seat))
        } else {
            self.maps.get(seat)
        };
        map.into_iter().flat_map(move |map| {
            ordered(
                self.maps,
                seat,
                map,
                map.definition().affected_by_input(input),
            )
            .filter_map(move |slot| self.candidate(seat, map, slot, navigation, false))
        })
    }
    pub fn effective_bindings<'q>(
        self,
        query: BindingQuery<'q>,
    ) -> impl Iterator<Item = EffectiveBinding<'a>> + 'q
    where
        'a: 'q,
    {
        let navigation = query.context.as_str() == crate::NAVIGATION_CONTEXT;
        let map = if navigation {
            Some(self.maps.navigation_map(query.seat))
        } else {
            self.maps.get(query.seat)
        };
        map.into_iter().flat_map(move |map| {
            map.bindings()
                .iter()
                .enumerate()
                .filter_map(move |(slot, b)| {
                    if &b.context != query.context
                        || b.action.as_str() != query.action
                        || query
                            .slot
                            .is_some_and(|id| map.definition().binding_id(slot) != Some(id))
                    {
                        return None;
                    }
                    self.candidate(
                        query.seat,
                        map,
                        slot,
                        navigation,
                        query.include_inactive_contexts,
                    )
                })
        })
    }
}
