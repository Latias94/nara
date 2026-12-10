use std::collections::HashMap;

use bevy_ecs::{
    change_detection::{DetectChanges, Ref, Tick},
    entity::{EntityHashMap, EntityHashSet},
    entity_disabling::DefaultQueryFilters,
    error::warn,
    prelude::{Commands, Entity, Has, Local, Or, Query, Res, ResMut, Resource, With},
    query::{FilteredAccess, QueryData},
    system::{QueryParamBuilder, SystemParamBuilder},
    world::EntityWorldMut,
};
use nara_app::{FixedTime, SpatialDiscontinuity};
use nara_core::{Mat3, Quat, Vec3};
use nara_physics::{PhysicsInterpolation, PhysicsInterpolationSettings};
use nara_scene::{
    components::MeshCollider3d,
    spatial::{ChildOf, GlobalTransform3d, Transform3d},
};
use rapier3d::math::Pose;
use rapier3d::prelude::{
    ActiveCollisionTypes, ActiveEvents, ColliderBuilder, ColliderHandle, ColliderSet,
    InteractionGroups, PhysicsWorld, RigidBodyBuilder, RigidBodyHandle, RigidBodyType, SharedShape,
};

use crate::{
    Ccd3d, Collider3d, ColliderOffset3d, CollisionGroups3d, CompoundCollider3d, ExternalImpulse3d,
    ExternalImpulseAtPoint3d, MassProperties3d, PhysicsError, PhysicsMaterial3d, PhysicsPose3d,
    RigidBody3d, Sensor3d, Sleeping3d, StepForce3d, Teleport3d, Velocity3d,
    collider::{collider_from_mesh, validate_shape_pose},
    dynamics::{ConsumedImpulses, DynamicsInput},
    joint::{JointInputs, JointState},
    native_vector, normalize_rotation, scene_vector,
    vehicle::{VehicleInputs, VehicleStep, refresh_vehicle_queries},
};

mod dirty;

use dirty::DirtyBodies;
pub(crate) use dirty::{collect_body_edits, register_structural_edits};

mod areas;
mod events;

use areas::{AreaInputs, AreaState};
mod interpolation;
mod origin;
pub(crate) use origin::rebase_physics;

pub(crate) use events::advance_contact_events;
pub use events::{ContactEvent3d, ContactForceEvent3d, ContactPair3d};
use events::{ContactMessages, RapierEvents};
use interpolation::PreviousPhysicsPose3d;
pub(crate) use interpolation::{interpolate_physics_transforms, restore_physics_transforms};

/// The latest committed fixed-step physics state.
///
/// ECS changes become queryable when the next [`crate::Physics3dSet::Step`] completes. Queries
/// before the first step see an empty world.
#[derive(Resource, Default)]
pub struct PhysicsWorld3d {
    pub(super) native: PhysicsWorld,
    areas: AreaState,
    bodies: EntityHashMap<BodyEntry>,
    collider_entities: HashMap<ColliderHandle, Entity>,
    active_contacts: HashMap<(Entity, Entity, bool), ContactPair3d>,
    removed_colliders: Vec<ColliderHandle>,
    visual_bodies: Vec<Entity>,
    moving_bodies: Vec<Entity>,
    errors: EntityHashMap<PhysicsError>,
    joints: JointState,
    initialized: bool,
    awake: Vec<Entity>,
    velocity_kinematics: EntityHashSet,
    writeback: Vec<Entity>,
    written: Vec<Entity>,
    #[cfg(test)]
    bodies_synced_last_tick: usize,
    #[cfg(test)]
    bodies_written_back_last_tick: usize,
    #[cfg(test)]
    body_rows_scanned_last_tick: usize,
}

