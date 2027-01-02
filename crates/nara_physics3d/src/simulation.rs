use nara_core::{Mat3, Vec3};
use nara_ecs::{Entity, EntityHashSet, Resource, bevy_ecs::change_detection::Tick};
use nara_physics::{ContactManifold, ContactPair, PhysicsProvenance};
use nara_scene::EntityOrderKey;

#[cfg(all(test, feature = "rapier"))]
use crate::backend::rapier::RapierWorld3d;
use crate::{
    Collider3d, ColliderOffset3d, CompoundCollider3d, LockedAxes3d, MassProperties3d,
    PhysicsBackend, PhysicsError3d, PhysicsPose3d, PhysicsQueryFilter3d, RigidBody3d,
    backend::WorldInner3d,
};

mod areas;
mod bodies;
mod checkpoint;
mod dirty;
#[cfg(feature = "rapier")]
mod events;
mod hierarchy;
mod interpolation;
mod origin;
mod static_queries;
mod stepping;
#[cfg(test)]
mod tests;

pub(crate) use areas::AreaInputs;
#[cfg(feature = "rapier")]
pub(crate) use areas::AreaState;
#[cfg(feature = "baryx")]
pub(crate) use areas::{AreaEffectResolver, AreaEffectTracker, BodyForces};
#[cfg(feature = "baryx")]
pub(crate) use bodies::BodyInputItem;
pub(crate) use bodies::{BodyFilter, BodyInput};
pub use checkpoint::PhysicsCheckpoint3d;
pub(crate) use dirty::{DirtyBodies, collect_body_edits, register_structural_edits};
#[cfg(feature = "rapier")]
pub(crate) use events::RapierEvents;
pub(crate) use hierarchy::{HierarchyPosition, SpatialAncestors, composed_pose, spatial_ancestors};
pub(crate) use interpolation::{
    PreviousPhysicsPose3d, interpolate_physics_transforms, restore_physics_transforms,
};
pub(crate) use origin::{OriginShift, RebaseInputs, rebase_physics};
pub(crate) use stepping::{
    BodyMirror, BodyOutput, ConsumedInputs, step_physics, write_back_dynamic_state,
};

// Keep the solver's runtime fallback in ECS index order, including slot reuse.
pub(crate) fn registration_order(key: EntityOrderKey) -> (Option<u32>, EntityOrderKey) {
    let index = match key {
        EntityOrderKey::Authored(_) => None,
        EntityOrderKey::Runtime(entity) => Some(entity.index_u32()),
    };
    (index, key)
}

/// The latest committed fixed-step physics state.
///
/// By default ECS changes become queryable when the next [`crate::Physics3dSet::Step`] completes. Queries
/// before the first step see only colliders published by [Self::sync_static_queries].
#[derive(Resource, Default)]
#[require(nara_app::FixedCheckpointRequirement("PhysicsWorld3d (nara_net/physics-3d)"))]
pub struct PhysicsWorld3d {
    pub(crate) inner: WorldInner3d,
}

/// Current-step ECS inputs for computing a dynamic body's exact world-space mass properties
/// directly through the active physics backend's shape, offset, compound, and inertia rules.
#[derive(Clone, Copy, Debug)]
pub struct BodyMassInput3d<'a> {
    pub body: RigidBody3d,
    pub pose: PhysicsPose3d,
    pub collider: Option<&'a Collider3d>,
    pub compound: Option<&'a CompoundCollider3d>,
    pub collider_offset: Option<ColliderOffset3d>,
    pub mass: Option<MassProperties3d>,
    pub locked_axes: Option<LockedAxes3d>,
}

/// Committed world-space mass, effective inverse mass, effective inverse inertia, and center of
/// mass of a body from the last completed step.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BodyMassProperties3d {
    /// Total mass in kg (`0.0` for static or kinematic bodies).
    pub mass: f32,
    /// Per-axis effective inverse mass in world space (`0.0` on locked translation axes).
    pub effective_inv_mass: Vec3,
    /// Effective world-space inverse inertia tensor (`0.0` on locked rotation axes).
    pub effective_world_inv_inertia: Mat3,
    /// World-space center of mass.
    pub center_of_mass: Vec3,
}

/// The shape, world pose, and body type of a collider from the last completed step.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColliderGeometry3d<'a> {
    pub entity: Entity,
    /// Zero for a single-shape collider, or the index in the authored compound.
    pub part_index: usize,
    pub body: RigidBody3d,
    pub shape: &'a Collider3d,
    pub pose: PhysicsPose3d,
    pub sensor: bool,
}

