#[cfg(feature = "rapier")]
use std::collections::HashMap;

use nara_core::Vec3;
#[cfg(feature = "rapier")]
use rapier3d::{
    math::{Pose, Vector},
    parry::{
        partitioning::{Bvh, BvhBuildStrategy},
        query::{DefaultQueryDispatcher, RayIntersection},
    },
    prelude::{
        Aabb, BoundingVolume, Collider, ColliderHandle, ColliderSet, QueryFilter, QueryPipeline,
        Ray, RigidBodySet, Shape,
    },
};

#[cfg(feature = "baryx")]
use crate::backend::baryx::BaryxStaticScene3d;
use crate::{PhysicsBackend, PhysicsPose3d};
#[cfg(feature = "rapier")]
use crate::{PhysicsError3d, query::validate_ray, scene_vector};

#[cfg(feature = "rapier")]
use super::StaticShapeContact;
use super::{
    CollisionError, StaticCollider3d, StaticColliderId, StaticQueryFilter, StaticRayHit,
    StaticShape3d, StaticShapeContacts,
};

#[allow(clippy::large_enum_variant)]
pub(crate) enum StaticSceneInner3d {
    #[cfg(feature = "rapier")]
    Rapier(RapierStaticScene3d),
    #[cfg(feature = "baryx")]
    Baryx(BaryxStaticScene3d),
}

/// An immutable query scene containing standalone static 3D colliders.
///
/// Construction packs enabled colliders into a spatial acceleration structure once. No physics
/// step or contact-pair generation runs, and every subsequent query borrows the same scene.
pub struct StaticCollisionScene {
    pub(crate) inner: StaticSceneInner3d,
}

impl StaticCollisionScene {
    /// Builds a scene from standalone colliders with IDs starting at zero in insertion order
    /// using the default compiled backend.
    ///
    /// Use [`Self::with_ids`] for identities that survive reordered inputs.
    pub fn new(
        colliders: impl IntoIterator<Item = StaticCollider3d>,
    ) -> Result<Self, CollisionError> {
        Self::with_backend(crate::backend::default_compiled_backend(), colliders)
    }

    /// Builds a static collision scene backed by `backend`.
    pub fn with_backend(
        backend: PhysicsBackend,
        colliders: impl IntoIterator<Item = StaticCollider3d>,
    ) -> Result<Self, CollisionError> {
        Self::with_ids_and_backend(
            backend,
            colliders
                .into_iter()
                .enumerate()
                .map(|(index, collider)| (index as StaticColliderId, collider)),
        )
    }

    /// Builds an immutable query scene with explicit IDs, in ascending ID order.
    ///
    /// Empty scenes are valid. Duplicate IDs, invalid poses, and invalid world AABBs are rejected.
    pub fn with_ids(
        colliders: impl IntoIterator<Item = (StaticColliderId, StaticCollider3d)>,
    ) -> Result<Self, CollisionError> {
        Self::with_ids_and_backend(crate::backend::default_compiled_backend(), colliders)
    }

    /// Builds an immutable query scene with explicit IDs on `backend`.
    pub fn with_ids_and_backend(
        backend: PhysicsBackend,
        colliders: impl IntoIterator<Item = (StaticColliderId, StaticCollider3d)>,
    ) -> Result<Self, CollisionError> {
        let mut colliders: Vec<_> = colliders.into_iter().collect();
        colliders.sort_unstable_by_key(|(id, _)| *id);
        if let Some(pair) = colliders.windows(2).find(|pair| pair[0].0 == pair[1].0) {
            return Err(CollisionError::DuplicateId(pair[0].0));
        }
        let inner = match backend {
            #[cfg(feature = "rapier")]
            PhysicsBackend::Rapier => {
                StaticSceneInner3d::Rapier(RapierStaticScene3d::build(colliders)?)
            }
            #[cfg(not(feature = "rapier"))]
            PhysicsBackend::Rapier => return Err(CollisionError::BackendUnavailable(backend)),
            #[cfg(feature = "baryx")]
            PhysicsBackend::Baryx => {
                StaticSceneInner3d::Baryx(BaryxStaticScene3d::build(colliders)?)
            }
            #[cfg(not(feature = "baryx"))]
            PhysicsBackend::Baryx => return Err(CollisionError::BackendUnavailable(backend)),
        };
        Ok(Self { inner })
    }

