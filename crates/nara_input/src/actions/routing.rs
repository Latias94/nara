use super::evaluation::PressedControls;
use super::*;
pub(super) fn token<'a>(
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
pub(super) fn ordered(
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

pub(super) fn secondary_axis(binding: &ActionBinding) -> Option<InputBinding> {
    match *binding.base_transform() {
        ActionTransform::Axis2d { y, .. } => Some(y),
        _ => None,
    }
}

#[derive(Default)]
pub(super) struct Claims(pub(super) BTreeMap<Control, ActionContext>);

impl Claims {
    pub(super) fn claim(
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

    pub(super) fn suppresses(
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