/// Committed compound geometry, including the collider offset and the body's world pose.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CompoundColliderGeometry3d<'a> {
    pub entity: Entity,
    pub pose: PhysicsPose3d,
    pub sensor: bool,
    pub parts: &'a [(PhysicsPose3d, Collider3d)],
}

impl PhysicsWorld3d {
    /// Creates an empty world using the default compiled backend (`rapier` when enabled,
    /// otherwise `baryx`).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates an empty world backed by `backend`, returning [`PhysicsError3d::BackendUnavailable`]
    /// if that backend feature is not compiled into `nara_physics3d`.
    pub fn try_with_backend(backend: PhysicsBackend) -> Result<Self, PhysicsError3d> {
        Ok(Self {
            inner: WorldInner3d::try_new(backend)?,
        })
    }

    /// Creates an empty world backed by `backend`.
    ///
    /// Prefer [`Self::try_with_backend`] when selecting a backend dynamically in builds where only
    /// one backend feature may be enabled.
    #[must_use]
    pub fn with_backend(backend: PhysicsBackend) -> Self {
        Self {
            inner: WorldInner3d::new(backend),
        }
    }

    /// Creates an empty world explicitly backed by `rapier3d`.
    #[cfg(feature = "rapier")]
    #[must_use]
    pub fn new_rapier() -> Self {
        Self::with_backend(PhysicsBackend::Rapier)
    }

    /// Creates an empty world explicitly backed by `baryx-3d`.
    #[cfg(feature = "baryx")]
    #[must_use]
    pub fn new_baryx() -> Self {
        Self::with_backend(PhysicsBackend::Baryx)
    }

    /// Returns which solver backend backs this world.
    #[must_use]
    pub fn backend(&self) -> PhysicsBackend {
        self.inner.backend()
    }

