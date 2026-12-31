use super::evaluation::PressedControls;
use super::*;
pub(super) fn token<'a>(
    maps: &'a ActionMaps,
    seat: InputSeatId,
    map: &'a ActionMap,
    slot: usize,
) -> Option<&'a Arc<()>> {
    if maps.policy_blocks(seat) {
        return None;
    }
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
    let epoch = maps.context_revision(seat);
    let cache = map.routing.get_or_init(|| {
        let mut order: Vec<_> = (0..map.bindings().len()).collect();
        order.sort_unstable_by_key(|&i| (maps.order(seat, &map.bindings()[i].context), i));
        let mut rank = vec![0; order.len()];
        for (n, &i) in order.iter().enumerate() {
            rank[i] = n;
        }
        Box::new(crate::state::RoutingIndex {
            owner: maps.routing_owner,
            epoch,
            slots: order,
            rank,
        })
    });
    // Mutable map access and stack edits invalidate the cell before a new
    // owner or revision can be observed by a shared reader.
    debug_assert_eq!((cache.owner, cache.epoch), (maps.routing_owner, epoch));
    cache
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
    // Use the shared input index for lookup. One bounded bit per binding
    // merges both axes in routing order without duplicating modifier lists.
    let mut direct = map
        .definition()
        .affected_by_input(input)
        .filter(move |&slot| paired.is_none() || map.bindings()[slot].input == input);
    let mut bits = [0u64; crate::definition::MAX_ACTION_BINDINGS.div_ceil(64)];
    let mut word = bits.len();
    if let Some(c) = cache {
        let other = paired
            .into_iter()
            .flat_map(|key| map.definition().indices_for_input(key));
        for slot in direct.by_ref().chain(other) {
            let rank = c.rank[slot];
            bits[rank / 64] |= 1 << (rank % 64);
            word = word.min(rank / 64);
        }
    }
    std::iter::from_fn(move || {
        let Some(c) = cache else { return direct.next() };
        while word < bits.len() && bits[word] == 0 {
            word += 1;
        }
        let value = bits.get_mut(word)?;
        let rank = word * 64 + value.trailing_zeros() as usize;
        *value &= *value - 1;
        Some(c.slots[rank])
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