/// The shape, world pose, and body type of a collider from the last completed step.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColliderGeometry3d<'a> {
    pub entity: Entity,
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
    /// The default is `(0, -9.81, 0)` scene units per second squared.
    #[must_use]
    pub fn gravity(&self) -> Vec3 {
        scene_vector(self.native.gravity)
    }

    /// Sets finite gravity for the next tick and wakes sleeping bodies when it changes.
    pub fn set_gravity(&mut self, gravity: Vec3) -> Result<(), PhysicsError> {
        if !gravity.is_finite() {
            return Err(PhysicsError::InvalidGravity);
        }
        let gravity = native_vector(gravity);
        if self.native.gravity != gravity {
            self.native.gravity = gravity;
            self.native.wake_up_all(true);
        }
        Ok(())
    }

    /// Why the last step rejected a body or area input. Repairing its ECS inputs admits it on a later tick.
    #[must_use]
    pub fn body_error(&self, entity: Entity) -> Option<PhysicsError> {
        self.errors
            .get(&entity)
            .or_else(|| self.areas.errors.get(&entity))
            .copied()
    }

    /// Why the last step excluded the joint on this entity.
    #[must_use]
    pub fn joint_error(&self, entity: Entity) -> Option<PhysicsError> {
        self.joints.error(entity)
    }

    /// Whether this entity's joint is present after the last step.
    #[must_use]
    pub fn contains_joint(&self, entity: Entity) -> bool {
        self.joints.contains(entity)
    }

    /// The last committed world pose of a registered body, including collider-only entities.
    #[must_use]
    pub fn body_pose(&self, entity: Entity) -> Option<PhysicsPose3d> {
        let body = self.native.bodies.get(self.body_handle(entity)?)?;
        Some(PhysicsPose3d::from_native(body.position()))
    }

    /// Iterates committed single-shape colliders, including sensors.
    /// See [`Self::compound_colliders`] for compound geometry.
    pub fn colliders(&self) -> impl Iterator<Item = ColliderGeometry3d<'_>> + '_ {
        self.bodies.iter().filter_map(|(&entity, entry)| {
            let shape = entry.collider.as_ref()?;
            let ColliderSpec::Primitive(spec) = &shape.spec else {
                return None;
            };
            let collider = self.native.colliders.get(shape.handle)?;
            let body = match self.native.bodies[entry.handle].body_type() {
                RigidBodyType::Fixed => RigidBody3d::Static,
                RigidBodyType::Dynamic | RigidBodyType::SoftFrame => RigidBody3d::Dynamic,
                RigidBodyType::KinematicPositionBased => RigidBody3d::Kinematic,
                RigidBodyType::KinematicVelocityBased => RigidBody3d::KinematicVelocity,
            };
            Some(ColliderGeometry3d {
                entity,
                body,
                shape: spec,
                pose: PhysicsPose3d::from_native(collider.position()),
                sensor: collider.is_sensor(),
            })
        })
    }

    /// Iterates committed compound colliders, including sensors.
    pub fn compound_colliders(&self) -> impl Iterator<Item = CompoundColliderGeometry3d<'_>> + '_ {
        self.bodies.iter().filter_map(|(&entity, entry)| {
            let attached = entry.collider.as_ref()?;
            let ColliderSpec::Compound(spec) = &attached.spec else {
                return None;
            };
            let collider = self.native.colliders.get(attached.handle)?;
            Some(CompoundColliderGeometry3d {
                entity,
                pose: PhysicsPose3d::from_native(collider.position()),
                sensor: collider.is_sensor(),
                parts: spec.parts(),
            })
        })
    }

    pub(super) fn collider_entity(&self, handle: ColliderHandle) -> Option<Entity> {
        self.collider_entities.get(&handle).copied()
    }

    pub(super) fn body_handle(&self, entity: Entity) -> Option<RigidBodyHandle> {
        self.bodies.get(&entity).map(|entry| entry.handle)
    }

    pub(super) fn record_character_target(
        &mut self,
        entity: Entity,
        base: PhysicsPose3d,
        target: PhysicsPose3d,
    ) {
        if let Some(entry) = self.bodies.get_mut(&entity)
            && base == entry.pose.current
        {
            entry.pose.character_target = Some(target);
        }
    }

    fn synchronize(
        &mut self,
        input: BodyInputItem<'_, '_>,
        ancestors: &SpatialAncestors,
        visited: &mut EntityHashSet,
        default_mode: PhysicsInterpolation,
    ) -> Result<ConsumedImpulses, PhysicsError> {
        let entity = input.entity;
        let body_type = match input.kind.copied().unwrap_or_default() {
            RigidBody3d::Static => RigidBodyType::Fixed,
            RigidBody3d::Kinematic => RigidBodyType::KinematicPositionBased,
            RigidBody3d::KinematicVelocity if input.parent.is_some() => {
                return Err(PhysicsError::ParentedVelocityKinematic);
            }
            RigidBody3d::KinematicVelocity => RigidBodyType::KinematicVelocityBased,
            RigidBody3d::Dynamic if input.parent.is_some() => {
                return Err(PhysicsError::ParentedDynamic);
            }
            RigidBody3d::Dynamic => RigidBodyType::Dynamic,
        };
        if body_type.is_dynamic()
            && input
                .collider
                .as_deref()
                .is_some_and(Collider3d::is_concave)
        {
            return Err(PhysicsError::ConcaveDynamicCollider);
        }
        if input.collider.is_some() && input.compound.is_some() {
            return Err(PhysicsError::ConflictingColliders);
        }
        let generated = input
            .mesh_collider
            .as_ref()
            .filter(|_| input.collider.is_none() && input.compound.is_none());
        if body_type.is_dynamic() && generated.is_some() {
            return Err(PhysicsError::DynamicMeshCollider);
        }
        input.dynamics.validate()?;
        let mass = input.mass.copied();
        if let Some(mass) = mass {
            mass.validate()?;
        }
        let offset = input.offset.copied().unwrap_or_default().0.native()?;
        let material = input.material.copied().unwrap_or_default();
        material.validate()?;
        let settings = ColliderSettings {
            sensor: input.sensor,
            groups: input.groups.copied().unwrap_or_default().native(),
            material,
        };

        let prior = self.bodies.get(&entity);
        let prior_body = prior.map(|entry| &self.native.bodies[entry.handle]);
        let local = PhysicsPose3d::from_transform(input.local);
        let edited = prior.is_some_and(|entry| {
            local != entry.pose.current && Some(local) != entry.pose.character_target
        });
        let mode = input.interpolation.copied().unwrap_or(default_mode);
        let velocity_driven = body_type == RigidBodyType::KinematicVelocityBased;
        let reposition = input.teleport
            || (edited
                && (velocity_driven
                    || (body_type.is_dynamic() && mode != PhysicsInterpolation::None)));
        let (pose, parented_position) = match prior_body {
            Some(body)
                if body.body_type() == body_type
                    && (body.is_dynamic() || velocity_driven)
                    && !reposition =>
            {
                (*body.position(), None)
            }
            _ => {
                let (pose, position) = input.authored_pose(ancestors, visited)?;
                (pose.native()?, position)
            }
        };

        let prior_collider = prior.and_then(|entry| entry.collider.as_ref());
        let has_collider =
            input.collider.is_some() || input.compound.is_some() || generated.is_some();
        let replacement = if let Some(spec) = input.collider.as_ref() {
            if prior_collider.is_some_and(|entry| {
                matches!(entry.spec, ColliderSpec::Primitive(_)) && entry.mesh_residual.is_none()
            }) && !spec.is_changed()
            {
                None
            } else {
                Some((
                    ColliderSpec::Primitive((**spec).clone()),
                    spec.native_shape()?,
                    Pose::IDENTITY,
                    None,
                ))
            }
        } else if let Some(spec) = input.compound.as_ref() {
            if prior_collider.is_some_and(|entry| matches!(entry.spec, ColliderSpec::Compound(_)))
                && !spec.is_changed()
            {
                None
            } else {
                Some((
                    ColliderSpec::Compound((**spec).clone()),
                    spec.shape.clone(),
                    Pose::IDENTITY,
                    None,
                ))
            }
        } else if let Some(mesh) = generated {
            let pose_rotation = PhysicsPose3d::from_native(&pose).rotation;
            let residual = Mat3::from_quat(pose_rotation.conjugate())
                * Mat3::from(input.global.affine().matrix3);
            let unchanged = prior_collider
                .and_then(|collider| collider.mesh_residual)
                .is_some_and(|previous| previous.abs_diff_eq(residual, 1.0e-6));
            if unchanged && !mesh.is_changed() {
                None
            } else {
                let (spec, base_offset) = collider_from_mesh(mesh, residual)?;
                let shape = spec.native_shape()?;
                Some((
                    ColliderSpec::Primitive(spec),
                    shape,
                    base_offset,
                    Some(residual),
                ))
            }
        } else {
            None
        };
        let base_offset = replacement
            .as_ref()
            .map(|(_, _, base, _)| *base)
            .or_else(|| prior_collider.map(|entry| entry.base_offset))
            .unwrap_or(Pose::IDENTITY);
        let local_pose = offset * base_offset;
        if let Some((_, shape, _, _)) = &replacement {
            validate_shape_pose(shape, &(pose * local_pose))?;
        } else if has_collider && let Some(prior_collider) = prior_collider {
            let collider = &self.native.colliders[prior_collider.handle];
            if collider.position_wrt_parent() != Some(&local_pose)
                || prior_body.is_some_and(|body| body.position() != &pose)
            {
                validate_shape_pose(collider.shared_shape(), &(pose * local_pose))?;
            }
        }

        let entry = self.bodies.entry(entity).or_insert_with(|| BodyEntry {
            handle: self.native.insert_body(
                RigidBodyBuilder::new(body_type)
                    .pose(pose)
                    .user_data(entity.to_bits().into()),
            ),
            collider: None,
            pose: PreviousPhysicsPose3d::new(local),
            parented_position,
            transform_written: None,
            velocity_written: None,
            sleeping_written: None,
            last_velocity: None,
            sleeping: None,
        });
        entry.parented_position = parented_position;
        let body = &self.native.bodies[entry.handle];
        let type_changed = body.body_type() != body_type;
        entry.pose.snap |= edited || type_changed || input.teleport;
        entry.pose.character_target = None;
        if velocity_driven {
            self.velocity_kinematics.insert(entity);
        } else {
            self.velocity_kinematics.remove(&entity);
        }
        if type_changed || reposition {
            let body = &mut self.native.bodies[entry.handle];
            body.set_body_type(body_type, true);
            body.set_position(pose, true);
        } else if body_type == RigidBodyType::KinematicPositionBased
            && body.next_position() != &pose
        {
            self.native.bodies[entry.handle].set_next_kinematic_position(pose);
        } else if body.is_fixed() && body.position() != &pose {
            self.native.bodies[entry.handle].set_position(pose, false);
        }
        let ccd_enabled = body_type.is_dynamic() && input.ccd;
        if self.native.bodies[entry.handle].is_ccd_enabled() != ccd_enabled {
            self.native.bodies[entry.handle].enable_ccd(ccd_enabled);
        }

        let shape_changed = replacement.is_some();
        let mut mass_changed = type_changed || shape_changed;
        if let Some((spec, shape, base_offset, mesh_residual)) = replacement {
            let handle = if let Some(collider) = &entry.collider {
                self.native.colliders[collider.handle].set_shape(shape);
                collider.handle
            } else {
                let handle =
                    settings.insert(&mut self.native, entity, entry.handle, shape, local_pose);
                self.collider_entities.insert(handle, entity);
                handle
            };
            entry.collider = Some(BodyCollider {
                spec,
                handle,
                mesh_residual,
                base_offset,
                mass: None,
            });
        } else if !has_collider && let Some(collider) = entry.collider.take() {
            self.native.remove_collider(collider.handle);
            self.removed_colliders.push(collider.handle);
            mass_changed = true;
        }
        if let Some(collider) = &mut entry.collider {
            settings.update(&mut self.native.colliders, collider.handle);
            let native = &mut self.native.colliders[collider.handle];
            let offset_changed = native.position_wrt_parent() != Some(&local_pose);
            if offset_changed {
                native.set_position_wrt_parent(local_pose);
                mass_changed = true;
            }
            if body_type.is_dynamic()
                && (shape_changed || type_changed || reposition || offset_changed)
            {
                self.areas.moved_colliders.push(collider.handle);
            }
            mass_changed |= collider.mass != mass;
            if mass_changed {
                if let Some(mass) = mass {
                    native.set_mass_properties(mass.native(native.shape(), &local_pose)?);
                } else {
                    let density = match &collider.spec {
                        ColliderSpec::Primitive(spec) if spec.is_concave() => 0.0,
                        _ => 1.0,
                    };
                    native.set_density(density);
                }
                collider.mass = mass;
            }
        }
        let sleeping = input.sleeping.copied();
        if body_type.is_dynamic() && (sleeping.is_some() || entry.sleeping.is_some()) {
            let request = sleeping
                .filter(|_| type_changed || sleeping != entry.sleeping)
                .map(|state| state.sleeping);
            sleeping
                .unwrap_or_default()
                .synchronize(&mut self.native.bodies[entry.handle], request);
        }
        entry.sleeping = sleeping;
        input.dynamics.synchronize(
            &mut self.native,
            entry.handle,
            mass_changed,
            if type_changed {
                None
            } else {
                entry.last_velocity
            },
        )
    }

    fn forget_removed_colliders(&mut self) {
        for handle in self.removed_colliders.drain(..) {
            self.collider_entities.remove(&handle);
        }
    }

    fn retire(&mut self, entity: Entity) {
        self.velocity_kinematics.remove(&entity);
        if let Some(entry) = self.bodies.remove(&entity) {
            entry.retire(&mut self.native, &mut self.removed_colliders);
        }
        self.errors.remove(&entity);
    }
}

