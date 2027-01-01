use crate::{ContactPair, RigidBodyMode};
use nara_app::FixedBytes;
use nara_ecs::{Entity, EntityHashSet, Message};
use std::collections::{BTreeMap, BTreeSet};

/// Producer responsible for maintaining a contact across simulation ticks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContactSource {
    Sensor,
    Solver,
    Kinematic,
}

pub fn contact_source(a: RigidBodyMode, b: RigidBodyMode, sensor: bool) -> Option<ContactSource> {
    use RigidBodyMode::{Dynamic, Static};
    match (a, b) {
        (Static, Static) => None,
        _ if sensor => Some(ContactSource::Sensor),
        (Dynamic, _) | (_, Dynamic) => Some(ContactSource::Solver),
        _ => Some(ContactSource::Kinematic),
    }
}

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
        (!self.distance.is_finite())
            .cmp(&(!other.distance.is_finite()))
            .then_with(|| (self.distance + 0.).total_cmp(&(other.distance + 0.)))
            .then_with(|| (!self.quality.is_finite()).cmp(&(!other.quality.is_finite())))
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

/// Prefer deeper contacts, then the lexicographically first world point. Compound
/// part iteration and native manifold visitation can both change across peers.
#[must_use]
pub fn prefer_contact<const N: usize>(
    (depth, point): (f32, [f32; N]),
    (previous_depth, previous_point): (f32, [f32; N]),
) -> bool {
    depth > previous_depth
        || (depth == previous_depth
            && point
                .iter()
                .zip(previous_point)
                .map(|(a, b)| (a + 0.0).total_cmp(&(b + 0.0)))
                .find(|order| !order.is_eq())
                .is_some_and(|order| order.is_lt()))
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

    /// Portable writers preserve raw float bits. Match FixedBytes by removing
    /// signed zeros after orienting the normal in checkpoint order.
    #[must_use]
    pub fn for_checkpoint<K: Ord>(self, order: impl Fn(Entity) -> K, zero: V) -> Self
    where
        V: Copy + std::ops::Add<Output = V>,
    {
        let mut pair = self.ordered_by(order);
        pair.normal = pair.normal + zero;
        pair.point = pair.point + zero;
        pair.penetration += 0.;
        pair
    }
}

/// Stable sorting preserves same-pair CCD enter/exit order, including queued rebase events.
pub fn drain_contact_transitions<V: Copy + std::ops::Neg<Output = V>, K: Ord>(
    transitions: &mut Vec<(ContactPair<V>, bool)>,
    order: impl Fn(Entity) -> K,
) -> std::vec::Drain<'_, (ContactPair<V>, bool)> {
    for (pair, _) in transitions.iter_mut() {
        *pair = pair.ordered_by(&order);
    }
    transitions.sort_by_key(|(pair, _)| (order(pair.a), order(pair.b)));
    transitions.drain(..)
}

