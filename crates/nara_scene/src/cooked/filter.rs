use super::*;

pub(super) fn surviving_keep_mask(
    entities: &[EntityRow],
    suppressed_roots: &BTreeSet<EntityUuid>,
) -> Vec<bool> {
    let mut state: Vec<Option<bool>> = vec![None; entities.len()];
    for (slot, row) in entities.iter().enumerate() {
        if suppressed_roots.contains(&row.id) {
            state[slot] = Some(false);
        }
    }
    let mut path = Vec::new();
    for slot in 0..entities.len() {
        if state[slot].is_some() {
            continue;
        }
        path.clear();
        let mut cursor = Some(slot);
        let kept = loop {
            let Some(node) = cursor else {
                break true;
            };
            if let Some(resolved) = state[node] {
                break resolved;
            }
            path.push(node);
            cursor = entities[node].parent;
        };
        for node in path.drain(..) {
            state[node] = Some(kept);
        }
    }
    state.into_iter().map(|kept| kept.unwrap_or(true)).collect()
}

pub(super) fn subtree_keep_mask(entities: &[EntityRow], root_slot: usize) -> Vec<bool> {
    let mut state: Vec<Option<bool>> = vec![None; entities.len()];
    state[root_slot] = Some(true);
    let mut path = Vec::new();
    for slot in 0..entities.len() {
        if state[slot].is_some() {
            continue;
        }
        path.clear();
        let mut cursor = Some(slot);
        let in_subtree = loop {
            let Some(node) = cursor else {
                break false;
            };
            if let Some(resolved) = state[node] {
                break resolved;
            }
            path.push(node);
            cursor = entities[node].parent;
        };
        for node in path.drain(..) {
            state[node] = Some(in_subtree);
        }
    }
    state
        .into_iter()
        .map(|kept| kept.unwrap_or(false))
        .collect()
}

pub(super) fn filter_animation_targets(
    bindings: &AnimationTargetBindings,
    surviving: &BTreeSet<EntityUuid>,
) -> AnimationTargetBindings {
    if bindings.is_empty()
        || bindings
            .players()
            .keys()
            .all(|owner| surviving.contains(owner))
    {
        return bindings.clone();
    }
    let mut new_scopes = Vec::new();
    let mut scope_remap = BTreeMap::<u32, u32>::new();
    let mut new_players = BTreeMap::new();
    let old_scopes = bindings.scopes();
    for (&owner, order) in bindings.players() {
        if !surviving.contains(&owner) {
            continue;
        }
        let mut remapped_order = Vec::with_capacity(order.len());
        for &old_idx in order {
            let new_idx = *scope_remap.entry(old_idx).or_insert_with(|| {
                let idx = new_scopes.len() as u32;
                new_scopes.push(old_scopes[old_idx as usize].clone());
                idx
            });
            remapped_order.push(new_idx);
        }
        new_players.insert(owner, remapped_order);
    }
    if new_players.is_empty() {
        return AnimationTargetBindings::default();
    }
    AnimationTargetBindings::from_parts(new_scopes, new_players)
        .expect("filtered animation bindings preserve valid scope indices")
}