struct BodyEntry {
    handle: RigidBodyHandle,
    collider: Option<BodyCollider>,
    pose: PreviousPhysicsPose3d,
    // The last authored target in the physics basis, with the child offset retained.
    parented_position: Option<HierarchyPosition>,
    transform_written: Option<Tick>,
    velocity_written: Option<Tick>,
    sleeping_written: Option<Tick>,
    last_velocity: Option<Velocity3d>,
    sleeping: Option<Sleeping3d>,
}

impl BodyEntry {
    fn retire(&self, native: &mut PhysicsWorld, removed_colliders: &mut Vec<ColliderHandle>) {
        native.remove_body(self.handle);
        if let Some(collider) = &self.collider {
            // The step can still emit a stopped event for this collider.
            removed_colliders.push(collider.handle);
        }
    }
}

struct BodyCollider {
    spec: ColliderSpec,
    handle: ColliderHandle,
    mesh_residual: Option<Mat3>,
    base_offset: Pose,
    mass: Option<MassProperties3d>,
}

enum ColliderSpec {
    Primitive(Collider3d),
    Compound(CompoundCollider3d),
}

#[derive(QueryData)]
pub(super) struct BodyInput {
    entity: Entity,
    local: &'static Transform3d,
    global: &'static GlobalTransform3d,
    parent: Option<&'static ChildOf>,
    kind: Option<&'static RigidBody3d>,
    collider: Option<Ref<'static, Collider3d>>,
    compound: Option<Ref<'static, CompoundCollider3d>>,
    offset: Option<&'static ColliderOffset3d>,
    sleeping: Option<&'static Sleeping3d>,
    mesh_collider: Option<Ref<'static, MeshCollider3d>>,
    groups: Option<&'static CollisionGroups3d>,
    material: Option<&'static PhysicsMaterial3d>,
    mass: Option<&'static MassProperties3d>,
    interpolation: Option<&'static PhysicsInterpolation>,
    dynamics: DynamicsInput,
    ccd: Has<Ccd3d>,
    sensor: Has<Sensor3d>,
    teleport: Has<Teleport3d>,
}

