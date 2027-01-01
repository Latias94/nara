/// Caller-assigned identity for a static collider. Authored entities can use their UUID as `u128`.
pub type StaticColliderId = u128;

/// Selects colliders from a stateless scene. By default only enabled solid colliders participate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StaticQueryFilter<'a> {
    /// Collider IDs to omit, such as the source of the shape being tested.
    pub exclude: &'a [StaticColliderId],
    /// Includes enabled sensors alongside solids.
    pub include_sensors: bool,
}

impl StaticQueryFilter<'_> {
    #[must_use]
    pub fn includes(&self, id: StaticColliderId, sensor: bool) -> bool {
        (self.include_sensors || !sensor) && !self.exclude.contains(&id)
    }
}

#[must_use]
pub fn valid_query_distance(distance: f32) -> bool {
    distance.is_finite() && distance >= 0.0
}

/// Allow roundoff in strict native bounds before testing the inclusive caller limit.
#[must_use]
pub fn contact_prediction(max_clearance: f32, scale: f32) -> f32 {
    let padding = f32::EPSILON * scale.max(max_clearance);
    (max_clearance + padding).next_up().min(f32::MAX)
}

/// The first surface hit on one collider by a world-space ray.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StaticRayHit<V> {
    pub id: StaticColliderId,
    /// Distance from the ray origin, in scene units.
    pub distance: f32,
    pub point: V,
    /// Outward unit normal of a solid or the struck side of a two-sided surface.
    pub normal: V,
}

impl<V> StaticRayHit<V> {
    /// Orders hits by distance with collider ID as the tie-breaker.
    #[must_use]
    pub fn compare(a: &Self, b: &Self) -> std::cmp::Ordering {
        (a.distance + 0.0)
            .total_cmp(&(b.distance + 0.0))
            .then_with(|| a.id.cmp(&b.id))
    }
}

/// One signed shape contact in world space, using scene units.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StaticShapeContact<V> {
    pub id: StaticColliderId,
    /// Witness on the scene collider.
    pub point: V,
    /// Witness on the query shape.
    pub query_point: V,
    /// Outward unit normal on the scene collider, pointing in the direction that separates
    /// the query shape from this contact.
    pub normal: V,
    /// Positive for separated surfaces, zero for touching, and negative for penetration.
    pub surface_clearance: f32,
    /// Magnitude of a negative clearance. Zero for touching or separated surfaces.
    pub penetration_depth: f32,
}

impl<V> StaticShapeContact<V> {
    /// Constructs a contact from the native solver's signed clearance and witnesses.
    #[must_use]
    pub fn new(id: StaticColliderId, point: V, query_point: V, normal: V, clearance: f32) -> Self {
        Self {
            id,
            point,
            query_point,
            normal,
            surface_clearance: clearance + 0.0,
            penetration_depth: if clearance < 0.0 { -clearance } else { 0.0 },
        }
    }
}

/// Results of a bounded contact query. Both lists are sorted by collider ID.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StaticShapeContacts<V> {
    /// Closest or deepest contact per collider, within the requested clearance.
    pub contacts: Vec<StaticShapeContact<V>>,
    /// Candidate collider IDs for which the solver could not determine a valid contact result.
    pub unsupported_ids: Vec<StaticColliderId>,
}

/// Per-collider reduction. One unsupported fixture permanently invalidates the collider.
#[derive(Default)]
pub struct StaticContactAccumulator<V>(
    std::collections::BTreeMap<StaticColliderId, Option<StaticShapeContact<V>>>,
);

impl<V> StaticContactAccumulator<V> {
    pub fn unsupported(&mut self, id: StaticColliderId) {
        self.0.insert(id, None);
    }

    pub fn record(
        &mut self,
        candidate: StaticShapeContact<V>,
        prefer: impl FnOnce(&StaticShapeContact<V>, &StaticShapeContact<V>) -> bool,
    ) {
        use std::collections::btree_map::Entry;
        match self.0.entry(candidate.id) {
            Entry::Vacant(entry) => {
                entry.insert(Some(candidate));
            }
            Entry::Occupied(mut entry) => {
                if let Some(prior) = entry.get_mut()
                    && prefer(&candidate, prior)
                {
                    *prior = candidate;
                }
            }
        }
    }

    pub fn finish(self) -> StaticShapeContacts<V> {
        let mut results = StaticShapeContacts {
            contacts: Vec::new(),
            unsupported_ids: Vec::new(),
        };
        for (id, slot) in self.0 {
            match slot {
                Some(contact) => results.contacts.push(contact),
                None => results.unsupported_ids.push(id),
            }
        }
        results
    }
}

#[test]
fn ray_distances_tie_at_signed_zero_and_reject_nan() {
    let hit = StaticRayHit {
        id: 1,
        distance: 0.,
        point: (),
        normal: (),
    };
    let other = StaticRayHit {
        distance: -0.,
        ..hit
    };
    assert!(StaticRayHit::compare(&hit, &other).is_eq());
    assert!(StaticRayHit::compare(&hit, &StaticRayHit { id: 2, ..other }).is_lt());
    assert!(!valid_query_distance(f32::NAN));
}