    /// Builds a static collision scene explicitly backed by `baryx-3d`.
    #[cfg(feature = "baryx")]
    pub fn new_baryx(
        colliders: impl IntoIterator<Item = StaticCollider3d>,
    ) -> Result<Self, CollisionError> {
        Self::with_backend(PhysicsBackend::Baryx, colliders)
    }

    /// Builds a static collision scene with explicit IDs backed by `baryx-3d`.
    #[cfg(feature = "baryx")]
    pub fn with_ids_baryx(
        colliders: impl IntoIterator<Item = (StaticColliderId, StaticCollider3d)>,
    ) -> Result<Self, CollisionError> {
        Self::with_ids_and_backend(PhysicsBackend::Baryx, colliders)
    }

    /// Returns which solver backend backs this static scene.
    #[must_use]
    pub fn backend(&self) -> PhysicsBackend {
        match &self.inner {
            #[cfg(feature = "rapier")]
            StaticSceneInner3d::Rapier(_) => PhysicsBackend::Rapier,
            #[cfg(feature = "baryx")]
            StaticSceneInner3d::Baryx(_) => PhysicsBackend::Baryx,
        }
    }

    /// Returns the number of owned colliders, including sensors and disabled colliders.
    pub fn collider_count(&self) -> usize {
        match &self.inner {
            #[cfg(feature = "rapier")]
            StaticSceneInner3d::Rapier(scene) => scene.collider_count(),
            #[cfg(feature = "baryx")]
            StaticSceneInner3d::Baryx(scene) => scene.collider_count(),
        }
    }

    /// Casts a surface ray and returns the nearest hit, breaking ties by collider ID.
    ///
    /// The direction is normalized. A ray starting inside a collider hits its exit surface if
    /// that surface is within `max_distance`. Compound colliders query their constituent surfaces.
    pub fn cast_ray(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: StaticQueryFilter<'_>,
    ) -> Result<Option<StaticRayHit<Vec3>>, CollisionError> {
        self.cast_ray_with_predicate(origin, direction, max_distance, filter, |_| true)
    }

    /// Casts a solid ray (interior origins hit at distance zero) and returns the nearest hit.
    pub fn cast_ray_solid(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: StaticQueryFilter<'_>,
    ) -> Result<Option<StaticRayHit<Vec3>>, CollisionError> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            StaticSceneInner3d::Rapier(scene) => {
                scene.cast_ray_impl(origin, direction, max_distance, filter, true, |_| true)
            }
            #[cfg(feature = "baryx")]
            StaticSceneInner3d::Baryx(scene) => {
                scene.cast_ray(origin, direction, max_distance, true, filter, |_| true)
            }
        }
    }

    /// Casts a surface ray filtered by an additional caller predicate on collider IDs.
    pub fn cast_ray_with_predicate(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: StaticQueryFilter<'_>,
        include: impl Fn(StaticColliderId) -> bool,
    ) -> Result<Option<StaticRayHit<Vec3>>, CollisionError> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            StaticSceneInner3d::Rapier(scene) => {
                scene.cast_ray_impl(origin, direction, max_distance, filter, false, include)
            }
            #[cfg(feature = "baryx")]
            StaticSceneInner3d::Baryx(scene) => {
                scene.cast_ray(origin, direction, max_distance, false, filter, include)
            }
        }
    }

    /// Returns the first surface hit for each collider, ordered by distance and then ID.
    pub fn cast_ray_all(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: StaticQueryFilter<'_>,
    ) -> Result<Vec<StaticRayHit<Vec3>>, CollisionError> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            StaticSceneInner3d::Rapier(scene) => {
                scene.cast_ray_all(origin, direction, max_distance, filter)
            }
            #[cfg(feature = "baryx")]
            StaticSceneInner3d::Baryx(scene) => {
                scene.cast_ray_all(origin, direction, max_distance, filter)
            }
        }
    }

    /// Queries one closest or deepest contact per collider, in ascending ID order.
    ///
    /// `max_clearance` limits positive surface gaps. Zero asks for touching and penetrating
    /// pairs. Trimeshes and heightfields are tested as surfaces, not filled volumes. Each solver
    /// result that cannot establish a contact or separation is recorded by ID in `unsupported_ids`.
    pub fn shape_contacts(
        &self,
        shape: &StaticShape3d,
        pose: PhysicsPose3d,
        max_clearance: f32,
        filter: StaticQueryFilter<'_>,
    ) -> Result<StaticShapeContacts<Vec3>, CollisionError> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            StaticSceneInner3d::Rapier(scene) => {
                scene.shape_contacts(shape.rapier_shape().as_ref(), pose, max_clearance, filter)
            }
            #[cfg(feature = "baryx")]
            StaticSceneInner3d::Baryx(scene) => {
                scene.shape_contacts(shape, pose, max_clearance, filter)
            }
        }
    }

    /// Tests whether `shape` placed at `pose` intersects any collider matching `filter`.
    pub fn overlaps_shape(
        &self,
        shape: &StaticShape3d,
        pose: PhysicsPose3d,
        filter: StaticQueryFilter<'_>,
    ) -> Result<bool, CollisionError> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            StaticSceneInner3d::Rapier(scene) => {
                crate::collider::validate_shape_pose(shape.rapier_shape(), &pose.native()?)?;
                scene.overlaps_shape(shape.rapier_shape().as_ref(), pose, filter)
            }
            #[cfg(feature = "baryx")]
            StaticSceneInner3d::Baryx(scene) => scene.overlaps_shape(shape, pose, filter),
        }
    }
}