    /// Returns deterministic provenance describing the active solver backend.
    #[must_use]
    pub fn provenance(&self) -> PhysicsProvenance {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(_) => crate::RAPIER_PHYSICS_PROVENANCE,
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(_) => crate::BARYX_PHYSICS_PROVENANCE,
        }
    }

    /// Returns the deterministic 32-byte `baryx-3d` state digest when backed by Baryx.
    #[cfg(feature = "baryx")]
    #[must_use]
    pub fn baryx_state_digest(&self) -> Option<[u8; 32]> {
        match &self.inner {
            WorldInner3d::Baryx(world) => world.state_digest().ok(),
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(_) => None,
        }
    }

    /// Encodes the deterministic `BARYXWLD` binary snapshot when backed by Baryx.
    #[cfg(feature = "baryx")]
    #[must_use]
    pub fn encode_baryx_binary_state(&self) -> Option<Vec<u8>> {
        match &self.inner {
            WorldInner3d::Baryx(world) => world.encode_binary_state().ok(),
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(_) => None,
        }
    }

    /// The default is `(0, -9.81, 0)` scene units per second squared.
    #[must_use]
    pub fn gravity(&self) -> Vec3 {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world.gravity(),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.gravity(),
        }
    }

    /// Sets finite gravity for the next tick and wakes sleeping bodies when it changes.
    pub fn set_gravity(&mut self, gravity: Vec3) -> Result<(), PhysicsError3d> {
        match &mut self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world.set_gravity(gravity),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.set_gravity(gravity),
        }
    }

    /// Why the last step rejected a body or area input. Repairing its ECS inputs admits it on a later tick.
    #[must_use]
    pub fn body_error(&self, entity: Entity) -> Option<PhysicsError3d> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world.body_error(entity),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.body_error(entity),
        }
    }

    /// Why the last step excluded the joint on this entity.
    #[must_use]
    pub fn joint_error(&self, entity: Entity) -> Option<PhysicsError3d> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world.joint_error(entity),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.joint_error(entity),
        }
    }

    /// Whether this entity's joint is present after the last step.
    #[must_use]
    pub fn contains_joint(&self, entity: Entity) -> bool {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world.contains_joint(entity),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.contains_joint(entity),
        }
    }

    /// The last committed world pose of a registered body, including collider-only entities.
    #[must_use]
    pub fn body_pose(&self, entity: Entity) -> Option<PhysicsPose3d> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world.body_pose(entity),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.body_pose(entity),
        }
    }

    /// Committed world-space mass properties of a registered body from the last completed step.
    #[must_use]
    pub fn body_mass_properties(&self, entity: Entity) -> Option<BodyMassProperties3d> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world.body_mass_properties(entity),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.body_mass_properties(entity),
        }
    }

    /// Computes exact world-space mass properties for a dynamic body from its current-step ECS
    /// inputs (including collider offset, compound shapes, mass overrides, locked axes, and
    /// rigid pose) using the active backend's exact inertia calculation.
    #[must_use]
    pub fn compute_body_mass_properties(
        &self,
        input: BodyMassInput3d<'_>,
    ) -> Option<BodyMassProperties3d> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(_) => crate::backend::rapier::compute_body_mass_properties(input),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(_) => crate::backend::baryx::compute_body_mass_properties(input),
        }
    }

    /// Iterates committed single-shape colliders, including sensors.
    /// See [`Self::compound_colliders`] for compound geometry.
    pub fn colliders(&self) -> impl Iterator<Item = ColliderGeometry3d<'_>> + '_ {
        let items = match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world.colliders(),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.colliders(),
        };
        items.into_iter()
    }

    /// Iterates solid, committed static geometry in `(entity, part_index)` order.
    /// Compound parts include both the committed collider pose and their local pose.
    pub fn static_geometry(&self) -> impl Iterator<Item = ColliderGeometry3d<'_>> + '_ {
        let items = match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world.static_geometry(),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.static_geometry(),
        };
        items.into_iter()
    }

    /// Iterates committed compound colliders, including sensors.
    pub fn compound_colliders(&self) -> impl Iterator<Item = CompoundColliderGeometry3d<'_>> + '_ {
        let items = match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world.compound_colliders(),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.compound_colliders(),
        };
        items.into_iter()
    }

    /// Enable per-contact Coulomb friction for fully accumulated tangent telemetry.
    /// Select before the first step.
    pub fn enable_per_contact_friction(&mut self) {
        match &mut self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world.enable_per_contact_friction(),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.enable_per_contact_friction(),
        }
    }

    /// Active non-sensor patches for this unordered pair at the last committed fixed step.
    /// Reads the checkpointed solver state, including sleeping contacts.
    pub fn contact_manifolds(&self, first: Entity, second: Entity) -> Vec<ContactManifold<Vec3>> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world.contact_manifolds(first, second),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.contact_manifolds(first, second),
        }
    }

    /// Returns active solid contacts and sensor overlaps in identity order.
    pub fn contacts_with(&self, entity: Entity) -> Vec<ContactPair<Vec3>> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world.contacts_with(entity),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.contacts_with(entity),
        }
    }

    pub(crate) fn entity_order(&self, entity: Entity) -> EntityOrderKey {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world.entity_order(entity),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.entity_order(entity),
        }
    }

    pub(crate) fn record_character_target(
        &mut self,
        entity: Entity,
        base: PhysicsPose3d,
        target: PhysicsPose3d,
    ) {
        match &mut self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world.record_character_target(entity, base, target),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.record_character_target(entity, base, target),
        }
    }

    pub(crate) fn retain_posture_residuals(&mut self, mut keep: impl FnMut(Entity) -> bool) {
        match &mut self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world.posture_residuals.retain(|&e, _| keep(e)),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.retain_posture_residuals(&mut keep),
        }
    }

    pub(crate) fn remove_posture_residual(&mut self, entity: Entity) {
        match &mut self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => {
                world.posture_residuals.remove(&entity);
            }
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.remove_posture_residual(entity),
        }
    }

    pub(crate) fn posture_residual(&self, entity: Entity) -> [f64; 3] {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world
                .posture_residuals
                .get(&entity)
                .copied()
                .unwrap_or([0.0; 3]),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.posture_residual(entity),
        }
    }

    pub(crate) fn insert_posture_residual(&mut self, entity: Entity, residual: [f64; 3]) {
        match &mut self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => {
                world.posture_residuals.insert(entity, residual);
            }
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.set_posture_residual(entity, residual),
        }
    }

    pub(crate) fn posture_blocked(
        &self,
        entity: Entity,
        collider: &Collider3d,
        origin: PhysicsPose3d,
        travel: Vec3,
        filter: PhysicsQueryFilter3d,
        include: impl Fn(Entity) -> bool,
    ) -> Result<bool, PhysicsError3d> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => {
                world.posture_blocked(entity, collider, origin, travel, filter, include)
            }
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => {
                world.posture_blocked(entity, collider, origin, travel, filter, include)
            }
        }
    }

    pub(crate) fn set_posture_pose(
        &mut self,
        entity: Entity,
        new_base: PhysicsPose3d,
    ) -> Result<(), PhysicsError3d> {
        match &mut self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world.set_posture_pose(entity, new_base),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.set_posture_pose(entity, new_base),
        }
    }

    pub(crate) fn is_initialized(&self) -> bool {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world.initialized,
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.is_initialized(),
        }
    }

    pub(crate) fn needs_reconcile_ecs(&self) -> bool {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world.reconcile_ecs,
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.needs_reconcile_ecs(),
        }
    }

    pub(crate) fn body_transform_written(&self, entity: Entity) -> Option<Option<Tick>> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world
                .bodies
                .get(&entity)
                .map(|entry| entry.transform_written),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.body_transform_written(entity),
        }
    }

    pub(crate) fn body_velocity_written(&self, entity: Entity) -> Option<Option<Tick>> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world
                .bodies
                .get(&entity)
                .map(|entry| entry.velocity_written),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.body_velocity_written(entity),
        }
    }

    pub(crate) fn body_sleeping_written(&self, entity: Entity) -> Option<Option<Tick>> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world
                .bodies
                .get(&entity)
                .map(|entry| entry.sleeping_written),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.body_sleeping_written(entity),
        }
    }

    pub(crate) fn body_is_dynamic(&self, entity: Entity) -> Option<bool> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world
                .bodies
                .get(&entity)
                .map(|entry| world.native.bodies[entry.handle].is_dynamic()),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.body_is_dynamic(entity),
        }
    }

    pub(crate) fn extend_registered_entities(&self, dirty: &mut EntityHashSet) {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => {
                dirty.extend(world.bodies.keys().copied());
                dirty.extend(world.errors.keys().copied());
            }
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.extend_registered_entities(dirty),
        }
    }

    #[cfg(test)]
    pub(crate) fn rebase_order(&self) -> Vec<Entity> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world.rebase_order(),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.rebase_order(),
        }
    }

    #[cfg(test)]
    pub(crate) fn rehash_bodies_for_test(&mut self) {
        match &mut self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => {
                let original = std::mem::take(&mut world.bodies);
                world.bodies.reserve(128);
                world.bodies.extend(original);
            }
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.rehash_bodies_for_test(),
        }
    }

    #[cfg(test)]
    pub(crate) fn bodies_synced_last_tick(&self) -> usize {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world.bodies_synced_last_tick,
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.bodies_synced_last_tick(),
        }
    }

    #[cfg(test)]
    pub(crate) fn bodies_written_back_last_tick(&self) -> usize {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world.bodies_written_back_last_tick,
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.bodies_written_back_last_tick(),
        }
    }

    #[cfg(test)]
    pub(crate) fn body_rows_scanned_last_tick(&self) -> usize {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world.body_rows_scanned_last_tick,
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.body_rows_scanned_last_tick(),
        }
    }

    #[cfg(all(test, feature = "rapier"))]
    pub(crate) fn as_rapier(&self) -> &RapierWorld3d {
        match &self.inner {
            WorldInner3d::Rapier(world) => world,
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(_) => panic!("expected Rapier backend"),
        }
    }

    #[cfg(all(test, feature = "rapier"))]
    pub(crate) fn as_rapier_mut(&mut self) -> &mut RapierWorld3d {
        match &mut self.inner {
            WorldInner3d::Rapier(world) => world,
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(_) => panic!("expected Rapier backend"),
        }
    }
}