pub(super) type SpatialAncestors<'w, 's> =
    Query<'w, 's, (Option<&'static Transform3d>, Option<&'static ChildOf>)>;

pub(super) fn spatial_ancestors()
-> impl SystemParamBuilder<SpatialAncestors<'static, 'static>> + Send + Sync {
    QueryParamBuilder::new(|builder| {
        let mut access = FilteredAccess::default();
        for id in builder
            .world()
            .get_resource::<DefaultQueryFilters>()
            .into_iter()
            .flat_map(DefaultQueryFilters::disabling_ids)
        {
            access.access_mut().add_archetypal(id);
        }
        builder.extend_access(access);
    })
}

#[derive(Clone, Copy)]
pub(super) struct HierarchyPosition {
    root: Entity,
    translation: [f64; 3],
}

impl HierarchyPosition {
    fn rounded(self) -> Vec3 {
        Vec3::from_array(self.translation.map(|axis| axis as f32))
    }
}

pub(super) fn composed_pose(
    entity: Entity,
    local: &Transform3d,
    parent: Option<&ChildOf>,
    ancestors: &SpatialAncestors,
    visited: &mut EntityHashSet,
) -> Result<(Quat, HierarchyPosition), PhysicsError> {
    if !local.rotation.is_finite() || !local.translation.is_finite() {
        return Err(PhysicsError::InvalidPose);
    }
    let mut rotation = normalize_rotation(local.rotation);
    let mut translation = local.translation.as_dvec3();
    let mut root = entity;
    visited.clear();
    visited.insert(entity);
    let mut ancestor = parent.map(ChildOf::parent);
    while let Some(entity) = ancestor {
        if !visited.insert(entity) {
            return Err(PhysicsError::InvalidPose);
        }
        let (transform, parent) = ancestors
            .get(entity)
            .map_err(|_| PhysicsError::InvalidPose)?;
        if let Some(transform) = transform {
            if !transform.rotation.is_finite() {
                return Err(PhysicsError::InvalidPose);
            }
            rotation = transform.orientation() * rotation;
            translation = transform.affine().matrix3.as_dmat3() * translation
                + transform.translation.as_dvec3();
            root = entity;
        }
        ancestor = parent.map(ChildOf::parent);
    }
    Ok((
        rotation,
        HierarchyPosition {
            root,
            translation: translation.to_array(),
        },
    ))
}

impl BodyInputItem<'_, '_> {
    fn authored_pose(
        &self,
        ancestors: &SpatialAncestors,
        visited: &mut EntityHashSet,
    ) -> Result<(PhysicsPose3d, Option<HierarchyPosition>), PhysicsError> {
        let Some(parent) = self.parent else {
            return Ok((
                PhysicsPose3d::new(self.local.translation, self.local.rotation),
                None,
            ));
        };
        // Compose authored orientations so scale, shear, and collapsed visual axes are irrelevant.
        let (rotation, position) =
            composed_pose(self.entity, self.local, Some(parent), ancestors, visited)?;
        Ok((
            PhysicsPose3d::new(position.rounded(), rotation),
            Some(position),
        ))
    }
}

struct ColliderSettings {
    sensor: bool,
    groups: InteractionGroups,
    material: PhysicsMaterial3d,
}

impl ColliderSettings {
    fn insert(
        &self,
        native: &mut PhysicsWorld,
        entity: Entity,
        parent: RigidBodyHandle,
        shape: SharedShape,
        local_pose: Pose,
    ) -> ColliderHandle {
        let pair_types = ActiveCollisionTypes::default()
            | ActiveCollisionTypes::KINEMATIC_FIXED
            | ActiveCollisionTypes::KINEMATIC_KINEMATIC;
        let builder = ColliderBuilder::new(shape)
            .position(local_pose)
            .user_data(entity.to_bits().into())
            .sensor(self.sensor)
            .collision_groups(self.groups)
            .friction(self.material.friction)
            .restitution(self.material.restitution)
            .active_collision_types(pair_types)
            .active_events(ActiveEvents::COLLISION_EVENTS | ActiveEvents::CONTACT_FORCE_EVENTS)
            .contact_force_event_threshold(0.0);
        native.insert_collider(builder, Some(parent))
    }

    fn update(&self, colliders: &mut ColliderSet, handle: ColliderHandle) {
        let collider = &colliders[handle];
        if collider.is_sensor() != self.sensor
            || collider.collision_groups() != self.groups
            || collider.friction() != self.material.friction
            || collider.restitution() != self.material.restitution
        {
            let collider = &mut colliders[handle];
            collider.set_sensor(self.sensor);
            collider.set_collision_groups(self.groups);
            collider.set_friction(self.material.friction);
            collider.set_restitution(self.material.restitution);
        }
    }
}

type BodyFilter = Or<(
    With<RigidBody3d>,
    With<Collider3d>,
    With<CompoundCollider3d>,
    With<MeshCollider3d>,
)>;

