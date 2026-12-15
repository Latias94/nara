use crate::ContactPair;
use nara_ecs::Entity;
use std::collections::HashMap;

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
        let key = (pair.a.min(pair.b), pair.a.max(pair.b), pair.is_sensor);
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
    let mut contacts = ContactLifecycle::default();
    assert_eq!(contacts.transition(pair, true), Some((pair, true)));
    assert_eq!(contacts.transition(stay, true), None);
    assert_eq!(contacts.transition(sensor, true), Some((sensor, true)));
    assert_eq!(contacts.transition(stay, false), Some((pair, false)));
    assert_eq!(contacts.transition(pair, false), None);
    assert_eq!(contacts.transition(sensor, false), Some((sensor, false)));
    assert_eq!(contacts.values().count(), 0);
}