#[derive(Clone)]
/// Collider definition in the committed solver, which can lag a pending ECS edit.
pub enum ColliderSpec {
    Primitive(Collider3d),
    Compound(CompoundCollider3d),
}

impl PhysicsWorld3d {
    /// Opt a committed static compound into sphere seam filtering after each replacement.
    pub fn enable_compound_seams(&mut self, entity: Entity) {
        match &mut self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world.enable_compound_seams(entity),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(_) => {
                let _ = entity;
            }
        }
    }
}

pub(crate) fn static_geometry(
    mut colliders: Vec<(Entity, &ColliderSpec, PhysicsPose3d)>,
    order: impl Fn(Entity) -> EntityOrderKey,
) -> Vec<ColliderGeometry3d<'_>> {
    colliders.sort_unstable_by_key(|&(entity, _, _)| (order(entity), entity));
    colliders
        .into_iter()
        .flat_map(|(entity, spec, pose)| {
            let (primitive, parts) = match spec {
                ColliderSpec::Primitive(shape) => (Some(shape), &[][..]),
                ColliderSpec::Compound(compound) => (None, compound.parts()),
            };
            primitive
                .into_iter()
                .map(move |shape| ColliderGeometry3d {
                    entity,
                    part_index: 0,
                    body: RigidBody3d::Static,
                    shape,
                    pose,
                    sensor: false,
                })
                .chain(
                    parts
                        .iter()
                        .enumerate()
                        .map(move |(part_index, (local, shape))| ColliderGeometry3d {
                            entity,
                            part_index,
                            body: RigidBody3d::Static,
                            shape,
                            pose: PhysicsPose3d::new(
                                pose.translation + pose.rotation * local.translation,
                                pose.rotation * crate::normalize_rotation(local.rotation),
                            ),
                            sensor: false,
                        }),
                )
        })
        .collect()
}
