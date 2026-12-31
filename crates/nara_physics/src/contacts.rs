use crate::ContactPair;
use nara_ecs::{Entity, Message};
use std::collections::HashMap;

/// Rank stateless hits and character supports without consulting allocation order.
/// Treat signed zero as a tie and prefer the most upward-facing support.
#[derive(Clone, Copy, Debug)]
pub struct HitRank<K> {
    pub distance: f32,
    pub quality: f32,
    pub order: K,
    pub part: u32,
}

impl<K: Ord> HitRank<K> {
    pub fn query(distance: f32, order: K) -> Self {
        Self {
            distance,
            quality: 0.,
            order,
            part: 0,
        }
    }
    pub fn by<T>(rank: impl Fn(&T) -> Self) -> impl Fn(&T, &T) -> std::cmp::Ordering {
        move |a, b| rank(a).compare(&rank(b))
    }

    pub fn compare(&self, other: &Self) -> std::cmp::Ordering {
        (self.distance + 0.)
            .total_cmp(&(other.distance + 0.))
            .then_with(|| (other.quality + 0.).total_cmp(&(self.quality + 0.)))
            .then_with(|| self.order.cmp(&other.order))
            .then_with(|| self.part.cmp(&other.part))
    }
}

/// Reconsider the backend's first hit along with all equal-distance candidates.
pub fn nearest_hit<T, K: Ord>(
    first: T,
    candidates: impl Iterator<Item = T>,
    rank: impl Fn(&T) -> HitRank<K>,
) -> T {
    candidates.fold(first, |best, candidate| {
        if rank(&candidate).compare(&rank(&best)).is_lt() {
            candidate
        } else {
            best
        }
    })
}

pub fn merge_contacts<V, K: Ord>(
    out: &mut Vec<ContactPair<V>>,
    solids: impl Iterator<Item = ContactPair<V>>,
    sensors: impl Iterator<Item = ContactPair<V>>,
    order: impl Fn(Entity) -> K,
) {
    out.extend(solids.chain(sensors));
    out.sort_unstable_by_key(|p| (order(p.a), order(p.b), p.is_sensor));
}

/// Solver forces on a fixed tick. Vectors point from `a` toward `b` in identity order.
#[derive(Message, Clone, Copy, Debug, PartialEq)]
pub struct ContactForceEvent<V: Send + Sync + 'static> {
    pub a: Entity,
    pub b: Entity,
    /// Vector sum of the forces at the pair's contact points.
    pub total_force: V,
    /// Sum of the scalar magnitudes of the contact point forces.
    pub total_force_magnitude: f32,
    pub max_force_direction: V,
    pub max_force_magnitude: f32,
}

/// Normalize all directed values together, retaining callback order within a pair.
pub fn normalize_forces<V: Send + Sync + Copy + std::ops::Neg<Output = V> + 'static, I, K: Ord>(
    out: &mut Vec<(usize, ContactForceEvent<V>, I)>,
    callbacks: impl Iterator<Item = (ContactForceEvent<V>, I)>,
    order: impl Fn(Entity) -> K,
    normal: impl Fn(&mut I) -> &mut V,
) {
    let start = out.len();
    out.extend(
        callbacks
            .enumerate()
            .map(|(index, (mut force, mut impact))| {
                if order(force.a) > order(force.b) {
                    std::mem::swap(&mut force.a, &mut force.b);
                    force.total_force = -force.total_force;
                    force.max_force_direction = -force.max_force_direction;
                    let n = normal(&mut impact);
                    *n = -*n;
                }
                (start + index, force, impact)
            }),
    );
    out.sort_unstable_by_key(|(index, force, _)| (order(force.a), order(force.b), *index));
}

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
    /// Compact new callbacks in place after any already reconstructed rebase events.
    pub fn reconstruct(&mut self, events: &mut Vec<(ContactPair<V>, bool)>, start: usize) {
        let mut write = start;
        for read in start..events.len() {
            let (pair, started) = events[read];
            if let Some(change) = self.transition(pair, started) {
                events[write] = change;
                write += 1;
            }
        }
        events.truncate(write);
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

#[test]
fn force_order_survives_appended_reversed_callbacks() {
    let mut world = nara_ecs::World::new();
    let a = world.spawn_empty().id();
    let b = world.spawn_empty().id();
    let mut out = Vec::new();
    for batch in [vec![1., 2.], vec![3., 4.]] {
        normalize_forces(
            &mut out,
            batch.into_iter().map(|v| {
                (
                    ContactForceEvent {
                        a: b,
                        b: a,
                        total_force: v,
                        total_force_magnitude: v,
                        max_force_direction: 1.,
                        max_force_magnitude: v,
                    },
                    v,
                )
            }),
            |id| id == b,
            |v| v,
        );
    }
    assert_eq!(out.len(), 4);
    for (i, (sequence, force, normal)) in out.into_iter().enumerate() {
        assert_eq!(sequence, i);
        assert_eq!((force.a, force.b), (a, b));
        assert_eq!(force.total_force, -(i as f32 + 1.));
        assert_eq!(normal, force.total_force);
    }
}