#[cfg(feature = "rapier")]
pub(crate) struct RapierStaticScene3d {
    colliders: ColliderSet,
    ids: HashMap<ColliderHandle, StaticColliderId>,
    bodies: RigidBodySet,
    bvh: Bvh,
}

#[cfg(feature = "rapier")]
impl RapierStaticScene3d {
    fn build(
        colliders: impl IntoIterator<Item = (StaticColliderId, StaticCollider3d)>,
    ) -> Result<Self, CollisionError> {
        let mut native = ColliderSet::new();
        let mut ids = HashMap::new();
        let mut leaves = Vec::new();
        // Enabled colliders occupy consecutive slots first, matching `from_leaves` indices.
        let mut disabled = Vec::new();
        for (id, collider) in colliders {
            let collider = collider.to_rapier_collider()?;
            if collider.parent().is_some() {
                return Err(CollisionError::AttachedCollider);
            }
            if !valid_pose(collider.position()) {
                return Err(PhysicsError3d::InvalidPose.into());
            }
            let bounds = collider.compute_aabb();
            if !finite_bounds(&bounds) {
                return Err(PhysicsError3d::InvalidCollider.into());
            }
            if collider.is_enabled() {
                let handle = native.insert(collider);
                ids.insert(handle, id);
                leaves.push(bounds);
            } else {
                disabled.push(collider);
            }
        }
        let bvh = Bvh::from_leaves(BvhBuildStrategy::Binned, &leaves);
        for collider in disabled {
            native.insert(collider);
        }
        Ok(Self {
            colliders: native,
            ids,
            bodies: RigidBodySet::new(),
            bvh,
        })
    }

    fn collider_count(&self) -> usize {
        self.colliders.len()
    }

    fn queries<'a>(&'a self, filter: QueryFilter<'a>) -> QueryPipeline<'a> {
        QueryPipeline {
            dispatcher: &DefaultQueryDispatcher,
            bvh: &self.bvh,
            bodies: &self.bodies,
            colliders: &self.colliders,
            filter,
        }
    }

    fn cast_ray_impl(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: StaticQueryFilter<'_>,
        solid: bool,
        include: impl Fn(StaticColliderId) -> bool,
    ) -> Result<Option<StaticRayHit<Vec3>>, CollisionError> {
        let ray = validate_ray(origin, direction, max_distance)?;
        let max_toi = max_distance.next_up().min(f32::MAX);
        self.with_static_queries(filter, |query| {
            query
                .intersect_ray(ray, max_toi, solid)
                .filter(|(handle, _, hit)| {
                    include(self.ids[handle]) && (0.0..=max_distance).contains(&hit.time_of_impact)
                })
                .try_fold(None, |nearest, (handle, collider, hit)| {
                    let hit = self.ray_hit(handle, collider, &ray, hit, solid)?;
                    Ok(Some(
                        nearest
                            .filter(|prior| !StaticRayHit::compare(prior, &hit).is_gt())
                            .unwrap_or(hit),
                    ))
                })
        })
    }