pub(super) fn step_physics(
    (time, settings, mut physics): (
        Res<FixedTime>,
        Res<PhysicsInterpolationSettings>,
        ResMut<PhysicsWorld3d>,
    ),
    (bodies, dirty, area_inputs, mut vehicle_inputs): (
        Query<BodyInput, BodyFilter>,
        Res<DirtyBodies>,
        AreaInputs,
        VehicleInputs,
    ),
    ancestors: SpatialAncestors,
    joints: JointInputs,
    mut messages: ContactMessages<'_>,
    mut commands: Commands,
    (mut events, mut visited, mut vehicles): (
        Local<RapierEvents>,
        Local<EntityHashSet>,
        Local<VehicleStep>,
    ),
) {
    let physics = &mut *physics;
    for entity in physics.written.drain(..) {
        if let Some(entry) = physics.bodies.get_mut(&entity) {
            entry.transform_written = None;
            entry.velocity_written = None;
            entry.sleeping_written = None;
        }
    }
    physics.initialized = true;
    #[cfg(test)]
    {
        physics.bodies_synced_last_tick = 0;
        physics.body_rows_scanned_last_tick = dirty.scanned_rows;
    }
    for &entity in &dirty.ordered {
        if !bodies.contains(entity) {
            physics.retire(entity);
        }
    }
    for &entity in &dirty.ordered {
        let Ok(input) = bodies.get(entity) else {
            continue;
        };
        let teleport = input.teleport;
        #[cfg(test)]
        {
            physics.bodies_synced_last_tick += 1;
        }
        match physics.synchronize(input, &ancestors, &mut visited, settings.default_mode) {
            Ok(consumed) => {
                physics.errors.remove(&entity);
                if physics
                    .body_handle(entity)
                    .is_some_and(|handle| !physics.native.bodies[handle].is_fixed())
                {
                    physics.writeback.push(entity);
                }
                if teleport {
                    commands.entity(entity).queue_handled(
                        |mut body: EntityWorldMut| {
                            body.entry::<SpatialDiscontinuity>()
                                .and_modify(|mut discontinuity| discontinuity.bump())
                                .or_insert_with(|| {
                                    let mut discontinuity = SpatialDiscontinuity::default();
                                    discontinuity.bump();
                                    discontinuity
                                });
                            body.remove::<Teleport3d>();
                        },
                        warn,
                    );
                }
                if consumed.center {
                    commands.entity(entity).insert(ExternalImpulse3d::default());
                }
                if consumed.at_point {
                    commands
                        .entity(entity)
                        .insert(ExternalImpulseAtPoint3d::default());
                }
                if consumed.step_force {
                    commands.entity(entity).insert(StepForce3d::default());
                }
            }
            Err(error) => {
                physics.retire(entity);
                physics.errors.insert(entity, error);
            }
        }
    }
    let entries = &physics.bodies;
    physics
        .joints
        .synchronize(&mut physics.native, &joints, |entity| {
            entries.get(&entity).map(|entry| entry.handle)
        });

    let areas = physics.active_areas(&area_inputs);
    let dt = time.delta().as_secs_f32();
    physics.native.integration_parameters.dt = dt;
    physics.apply_areas(&areas, area_inputs.origin_y(), &mut messages.areas);
    if vehicles.collect(physics, &mut vehicle_inputs) {
        let changed = dirty
            .ordered
            .iter()
            .filter_map(|entity| Some(physics.bodies.get(entity)?.collider.as_ref()?.handle));
        refresh_vehicle_queries(&mut physics.native, changed);
        vehicles.apply(physics, &mut vehicle_inputs, dt);
    }
    physics.native.step_with_events(&(), events.handler());
    vehicles.restore(&mut physics.native);
    physics.areas.restore_authored(&mut physics.native);
    if !areas.is_empty() {
        physics.finish_areas(&areas, &mut messages.areas);
    }
    events.publish(physics, &mut messages);
    physics.forget_removed_colliders();
}

#[derive(QueryData)]
#[query_data(mutable)]
pub(super) struct BodyOutput {
    transform: &'static mut Transform3d,
    velocity: Option<&'static mut Velocity3d>,
    sleeping: Option<&'static mut Sleeping3d>,
}

