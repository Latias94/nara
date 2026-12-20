use crate::ContactPair;
use nara_ecs::Entity;
use std::collections::HashMap;

/// Witnesses at the committed pose, in collider-local and world coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContactPoint<V> {
    pub local_a: V,
    pub local_b: V,
    pub world_a: V,
    pub world_b: V,
    /// Signed distance along the normal. Negative for penetration.
    pub distance: f32,
}

/// One active solid contact patch in identity order. A pair can have multiple patches.
#[derive(Clone, Debug, PartialEq)]
pub struct ContactManifold<V> {
    pub a: Entity,
    pub b: Entity,
    /// World-space normal from a to b.
    pub normal: V,
    pub points: Vec<ContactPoint<V>>,
}

impl<V> ContactManifold<V> {
    #[must_use]
    pub fn contact_count(&self) -> usize {
        self.points.len()
    }
}

/// Undirected lookup key. Published geometry retains its authored identity order.
#[must_use]
pub fn canonical_entity_pair(a: Entity, b: Entity) -> (Entity, Entity) {
    (a.min(b), a.max(b))
}

impl<V: std::ops::Neg<Output = V>> ContactPair<V> {
    /// Preserve the point and direct the normal from the first authored identity to the second.
    #[must_use]
    pub fn ordered_by<K: Ord>(mut self, order: impl Fn(Entity) -> K) -> Self {
        if order(self.a) > order(self.b) {
            std::mem::swap(&mut self.a, &mut self.b);
            self.normal = -self.normal;
        }
        self
    }
}

/// Stable sorting preserves same-pair CCD enter/exit order, including queued rebase events.
pub fn drain_contact_transitions<V, K: Ord>(
    transitions: &mut Vec<(ContactPair<V>, bool)>,
    order: impl Fn(Entity) -> K,
) -> std::vec::Drain<'_, (ContactPair<V>, bool)> {
    transitions.sort_by_key(|(pair, _)| (order(pair.a), order(pair.b)));
    transitions.drain(..)
}

/// Active pairs retain the entry geometry until exit, even across a rebase or a CCD substep.
#[derive(Clone, Debug, Default)]
pub struct ContactLifecycle<V>(HashMap<(Entity, Entity, bool), ContactPair<V>>);

impl<V: Copy> ContactLifecycle<V> {
    /// A repeated start is a stay. Ignore unmatched stops and keep sensors independent of solids.
    pub fn transition(
        &mut self,
        pair: ContactPair<V>,
        started: bool,
    ) -> Option<(ContactPair<V>, bool)> {
        let (a, b) = canonical_entity_pair(pair.a, pair.b);
        let key = (a, b, pair.is_sensor);
        if started {
            if let std::collections::hash_map::Entry::Vacant(slot) = self.0.entry(key) {
                slot.insert(pair);
                return Some((pair, true));
            }
            None
        } else {
            self.0.remove(&key).map(|pair| (pair, false))
        }
    }
    pub fn values(&self) -> impl Iterator<Item = &ContactPair<V>> {
        self.0.values()
    }
    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut ContactPair<V>> {
        self.0.values_mut()
    }
}

#[test]
fn repeated_starts_keep_entry_geometry_and_reversed_exits_are_idempotent() {
    let mut world = nara_ecs::World::new();
    let a = world.spawn_empty().id();
    let b = world.spawn_empty().id();
    let pair = ContactPair {
        a,
        b,
        point: 1.,
        normal: 1.,
        penetration: 0.5,
        is_sensor: false,
    };
    let stay = ContactPair {
        a: b,
        b: a,
        point: 2.,
        ..pair
    };
    let sensor = ContactPair {
        is_sensor: true,
        ..pair
    };
    let reversed = pair.ordered_by(|entity| entity == a);
    assert_eq!((reversed.a, reversed.b), (b, a));
    assert_eq!(reversed.normal, -pair.normal);
    let mut contacts = ContactLifecycle::default();
    assert_eq!(contacts.transition(pair, true), Some((pair, true)));
    assert_eq!(contacts.transition(stay, true), None);
    assert_eq!(contacts.transition(sensor, true), Some((sensor, true)));
    assert_eq!(contacts.transition(stay, false), Some((pair, false)));
    assert_eq!(contacts.transition(pair, false), None);
    assert_eq!(contacts.transition(sensor, false), Some((sensor, false)));
    assert_eq!(contacts.values().count(), 0);
}

#[test]
fn pair_order_is_symmetric_and_stays_do_not_reorder_substeps() {
    let mut world = nara_ecs::World::new();
    let mut ids: [Entity; 3] = std::array::from_fn(|_| world.spawn_empty().id());
    ids.sort_unstable();
    let [a, b, c] = ids;
    assert_eq!(canonical_entity_pair(b, a), (a, b));
    assert_eq!(canonical_entity_pair(a, b), (a, b));
    let pair = ContactPair {
        a,
        b,
        point: (),
        normal: (),
        penetration: 0.0,
        is_sensor: false,
    };
    let other = ContactPair { b: c, ..pair };
    let mut active = ContactLifecycle::default();
    let mut changes = Vec::new();
    changes.extend(active.transition(other, true));
    for started in [true, true, false, true] {
        changes.extend(active.transition(pair, started));
    }
    assert_eq!(
        drain_contact_transitions(&mut changes, |id| id).collect::<Vec<_>>(),
        [(pair, true), (pair, false), (pair, true), (other, true)]
    );
    assert!(changes.is_empty());
}
