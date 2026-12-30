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

fn index<'a>(
    maps: &ActionMaps,
    seat: InputSeatId,
    map: &'a ActionMap,
) -> &'a crate::state::RoutingIndex {
    map.routing.get_or_init(|| {
        let mut order: Vec<_> = (0..map.bindings().len()).collect();
        order.sort_unstable_by_key(|&i| (maps.order(seat, &map.bindings()[i].context), i));
        let mut rank = vec![0; order.len()];
        for (n, i) in order.into_iter().enumerate() {
            rank[i] = n;
        }
        let mut slots = map.definition().input_slots().to_vec();
        slots.sort_unstable_by_key(|&(input, i)| (input, rank[i]));
        Box::new(crate::state::RoutingIndex { slots, rank })
    })
}

pub(super) fn rank(maps: &ActionMaps, seat: InputSeatId, map: &ActionMap, slot: usize) -> usize {
    if maps.layered(seat) {
        index(maps, seat, map).rank[slot]
    } else {
        slot
    }
}

// Navigation always filters to one context and uses compiled slot order.
pub(super) fn ordered<'a>(
    maps: &ActionMaps,
    seat: InputSeatId,
    map: &'a ActionMap,
    input: InputBinding,
    paired: Option<InputBinding>,
    navigation: bool,
) -> impl Iterator<Item = usize> + 'a {
    let cache = (!navigation && maps.layered(seat)).then(|| index(maps, seat, map));
    let slots = cache.map_or_else(|| map.definition().input_slots(), |c| c.slots.as_slice());
    let range = move |input| {
        let start = slots.partition_point(|&(k, _)| k < input);
        slots[start..]
            .iter()
            .take_while(move |&&(k, _)| k == input)
            .map(|&(_, slot)| slot)
    };
    // Only evaluation includes bindings indexed by a secondary axis or modifier.
    // Occupancy and paired relative routing use primary inputs exactly once.
    let primary = move |key| {
        range(key).filter(move |&slot| paired.is_none() || map.bindings()[slot].input == key)
    };
    let mut left = primary(input).peekable();
    let mut right = paired
        .filter(|_| cache.is_some())
        .into_iter()
        .flat_map(primary)
        .peekable();
    std::iter::from_fn(move || match (left.peek(), right.peek()) {
        (Some(&a), Some(&b)) if cache.is_some_and(|c| c.rank[b] < c.rank[a]) => right.next(),
        (None, _) => right.next(),
        _ => left.next(),
    })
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