/// Active pairs retain the entry geometry until exit, even across a rebase or a CCD substep.
#[derive(Clone, Debug, Default)]
pub struct ContactLifecycle<V>(BTreeMap<(Entity, Entity, bool), ContactPair<V>>);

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
            if let std::collections::btree_map::Entry::Vacant(slot) = self.0.entry(key) {
                slot.insert(pair);
                return Some((pair, true));
            }
            None
        } else {
            self.0.remove(&key).map(|pair| (pair, false))
        }
    }
    /// Retire a whole synchronization batch in one traversal. Each lifecycle
    /// record owns all of its shape references. The common event drain performs
    /// the stable identity sort once, together with any previous CCD transitions.
    pub fn retire_entities<S: Ord>(
        &mut self,
        entities: &EntityHashSet,
        shapes: &mut ActiveShapePairs<S>,
        events: &mut Vec<(ContactPair<V>, bool)>,
    ) {
        if entities.is_empty() {
            return;
        }
        self.0.retain(|key @ (a, b, _), pair| {
            if !entities.contains(a) && !entities.contains(b) {
                return true;
            }
            shapes.0.remove(key);
            events.push((*pair, false));
            false
        });
    }

    /// Compare both endpoints only after the entire edit batch has committed. A source
    /// that stayed the same keeps both the first contact and all its fixture references.
    pub fn retire_changed_sources<S: Ord>(
        &mut self,
        old_motion: &nara_ecs::EntityHashMap<RigidBodyMode>,
        endpoint: impl Fn(Entity) -> Option<(RigidBodyMode, bool)>,
        shapes: &mut ActiveShapePairs<S>,
        events: &mut Vec<(ContactPair<V>, bool)>,
    ) {
        if old_motion.is_empty() {
            return;
        }
        self.0.retain(|key @ &(a, b, sensor), pair| {
            if !old_motion.contains_key(&a) && !old_motion.contains_key(&b) {
                return true;
            }
            if let (Some((ma, sa)), Some((mb, sb))) = (endpoint(a), endpoint(b)) {
                let before = contact_source(
                    *old_motion.get(&a).unwrap_or(&ma),
                    *old_motion.get(&b).unwrap_or(&mb),
                    sensor,
                );
                if before.is_some() && before == contact_source(ma, mb, sa || sb) {
                    return true;
                }
            }
            shapes.0.remove(key);
            events.push((*pair, false));
            false
        });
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

/// Deterministic multi-shape refcounted entity contact tracker.
///
/// Tracks which shape pairs keep each canonical `(entity_lo, entity_hi, is_sensor)` contact
/// alive so compound colliders emit a single enter on `0 -> 1` and a single exit on `1 -> 0`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveShapePairs<S: Ord>(BTreeMap<(Entity, Entity, bool), BTreeSet<S>>);

/// Committed entity ordinal and authored part index, independent of native handles.
pub type ContactPartKey = (u64, u32);
pub type ContactPartGroup = ((Entity, Entity), (bool, BTreeSet<(usize, usize)>));

#[derive(Clone, Copy)]
pub enum PartMultiplicity {
    Preserve,
    Unique,
}

impl<S: Ord + Copy> ActiveShapePairs<(S, S)> {
    /// The fixed encoding uses four u64 fields followed by the sensor flag.
    pub fn encode_parts(
        &self,
        out: &mut FixedBytes<'_>,
        multiplicity: PartMultiplicity,
        part: impl Fn(S, &FixedBytes<'_>) -> Option<ContactPartKey>,
    ) {
        let mut rows = Vec::new();
        for (&(_, _, sensor), pairs) in self.iter() {
            for &(a, b) in pairs {
                let (Some(a), Some(b)) = (part(a, out), part(b, out)) else {
                    continue;
                };
                if a.0 != u64::MAX && b.0 != u64::MAX {
                    rows.push((a.min(b), a.max(b), sensor));
                }
            }
        }
        rows.sort_unstable();
        if matches!(multiplicity, PartMultiplicity::Unique) {
            rows.dedup();
        }
        out.len_prefix(rows.len());
        for ((a, i), (b, j), sensor) in rows {
            out.u64(a);
            out.u64(u64::from(i));
            out.u64(b);
            out.u64(u64::from(j));
            out.flag(sensor);
        }
    }

    /// Portable v1 groups indices by network endpoint order, preserving compound ownership.
    pub fn part_groups<K: Ord>(
        &self,
        key: impl Fn(Entity) -> K,
        part: impl Fn(&S) -> Option<(Entity, usize)>,
    ) -> Option<Vec<ContactPartGroup>> {
        let mut groups = Vec::new();
        for (&(a, b, sensor), pairs) in self.iter() {
            let (a, b) = if key(a) < key(b) { (a, b) } else { (b, a) };
            let mut indices = BTreeSet::new();
            for (x, y) in pairs {
                let (ea, ia) = part(x)?;
                let (eb, ib) = part(y)?;
                indices.insert(if (ea, eb) == (a, b) {
                    (ia, ib)
                } else if (ea, eb) == (b, a) {
                    (ib, ia)
                } else {
                    return None;
                });
            }
            groups.push(((a, b), (sensor, indices)));
        }
        groups.sort_unstable_by_key(|&((a, b), (sensor, _))| (key(a), key(b), sensor));
        Some(groups)
    }
}

impl<S: Ord> Default for ActiveShapePairs<S> {
    fn default() -> Self {
        Self(BTreeMap::new())
    }
}

impl<S: Ord> ActiveShapePairs<S> {
    /// Records an active shape pair. Returns `true` when the entity pair transitions `0 -> 1`.
    pub fn begin_pair(&mut self, a: Entity, b: Entity, is_sensor: bool, shape_pair: S) -> bool {
        let (lo, hi) = canonical_entity_pair(a, b);
        let set = self.0.entry((lo, hi, is_sensor)).or_default();
        let was_empty = set.is_empty();
        set.insert(shape_pair);
        was_empty
    }

    /// Removes a shape pair. Returns `true` when the entity pair transitions `1 -> 0`.
    pub fn end_pair(&mut self, a: Entity, b: Entity, is_sensor: bool, shape_pair: &S) -> bool {
        let (lo, hi) = canonical_entity_pair(a, b);
        let key = (lo, hi, is_sensor);
        let Some(set) = self.0.get_mut(&key) else {
            return false;
        };
        if !set.remove(shape_pair) {
            return false;
        }
        if set.is_empty() {
            self.0.remove(&key);
            true
        } else {
            false
        }
    }

    /// Replaces the entire active shape-pair set for one canonical entity pair.
    pub fn replace_pairs(&mut self, a: Entity, b: Entity, is_sensor: bool, pairs: BTreeSet<S>) {
        let (lo, hi) = canonical_entity_pair(a, b);
        let key = (lo, hi, is_sensor);
        if pairs.is_empty() {
            self.0.remove(&key);
        } else {
            self.0.insert(key, pairs);
        }
    }

    /// Removes every tracked pair involving `entity` (optionally filtered by sensor flag)
    /// and returns the closed `(entity_lo, entity_hi, is_sensor)` keys in deterministic order.
    pub fn remove_entity_pairs(
        &mut self,
        entity: Entity,
        filter_sensor: Option<bool>,
    ) -> Vec<(Entity, Entity, bool)> {
        let keys: Vec<_> = self
            .0
            .keys()
            .copied()
            .filter(|&(a, b, sensor)| {
                (a == entity || b == entity) && filter_sensor.is_none_or(|want| sensor == want)
            })
            .collect();
        for key in &keys {
            self.0.remove(key);
        }
        keys
    }

    /// Returns the active subshape pairs regardless of the caller's entity order.
    pub fn pairs(&self, a: Entity, b: Entity, is_sensor: bool) -> Option<&BTreeSet<S>> {
        let (lo, hi) = canonical_entity_pair(a, b);
        self.0.get(&(lo, hi, is_sensor))
    }

    #[must_use]
    pub fn is_active(&self, a: Entity, b: Entity, is_sensor: bool) -> bool {
        self.pairs(a, b, is_sensor).is_some()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&(Entity, Entity, bool), &BTreeSet<S>)> {
        self.0.iter()
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }

    #[must_use]
    pub fn map(&self) -> &BTreeMap<(Entity, Entity, bool), BTreeSet<S>> {
        &self.0
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// A tracked pair in checkpoint order. Native payloads remain in the adapter.
pub struct TrackedPair<T> {
    pub lo: u64,
    pub hi: u64,
    pub flipped: bool,
    pub is_sensor: bool,
    pub value: T,
}

/// Resolve both endpoints before counting. Preserve callback order within each
/// undirected pair and contact kind, even across changes in presentation order.
pub fn tracked_contact_pairs<T>(
    out: &FixedBytes<'_>,
    pairs: impl Iterator<Item = (Entity, Entity, bool, T)>,
) -> Vec<TrackedPair<T>> {
    let mut tracked: Vec<_> = pairs
        .filter_map(|(a, b, sensor, value)| {
            let (a, b) = (out.order(a), out.order(b));
            if a == u64::MAX || b == u64::MAX {
                return None;
            }
            Some(TrackedPair {
                lo: a.min(b),
                hi: a.max(b),
                flipped: a > b,
                is_sensor: sensor,
                value,
            })
        })
        .collect();
    tracked.sort_by_key(|p| (p.lo, p.hi, p.is_sensor));
    tracked
}

fn encode_contacts<V: Copy, const N: usize>(
    contacts: impl Iterator<Item = (ContactPair<V>, Option<bool>)>,
    out: &mut FixedBytes<'_>,
    to_array: impl Fn(V) -> [f32; N],
) {
    let tracked = tracked_contact_pairs(
        out,
        contacts.map(|(p, phase)| (p.a, p.b, p.is_sensor, (p, phase))),
    );
    out.len_prefix(tracked.len());
    for TrackedPair {
        lo,
        hi,
        flipped,
        value: (pair, phase),
        ..
    } in tracked
    {
        out.u64(lo);
        out.u64(hi);
        if let Some(started) = phase {
            out.flag(started);
        }
        out.flag(pair.is_sensor);
        out.floats(to_array(pair.point));
        out.floats(to_array(pair.normal).map(|n| if flipped { -n } else { n }));
        out.f32(pair.penetration);
    }
}

/// Encodes tracked transitions with stable per-pair chronology.
pub fn encode_contact_transitions<V: Copy, const N: usize>(
    transitions: &[(ContactPair<V>, bool)],
    out: &mut FixedBytes<'_>,
    to_array: impl Fn(V) -> [f32; N],
) {
    encode_contacts(
        transitions.iter().map(|&(p, on)| (p, Some(on))),
        out,
        to_array,
    );
}

/// Encodes tracked first-enter geometry in canonical checkpoint order.
pub fn encode_active_contacts<V: Copy, const N: usize>(
    contacts: &ContactLifecycle<V>,
    out: &mut FixedBytes<'_>,
    to_array: impl Fn(V) -> [f32; N],
) {
    encode_contacts(contacts.values().map(|&p| (p, None)), out, to_array);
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
        point: 0,
        normal: 0,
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

#[test]
fn active_shape_pairs_refcounts_compound_transitions_and_closes_deterministically() {
    let mut world = nara_ecs::World::new();
    let mut ids: [Entity; 3] = std::array::from_fn(|_| world.spawn_empty().id());
    ids.sort_unstable();
    let [a, b, c] = ids;
    let mut tracker = ActiveShapePairs::<(u32, u32)>::default();
    assert!(tracker.begin_pair(b, a, false, (1, 2)));
    assert!(!tracker.begin_pair(a, b, false, (1, 3)));
    assert!(tracker.begin_pair(a, b, true, (1, 2)));
    assert!(tracker.begin_pair(a, c, false, (2, 4)));
    assert!(!tracker.end_pair(a, b, false, &(1, 2)));
    assert!(tracker.is_active(b, a, false));
    assert_eq!(tracker.pairs(b, a, false), Some(&BTreeSet::from([(1, 3)])));
    assert_eq!(tracker.pairs(a, b, true), Some(&BTreeSet::from([(1, 2)])));
    assert!(tracker.end_pair(b, a, false, &(1, 3)));
    assert!(!tracker.is_active(a, b, false));
    assert!(tracker.is_active(a, b, true));

    let closed_solids = tracker.remove_entity_pairs(a, Some(false));
    assert_eq!(closed_solids, vec![(a, c, false)]);
    assert!(tracker.is_active(a, b, true));
    let closed_rest = tracker.remove_entity_pairs(a, None);
    assert_eq!(closed_rest, vec![(a, b, true)]);
    assert!(tracker.is_empty());
}

#[test]
fn canonical_contact_encoders_filter_untracked_and_normalize_direction() {
    let mut world = nara_ecs::World::new();
    let a = world.spawn_empty().id();
    let b = world.spawn_empty().id();
    let untracked = world.spawn_empty().id();
    let ordinal = |e: Entity| {
        if e == a {
            Some(0)
        } else if e == b {
            Some(1)
        } else {
            None
        }
    };
    let mut lifecycle_ab = ContactLifecycle::default();
    lifecycle_ab.transition(
        ContactPair {
            a,
            b,
            point: [1.0_f32, 2.0],
            normal: [0.0_f32, 1.0],
            penetration: 0.25,
            is_sensor: false,
        },
        true,
    );
    lifecycle_ab.transition(
        ContactPair {
            a,
            b: untracked,
            point: [0.0, 0.0],
            normal: [1.0, 0.0],
            penetration: 0.1,
            is_sensor: false,
        },
        true,
    );
    let mut lifecycle_ba = ContactLifecycle::default();
    lifecycle_ba.transition(
        ContactPair {
            a: b,
            b: a,
            point: [1.0_f32, 2.0],
            normal: [0.0_f32, -1.0],
            penetration: 0.25,
            is_sensor: false,
        },
        true,
    );
    let mut bytes_ab = FixedBytes::new(&ordinal);
    encode_active_contacts(&lifecycle_ab, &mut bytes_ab, |v| v);
    let mut bytes_ba = FixedBytes::new(&ordinal);
    encode_active_contacts(&lifecycle_ba, &mut bytes_ba, |v| v);
    assert_eq!(bytes_ab.finish(), bytes_ba.finish());
    let ab = *lifecycle_ab.values().find(|p| p.b == b).unwrap();
    let ba = *lifecycle_ba.values().next().unwrap();
    let encode = |events: &[_]| {
        let mut out = FixedBytes::new(&ordinal);
        encode_contact_transitions(events, &mut out, |v| v);
        out.try_finish().unwrap()
    };
    let canonical = encode(&[(ab, true), (ab, false)]);
    assert_eq!(canonical, encode(&[(ba, true), (ab, false)]));
    assert_ne!(canonical, encode(&[(ab, false), (ba, true)]));
}

#[test]
fn batch_retirement_closes_shared_endpoints_once_and_keeps_other_shapes() {
    let mut world = nara_ecs::World::new();
    let [a, b, c, d] = std::array::from_fn(|_| world.spawn_empty().id());
    let mut lifecycle = ContactLifecycle::default();
    let mut shapes = ActiveShapePairs::default();
    let mut events = Vec::new();
    for (a, b, is_sensor) in [(a, b, false), (b, a, true), (b, c, false), (c, d, false)] {
        let pair = ContactPair {
            a,
            b,
            point: 1,
            normal: 2,
            penetration: 0.,
            is_sensor,
        };
        lifecycle.transition(pair, true);
        shapes.begin_pair(a, b, is_sensor, 1);
        shapes.begin_pair(a, b, is_sensor, 2);
    }
    lifecycle.retire_entities(&[a, b].into_iter().collect(), &mut shapes, &mut events);
    assert_eq!(events.len(), 3);
    assert!(events.iter().all(|(p, on)| !on && p.point == 1));
    assert_eq!(lifecycle.values().count(), 1);
    assert_eq!(shapes.len(), 1);
    assert!(!shapes.end_pair(d, c, false, &1));
    assert!(shapes.end_pair(d, c, false, &2));
}

#[test]
fn swapping_motion_authority_preserves_compound_references_until_source_changes() {
    use RigidBodyMode::{Dynamic, KinematicVelocity, Static};
    let mut world = nara_ecs::World::new();
    let [a, b] = std::array::from_fn(|_| world.spawn_empty().id());
    let mut contacts = ContactLifecycle::default();
    let pair = ContactPair {
        a,
        b,
        is_sensor: false,
        point: 1,
        normal: 2,
        penetration: 0.5,
    };
    contacts.transition(pair, true).unwrap();
    let mut shapes = ActiveShapePairs::default();
    shapes.begin_pair(a, b, false, (1, 2));
    shapes.begin_pair(a, b, false, (1, 3));
    let before = [(a, Dynamic), (b, Static)].into_iter().collect();
    let mut events = Vec::new();
    contacts.retire_changed_sources(
        &before,
        |e| Some((if e == a { Static } else { Dynamic }, false)),
        &mut shapes,
        &mut events,
    );
    assert!(events.is_empty());
    assert_eq!(shapes.pairs(a, b, false).unwrap().len(), 2);
    contacts.retire_changed_sources(
        &before,
        |_| Some((KinematicVelocity, false)),
        &mut shapes,
        &mut events,
    );
    assert_eq!(events, [(pair, false)]);
    assert!(!shapes.is_active(a, b, false));
}

#[test]
fn hit_rank_orders_non_finite_distance_and_quality_strictly_last() {
    let finite = HitRank {
        distance: 5.0,
        quality: 1.0,
        order: 1u32,
        part: 0,
    };
    let neg_nan_dist = HitRank {
        distance: -f32::NAN,
        quality: 1.0,
        order: 0u32,
        part: 0,
    };
    let inf_dist = HitRank {
        distance: f32::INFINITY,
        quality: 1.0,
        order: 0u32,
        part: 0,
    };
    let nan_quality = HitRank {
        distance: 5.0,
        quality: f32::NAN,
        order: 0u32,
        part: 0,
    };
    let inf_quality = HitRank {
        distance: 5.0,
        quality: f32::INFINITY,
        order: 0u32,
        part: 0,
    };
    for invalid in [neg_nan_dist, inf_dist, nan_quality, inf_quality] {
        assert_eq!(finite.compare(&invalid), std::cmp::Ordering::Less);
        assert_eq!(invalid.compare(&finite), std::cmp::Ordering::Greater);
    }
}

#[test]
fn signed_zero_does_not_preempt_later_contact_coordinates() {
    let a = (1., [-0., 2.]);
    let b = (1., [0., 1.]);
    assert!(prefer_contact(b, a));
    assert!(!prefer_contact(a, b));
    assert!(!prefer_contact((1., [-0.]), (1., [0.])));
}