    fn cast_ray_all(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: StaticQueryFilter<'_>,
    ) -> Result<Vec<StaticRayHit<Vec3>>, CollisionError> {
        let ray = validate_ray(origin, direction, max_distance)?;
        let max_toi = max_distance.next_up().min(f32::MAX);
        let mut hits = self.with_static_queries(filter, |query| {
            query
                .intersect_ray(ray, max_toi, false)
                .filter(|(_, _, hit)| (0.0..=max_distance).contains(&hit.time_of_impact))
                .map(|(handle, collider, hit)| self.ray_hit(handle, collider, &ray, hit, false))
                .collect::<Result<Vec<_>, _>>()
        })?;
        hits.sort_unstable_by(StaticRayHit::compare);
        Ok(hits)
    }

    fn shape_contacts(
        &self,
        shape: &dyn Shape,
        pose: PhysicsPose3d,
        max_clearance: f32,
        filter: StaticQueryFilter<'_>,
    ) -> Result<StaticShapeContacts<Vec3>, CollisionError> {
        if !nara_physics::valid_query_distance(max_clearance) {
            return Err(CollisionError::InvalidClearance);
        }
        let pose = pose.native()?;
        if !valid_pose(&pose) {
            return Err(PhysicsError3d::InvalidPose.into());
        }
        let bounds = shape.compute_aabb(&pose);
        let size = bounds.extents().max_element();
        if !finite_bounds(&bounds) || size <= 0.0 {
            return Err(PhysicsError3d::InvalidCollider.into());
        }
        let search_bounds = bounds.loosened(max_clearance);
        if !finite_bounds(&search_bounds) {
            return Err(CollisionError::InvalidClearance);
        }

        let query_supported = supports_contacts(shape);
        let mut results = StaticShapeContacts::default();
        self.with_static_queries(filter, |query| {
            for (handle, collider) in query.intersect_aabb_conservative(search_bounds) {
                let id = self.ids[&handle];
                let collider_bounds = collider.compute_aabb();
                if !collider_bounds.intersects(&search_bounds) {
                    continue;
                }
                if !query_supported {
                    results.unsupported_ids.push(id);
                    continue;
                }
                let scale = size.max(collider_bounds.extents().max_element());
                let prediction = nara_physics::contact_prediction(max_clearance, scale);
                match shape_contact(&query, collider, shape, &pose, prediction, id) {
                    Ok(Some(contact)) if contact.surface_clearance <= max_clearance => {
                        results.contacts.push(contact);
                    }
                    Ok(_) => {}
                    Err(()) => results.unsupported_ids.push(id),
                }
            }
        });
        results.contacts.sort_unstable_by_key(|contact| contact.id);
        results.unsupported_ids.sort_unstable();
        Ok(results)
    }

    fn overlaps_shape(
        &self,
        shape: &dyn Shape,
        pose: PhysicsPose3d,
        filter: StaticQueryFilter<'_>,
    ) -> Result<bool, CollisionError> {
        let pose = pose.native()?;
        Ok(self.with_static_queries(filter, |query| {
            query.intersect_shape(pose, shape).next().is_some()
        }))
    }

    fn ray_hit(
        &self,
        handle: ColliderHandle,
        collider: &Collider,
        ray: &Ray,
        hit: RayIntersection,
        solid: bool,
    ) -> Result<StaticRayHit<Vec3>, CollisionError> {
        let id = self.ids[&handle];
        let point = ray.point_at(hit.time_of_impact);
        let normal = if solid && hit.time_of_impact == 0.0 {
            Some(-ray.dir)
        } else {
            surface_normal(collider, ray, hit)
        }
        .filter(|_| point.is_finite())
        .ok_or(CollisionError::InvalidRayHit(id))?;
        Ok(StaticRayHit {
            id,
            distance: hit.time_of_impact + 0.0,
            point: scene_vector(point),
            normal: scene_vector(normal),
        })
    }

