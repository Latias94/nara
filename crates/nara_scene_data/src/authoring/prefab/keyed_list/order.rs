use super::*;

// A linked order indexed by key keeps adjacency tests and moves constant-time, without
// copying payloads. Sentinel slot 0 joins the tail to the head, also for the empty list.
#[derive(Default)]
pub(super) struct WorkingOrder {
    slots: HashMap<ComponentPropertyKey, usize>,
    links: Vec<(usize, usize)>,
    after: HashMap<ComponentPropertyKey, usize>,
}

impl WorkingOrder {
    pub(super) fn new(keys: impl Iterator<Item = ComponentPropertyKey>) -> Self {
        let mut order = Self {
            links: vec![(0, 0)],
            ..Self::default()
        };
        for key in keys {
            order.insert(key, &InsertAnchor::End);
        }
        order
    }
    pub(super) fn contains(&self, key: &ComponentPropertyKey) -> bool {
        self.slots.contains_key(key)
    }

    pub(super) fn ordered_keys(&self) -> Option<Vec<&ComponentPropertyKey>> {
        let mut slots = vec![None; self.links.len()];
        for (key, &slot) in &self.slots {
            slots[slot] = Some(key);
        }
        let mut ordered = Vec::with_capacity(self.slots.len());
        let mut slot = self.links[0].1;
        while slot != 0 {
            ordered.push(slots.get_mut(slot)?.take()?);
            slot = self.links[slot].1;
        }
        Some(ordered)
    }
    pub(super) fn has_anchor(&self, anchor: &InsertAnchor) -> bool {
        match anchor {
            InsertAnchor::Start | InsertAnchor::End => true,
            InsertAnchor::Before(key) | InsertAnchor::After(key) => self.slots.contains_key(key),
        }
    }
    fn before(&self, anchor: &InsertAnchor) -> usize {
        match anchor {
            InsertAnchor::Start => self.links[0].1,
            InsertAnchor::End => 0,
            InsertAnchor::Before(k) => self.slots[k],
            InsertAnchor::After(k) => self.links[self.slots[k]].1,
        }
    }
    fn link(&mut self, slot: usize, right: usize) {
        let left = self.links[right].0;
        self.links[slot] = (left, right);
        self.links[left].1 = slot;
        self.links[right].0 = slot;
    }
    pub(super) fn insert(&mut self, key: ComponentPropertyKey, anchor: &InsertAnchor) {
        let slot = self.links.len();
        let mut right = self.before(anchor);
        if let InsertAnchor::After(k) = anchor
            && let Some(prev) = self.after.insert(k.clone(), slot)
        {
            right = self.links[prev].1;
        }
        self.slots.insert(key, slot);
        self.links.push((0, 0));
        self.link(slot, right);
    }
    pub(super) fn move_key(&mut self, key: &ComponentPropertyKey, anchor: &InsertAnchor) -> bool {
        let slot = self.slots[key];
        let right = self.before(anchor);
        let (prev, next) = self.links[slot];
        if right == slot || right == next {
            return false;
        }
        self.links[prev].1 = next;
        self.links[next].0 = prev;
        self.link(slot, right);
        true
    }
}