pub(super) fn write_back_dynamic_state(
    time: Res<FixedTime>,
    mut physics: ResMut<PhysicsWorld3d>,
    mut state: Query<BodyOutput, With<RigidBody3d>>,
) {
    let PhysicsWorld3d {
        native,
        bodies,
        awake,
        writeback,
        written: pending_stamps,
        velocity_kinematics,
        moving_bodies,
        ..
    } = &mut *physics;
    moving_bodies.clear();
    writeback.append(awake);
    awake.extend(native.islands.active_bodies().filter_map(|handle| {
        let body = native.bodies.get(handle)?;
        (body.is_dynamic() && !body.is_sleeping()).then(|| Entity::from_bits(body.user_data as u64))
    }));
    writeback.extend(awake.iter().copied());
    writeback.extend(velocity_kinematics.iter().copied());
    writeback.sort_unstable_by_key(|entity| (entity.index_u32(), entity.to_bits()));
    writeback.dedup();
    #[cfg(test)]
    let mut written = 0;
    for entity in writeback.drain(..) {
        let Some(entry) = bodies.get_mut(&entity) else {
            continue;
        };
        let body = &native.bodies[entry.handle];
        let Ok(mut output) = state.get_mut(entity) else {
            continue;
        };
        let local = PhysicsPose3d::from_transform(&output.transform);
        if body.body_type() == RigidBodyType::KinematicPositionBased {
            if entry.pose.commit(local, time.tick()) {
                moving_bodies.push(entity);
            }
        } else if !body.is_fixed() {
            #[cfg(test)]
            {
                written += 1;
            }
            let pose = PhysicsPose3d::from_native(body.position());
            if entry.pose.commit(pose, time.tick()) {
                moving_bodies.push(entity);
            }
            let pose_changed = local != pose;
            if pose_changed {
                pose.write_transform(&mut output.transform);
                entry.transform_written = Some(output.transform.last_changed());
            }
            let mut velocity_changed = false;
            entry.last_velocity = None;
            if body.is_dynamic()
                && let Some(mut velocity) = output.velocity
            {
                let result = Velocity3d::from_native(body);
                entry.last_velocity = Some(result);
                if *velocity != result {
                    *velocity = result;
                    entry.velocity_written = Some(velocity.last_changed());
                    velocity_changed = true;
                }
            }
            let mut sleep_changed = false;
            if body.is_dynamic()
                && let Some(ref mut state) = output.sleeping
            {
                let sleeping = body.is_sleeping();
                if state.sleeping != sleeping {
                    state.sleeping = sleeping;
                    entry.sleeping_written = Some(state.last_changed());
                    sleep_changed = true;
                }
                entry.sleeping = Some(**state);
            }
            if pose_changed || velocity_changed || sleep_changed {
                pending_stamps.push(entity);
            }
        }
    }
    #[cfg(test)]
    {
        physics.bodies_written_back_last_tick = written;
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use nara_app::App;

    use super::*;
    use crate::{
        Damping3d, ExternalForce3d, GravityScale3d, Joint3d, Physics3dPlugin, PhysicsArea3d,
        PhysicsAreaOverrideMode,
    };

    const BALL: Collider3d = Collider3d::Sphere { radius: 0.5 };

    fn app() -> App {
        let mut app = App::new();
        app.add_plugin(Physics3dPlugin).unwrap();
        app.world_mut()
            .unwrap()
            .resource_mut::<PhysicsWorld3d>()
            .set_gravity(Vec3::ZERO)
            .unwrap();
        app
    }

    fn tick(app: &mut App) {
        app.step_fixed(Duration::from_millis(50)).unwrap();
    }

    fn physics(app: &App) -> &PhysicsWorld3d {
        app.world().resource::<PhysicsWorld3d>()
    }

    #[test]
    fn area_exit_restores_native_parameters_without_dirty_body_sync() {
        let mut app = app();
        let world = app.world_mut().unwrap();
        let area = world
            .spawn((
                Collider3d::Cuboid {
                    half_extents: Vec3::splat(5.0),
                },
                Sensor3d,
                PhysicsArea3d {
                    gravity: Some(Vec3::Y * 4.0),
                    gravity_mode: PhysicsAreaOverrideMode::Replace,
                    linear_damping: Some(10.0),
                    angular_damping: Some(8.0),
                    ..Default::default()
                },
            ))
            .id();
        let body = world
            .spawn((
                BALL,
                RigidBody3d::Dynamic,
                Transform3d::default(),
                Velocity3d::default(),
                GravityScale3d(1.75),
                Damping3d {
                    linear: 3.25,
                    angular: 2.125,
                },
            ))
            .id();
        tick(&mut app);
        assert!(app.world().get::<Velocity3d>(body).unwrap().linear.y > 0.0);
        app.world_mut()
            .unwrap()
            .get_mut::<PhysicsArea3d>(area)
            .unwrap()
            .enabled = false;
        tick(&mut app);

        let physics = physics(&app);
        assert_eq!(physics.bodies_synced_last_tick, 0);
        let native = &physics.native.bodies[physics.body_handle(body).unwrap()];
        assert_eq!(native.gravity_scale().to_bits(), 1.75_f32.to_bits());
        assert_eq!(native.linear_damping().to_bits(), 3.25_f32.to_bits());
        assert_eq!(native.angular_damping().to_bits(), 2.125_f32.to_bits());
    }

    #[test]
    fn two_thousand_settled_bodies_do_no_sync_or_writeback_work() {
        let mut app = app();
        let world = app.world_mut().unwrap();
        world.spawn_batch((0..1_000).map(|index| {
            (
                RigidBody3d::Static,
                BALL,
                Transform3d::from_translation(Vec3::X * (index * 4) as f32),
            )
        }));
        let dynamic: Vec<_> = world
            .spawn_batch((0..1_000).map(|index| {
                (
                    RigidBody3d::Dynamic,
                    BALL,
                    Transform3d::from_translation(Vec3::X * (index * 4 + 2) as f32),
                    Velocity3d::default(),
                )
            }))
            .collect();
        let unrelated: Vec<_> = world
            .spawn_batch((0..2_000).map(|_| Transform3d::default()))
            .collect();
        tick(&mut app);
        assert_eq!(physics(&app).bodies_synced_last_tick, 2_000);
        assert_eq!(physics(&app).bodies_written_back_last_tick, 1_000);
        for _ in 0..20 {
            tick(&mut app);
        }
        assert!(dynamic.iter().all(|&entity| {
            let physics = physics(&app);
            physics.native.bodies[physics.body_handle(entity).unwrap()].is_sleeping()
        }));
        for entity in unrelated {
            app.world_mut()
                .unwrap()
                .get_mut::<Transform3d>(entity)
                .unwrap()
                .translation = Vec3::X;
        }
        for _ in 0..8 {
            tick(&mut app);
            assert_eq!(physics(&app).bodies_synced_last_tick, 0);
            assert_eq!(physics(&app).bodies_written_back_last_tick, 0);
            assert_eq!(physics(&app).body_rows_scanned_last_tick, 0);
        }
        println!(
            "2,000 bodies, 8 steady ticks: 0 rows scanned, 0 synchronizations, 0 write-backs per tick."
        );
    }

    #[test]
    fn custom_disabling_retires_and_restores_the_same_ecs_body() {
        #[derive(bevy_ecs::prelude::Component)]
        #[component(storage = "SparseSet")]
        struct CustomDisabled;

        let mut app = app();
        let world = app.world_mut().unwrap();
        world.register_disabling_component::<CustomDisabled>();
        let entity = world.spawn((RigidBody3d::Static, BALL)).id();
        tick(&mut app);
        let handle = physics(&app).body_handle(entity).unwrap();
        let collider = physics(&app).bodies[&entity]
            .collider
            .as_ref()
            .unwrap()
            .handle;
        app.world_mut()
            .unwrap()
            .entity_mut(entity)
            .insert(CustomDisabled);
        tick(&mut app);
        assert!(physics(&app).body_handle(entity).is_none());
        assert!(physics(&app).native.bodies.get(handle).is_none());
        assert!(physics(&app).native.colliders.get(collider).is_none());
        app.world_mut()
            .unwrap()
            .entity_mut(entity)
            .remove::<CustomDisabled>();
        tick(&mut app);
        let restored = physics(&app).body_handle(entity).unwrap();
        assert_ne!(restored, handle);
        assert_eq!(physics(&app).bodies_synced_last_tick, 1);
        tick(&mut app);
        assert_eq!(physics(&app).bodies_synced_last_tick, 0);
        assert_eq!(physics(&app).body_rows_scanned_last_tick, 0);
    }

    #[test]
    fn descendant_poses_follow_moving_reparented_and_detached_branches() {
        let mut app = app();
        let world = app.world_mut().unwrap();
        let parent = world.spawn(Transform3d::default()).id();
        let other = world
            .spawn((
                RigidBody3d::Static,
                Transform3d::from_translation(Vec3::Y * 3.0),
            ))
            .id();
        let branch = world.spawn(ChildOf(parent)).id();
        let child = world
            .spawn((
                BALL,
                RigidBody3d::Kinematic,
                ChildOf(branch),
                Transform3d::from_translation(Vec3::Z),
            ))
            .id();
        tick(&mut app);
        assert_eq!(physics(&app).body_pose(child).unwrap().translation, Vec3::Z);
        app.world_mut()
            .unwrap()
            .get_mut::<Transform3d>(parent)
            .unwrap()
            .translation = Vec3::X;
        tick(&mut app);
        assert_eq!(physics(&app).bodies_synced_last_tick, 1);
        assert_eq!(
            physics(&app).body_pose(child).unwrap().translation,
            Vec3::X + Vec3::Z
        );
        app.world_mut()
            .unwrap()
            .entity_mut(branch)
            .insert(ChildOf(other));
        tick(&mut app);
        assert_eq!(
            physics(&app).body_pose(child).unwrap().translation,
            Vec3::Y * 3.0 + Vec3::Z
        );
        app.world_mut()
            .unwrap()
            .get_mut::<Transform3d>(other)
            .unwrap()
            .translation = Vec3::Y * 4.0;
        tick(&mut app);
        assert_eq!(physics(&app).bodies_synced_last_tick, 2);
        assert_eq!(
            physics(&app).body_pose(child).unwrap().translation,
            Vec3::Y * 4.0 + Vec3::Z
        );
        app.world_mut()
            .unwrap()
            .entity_mut(branch)
            .remove::<ChildOf>();
        tick(&mut app);
        assert_eq!(physics(&app).body_pose(child).unwrap().translation, Vec3::Z);
    }

    #[test]
    fn component_removals_retire_only_the_affected_handles() {
        let mut app = app();
        let world = app.world_mut().unwrap();
        let body_only = world.spawn((RigidBody3d::Static, BALL)).id();
        let collider_only = world.spawn((RigidBody3d::Kinematic, BALL)).id();
        let despawned = world.spawn(BALL).id();
        tick(&mut app);
        let body_handle = physics(&app).body_handle(body_only).unwrap();
        let removed_collider = physics(&app).bodies[&body_only]
            .collider
            .as_ref()
            .unwrap()
            .handle;
        let collider_body_handle = physics(&app).body_handle(collider_only).unwrap();
        let despawned_handle = physics(&app).body_handle(despawned).unwrap();
        let world = app.world_mut().unwrap();
        world.entity_mut(body_only).remove::<Collider3d>();
        world.entity_mut(collider_only).remove::<RigidBody3d>();
        world.despawn(despawned);
        tick(&mut app);
        let state = physics(&app);
        assert_eq!(state.bodies_synced_last_tick, 2);
        assert_eq!(state.body_handle(body_only), Some(body_handle));
        assert!(state.native.colliders.get(removed_collider).is_none());
        assert!(state.collider_entity(removed_collider).is_none());
        assert_eq!(state.body_handle(collider_only), Some(collider_body_handle));
        assert!(state.native.bodies[collider_body_handle].is_fixed());
        assert!(state.native.bodies.get(despawned_handle).is_none());
        assert!(state.body_handle(despawned).is_none());

        app.world_mut()
            .unwrap()
            .entity_mut(body_only)
            .remove::<RigidBody3d>();
        for _ in 0..3 {
            app.update_with_delta(Duration::ZERO).unwrap();
        }
        tick(&mut app);
        assert!(physics(&app).native.bodies.get(body_handle).is_none());
    }

    #[test]
    fn falling_asleep_publishes_the_last_pose_and_velocity_once() {
        let mut app = app();
        let entity = app
            .world_mut()
            .unwrap()
            .spawn((
                RigidBody3d::Dynamic,
                BALL,
                Velocity3d {
                    linear: Vec3::X * 0.1,
                    angular: Vec3::ZERO,
                },
                Damping3d {
                    linear: 1.0,
                    angular: 0.0,
                },
            ))
            .id();
        tick(&mut app);
        let handle = physics(&app).body_handle(entity).unwrap();
        let mut awake_ticks = 0;
        for _ in 0..40 {
            let velocity = *app.world().get::<Velocity3d>(entity).unwrap();
            assert!(velocity.linear.x > 0.0);
            tick(&mut app);
            let state = physics(&app);
            assert_eq!(state.bodies_synced_last_tick, 0);
            assert_eq!(state.bodies_written_back_last_tick, 1);
            if state.native.bodies[handle].is_sleeping() {
                break;
            }
            awake_ticks += 1;
        }
        assert!(awake_ticks > 0 && physics(&app).native.bodies[handle].is_sleeping());
        assert_eq!(
            *app.world().get::<Velocity3d>(entity).unwrap(),
            Velocity3d::default()
        );
        assert!(physics(&app).bodies[&entity].velocity_written.is_some());
        let transform = app.world().entity(entity).get_ref::<Transform3d>().unwrap();
        assert_eq!(
            transform.translation,
            physics(&app).body_pose(entity).unwrap().translation
        );
        let final_tick = transform.last_changed();
        let world = app.world_mut().unwrap();
        let reused_tick = Tick::new(world.read_change_tick().get().wrapping_add(128));
        use bevy_ecs::change_detection::DetectChangesMut;
        world
            .get_mut::<Velocity3d>(entity)
            .unwrap()
            .set_last_changed(reused_tick);
        world
            .resource_mut::<PhysicsWorld3d>()
            .bodies
            .get_mut(&entity)
            .unwrap()
            .velocity_written = Some(reused_tick);
        for _ in 0..4 {
            tick(&mut app);
            assert_eq!(physics(&app).bodies_synced_last_tick, 0);
            assert_eq!(physics(&app).bodies_written_back_last_tick, 0);
            assert!(physics(&app).bodies[&entity].velocity_written.is_none());
            assert!(physics(&app).bodies[&entity].transform_written.is_none());
            assert_eq!(
                app.world()
                    .entity(entity)
                    .get_ref::<Transform3d>()
                    .unwrap()
                    .last_changed(),
                final_tick
            );
        }
        let world = app.world_mut().unwrap();
        let advance = reused_tick
            .get()
            .wrapping_sub(world.read_change_tick().get());
        assert!(advance < 128);
        for _ in 0..advance {
            world.increment_change_tick();
        }
        let mut velocity = world.get_mut::<Velocity3d>(entity).unwrap();
        velocity.linear = Vec3::X;
        assert_eq!(velocity.last_changed(), reused_tick);
        tick(&mut app);
        assert!(!physics(&app).native.bodies[handle].is_sleeping());
        assert_eq!(physics(&app).bodies_synced_last_tick, 1);
        assert_eq!(physics(&app).bodies_written_back_last_tick, 1);
    }

    #[test]
    fn continuous_force_persists_until_removal_without_resync() {
        let mut app = app();
        let entity = app
            .world_mut()
            .unwrap()
            .spawn((
                RigidBody3d::Dynamic,
                BALL,
                Velocity3d::default(),
                ExternalForce3d {
                    force: Vec3::X,
                    torque: Vec3::ZERO,
                },
            ))
            .id();
        tick(&mut app);
        let first = app.world().get::<Velocity3d>(entity).unwrap().linear.x;
        assert!(first > 0.0);
        tick(&mut app);
        let second = app.world().get::<Velocity3d>(entity).unwrap().linear.x;
        assert!(second > first);
        assert_eq!(physics(&app).bodies_synced_last_tick, 0);
        app.world_mut()
            .unwrap()
            .entity_mut(entity)
            .remove::<ExternalForce3d>();
        tick(&mut app);
        assert_eq!(physics(&app).bodies_synced_last_tick, 1);
        assert_eq!(
            app.world().get::<Velocity3d>(entity).unwrap().linear.x,
            second
        );
    }

    #[test]
    fn dirty_body_creation_is_sorted_across_archetypes_and_repeated_runs() {
        fn simulate() -> Vec<(Entity, RigidBodyHandle, PhysicsPose3d)> {
            let mut app = app();
            let world = app.world_mut().unwrap();
            let entities: Vec<_> = (0..12)
                .map(|index| {
                    let mut body = world.spawn((
                        RigidBody3d::Dynamic,
                        BALL,
                        Transform3d::from_translation(Vec3::X * (index * 2) as f32),
                    ));
                    if index % 2 == 0 {
                        body.insert(Velocity3d {
                            linear: Vec3::Y,
                            angular: Vec3::ZERO,
                        });
                    }
                    body.id()
                })
                .collect();
            tick(&mut app);
            let result: Vec<_> = entities
                .into_iter()
                .map(|entity| {
                    (
                        entity,
                        physics(&app).body_handle(entity).unwrap(),
                        physics(&app).body_pose(entity).unwrap(),
                    )
                })
                .collect();
            assert!(
                result
                    .windows(2)
                    .all(|pair| pair[0].1.into_raw_parts().0 < pair[1].1.into_raw_parts().0)
            );
            result
        }
        assert_eq!(simulate(), simulate());
    }

    #[test]
    fn joint_handle_allocation_and_reuse_follow_entity_order() {
        use crate::JointKind3d;

        fn simulate(reverse: bool) -> Vec<((u32, u32), (u32, u32))> {
            let mut app = app();
            let world = app.world_mut().unwrap();
            let anchor = world.spawn(RigidBody3d::Static).id();
            let pairs: Vec<_> = (0..8)
                .map(|_| {
                    let body = world.spawn(RigidBody3d::Dynamic).id();
                    let entity = world.spawn_empty().id();
                    (entity, Joint3d::new(anchor, body, JointKind3d::Fixed))
                })
                .collect();
            let indices: Vec<_> = if reverse {
                (0..pairs.len()).rev().collect()
            } else {
                (0..pairs.len()).collect()
            };
            for &index in &indices {
                let (entity, spec) = pairs[index];
                world.entity_mut(entity).insert(spec);
                if index % 2 == 0 {
                    world.entity_mut(entity).insert(Transform3d::default());
                }
            }
            let handles = |app: &App| {
                pairs
                    .iter()
                    .map(|&(entity, _)| {
                        physics(app).joints.handle(entity).unwrap().into_raw_parts()
                    })
                    .collect::<Vec<_>>()
            };
            tick(&mut app);
            let first = handles(&app);
            assert!(first.windows(2).all(|pair| pair[0].0 < pair[1].0));
            for &index in &indices {
                app.world_mut()
                    .unwrap()
                    .entity_mut(pairs[index].0)
                    .remove::<Joint3d>();
            }
            tick(&mut app);
            assert!(
                pairs
                    .iter()
                    .all(|&(entity, _)| physics(&app).joints.handle(entity).is_none())
            );
            for &index in &indices {
                let (entity, spec) = pairs[index];
                app.world_mut().unwrap().entity_mut(entity).insert(spec);
            }
            tick(&mut app);
            first.into_iter().zip(handles(&app)).collect()
        }

        assert_eq!(simulate(false), simulate(true));
    }

    #[test]
    fn ccd_tracks_body_type_with_the_marker_retained() {
        let mut app = App::new();
        app.add_plugin(Physics3dPlugin).unwrap();
        let entity = app
            .world_mut()
            .unwrap()
            .spawn((RigidBody3d::Dynamic, Ccd3d))
            .id();

        for (kind, enabled) in [
            (RigidBody3d::Dynamic, true),
            (RigidBody3d::Kinematic, false),
            (RigidBody3d::Dynamic, true),
            (RigidBody3d::Static, false),
            (RigidBody3d::Dynamic, true),
        ] {
            app.world_mut().unwrap().entity_mut(entity).insert(kind);
            app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
            let physics = app.world().resource::<PhysicsWorld3d>();
            let handle = physics.body_handle(entity).unwrap();
            assert_eq!(physics.native.bodies[handle].is_ccd_enabled(), enabled);
        }
    }
}