    fn with_static_queries<T>(
        &self,
        filter: StaticQueryFilter<'_>,
        run: impl FnOnce(QueryPipeline<'_>) -> T,
    ) -> T {
        let include =
            |handle, collider: &Collider| filter.includes(self.ids[&handle], collider.is_sensor());
        run(self.queries(QueryFilter::default().predicate(&include)))
    }
}

#[cfg(feature = "rapier")]
fn valid_pose(pose: &Pose) -> bool {
    pose.translation.is_finite() && pose.rotation.is_normalized()
}

#[cfg(feature = "rapier")]
fn finite_bounds(bounds: &Aabb) -> bool {
    let extents = bounds.extents();
    bounds.mins.is_finite()
        && bounds.maxs.is_finite()
        && extents.is_finite()
        && extents.min_element() >= 0.0
}

/// Native composite dispatch can swallow an unsupported part and return no hit.
#[cfg(feature = "rapier")]
fn supports_contacts(shape: &dyn Shape) -> bool {
    if let Some(compound) = shape.as_compound() {
        return compound
            .shapes()
            .iter()
            .all(|(_, part)| supports_contacts(part.as_ref()));
    }
    shape.as_support_map().is_some()
        || shape.as_polyline().is_some()
        || shape.as_trimesh().is_some()
        || shape.as_heightfield().is_some()
}

#[cfg(feature = "rapier")]
fn shape_contact(
    query: &QueryPipeline<'_>,
    collider: &Collider,
    shape: &dyn Shape,
    pose: &Pose,
    prediction: f32,
    id: StaticColliderId,
) -> Result<Option<StaticShapeContact<Vec3>>, ()> {
    let relative = collider.position().inv_mul(pose);
    if !relative.translation.length_squared().is_finite() || !supports_contacts(collider.shape()) {
        return Err(());
    }
    let contact = query
        .dispatcher
        .contact(&relative, collider.shape(), shape, prediction)
        .map_err(|_| ())?;
    let Some(mut contact) = contact else {
        let intersection = query
            .dispatcher
            .intersection_test(&relative, collider.shape(), shape)
            .map_err(|_| ())?;
        return if intersection.intersecting {
            Err(())
        } else {
            Ok(None)
        };
    };
    contact.transform_by_mut(collider.position(), pose);
    if !contact.dist.is_finite() || !contact.point1.is_finite() || !contact.point2.is_finite() {
        return Err(());
    }
    let normal = contact.normal1.try_normalize().ok_or(())?;
    Ok(Some(StaticShapeContact::new(
        id,
        scene_vector(contact.point1),
        scene_vector(contact.point2),
        scene_vector(normal),
        contact.dist,
    )))
}

/// Uses the struck support plane to orient convex surface normals, even for rays from inside.
#[cfg(feature = "rapier")]
fn surface_normal(collider: &Collider, ray: &Ray, hit: RayIntersection) -> Option<Vector> {
    let normal = hit.normal.try_normalize()?;
    let mut shape = collider.shape();
    let mut pose = *collider.position();
    if let Some(compound) = shape.as_compound() {
        let (part_pose, part) = compound.shapes().get(hit.subshape as usize)?;
        pose *= *part_pose;
        shape = part.as_ref();
    }
    if let Some(support) = shape.as_support_map()
        && shape.as_segment().is_none()
        && shape.as_triangle().is_none()
    {
        let inverse_rotation = pose.rotation.inverse();
        let axis = inverse_rotation * normal;
        let point = pose.inverse_transform_point(ray.origin)
            + (inverse_rotation * ray.dir) * hit.time_of_impact;
        let positive = (support.local_support_point(axis) - point).dot(axis);
        let negative = (point - support.local_support_point(-axis)).dot(axis);
        if !positive.is_finite() || !negative.is_finite() {
            return None;
        }
        return Some(if negative < positive { -normal } else { normal });
    }
    Some(if normal.dot(ray.dir) > 0.0 {
        -normal
    } else {
        normal
    })
}
