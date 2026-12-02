use std::{collections::HashMap, sync::mpsc};

use bevy_ecs::{
    change_detection::{DetectChanges, Ref},
    entity::{EntityHashMap, EntityHashSet},
    entity_disabling::Disabled,
    prelude::{Commands, Entity, Has, Local, Messages, Or, Query, Res, ResMut, Resource, With},
    query::{Allow, QueryData},
};
use nara_app::FixedTime;
use nara_core::{Mat3, Vec3};
use nara_scene::{
    components::MeshCollider3d,
    spatial::{ChildOf, GlobalTransform3d, Transform3d},
};
use rapier3d::math::Pose;
use rapier3d::prelude::{
    ActiveCollisionTypes, ActiveEvents, ChannelEventCollector, ColliderBuilder, ColliderHandle,
    ColliderSet, CollisionEvent as RapierCollisionEvent, InteractionGroups, PhysicsWorld,
    RigidBodyBuilder, RigidBodyHandle, RigidBodyType, SharedShape,
};

use crate::{
    Ccd3d, Collider3d, CollisionEvent, CollisionGroups3d, ExternalImpulse3d, Joint3d, PhysicsError,
    PhysicsMaterial3d, PhysicsPose3d, RigidBody3d, Sensor3d, Teleport3d, Velocity3d,
    collider::{collider_from_mesh, validate_shape_pose},
    dynamics::DynamicsInput,
    joint::JointState,
    native_vector, normalize_rotation, scene_vector,
};

/// The latest committed fixed-step physics state.
///
/// ECS changes become queryable when the next [`crate::Physics3dSet::Step`] completes. Queries
/// before the first step see an empty world.
#[derive(Resource, Default)]
pub struct PhysicsWorld3d {
    pub(super) native: PhysicsWorld,
    bodies: EntityHashMap<BodyEntry>,
    collider_entities: HashMap<ColliderHandle, Entity>,
    removed_colliders: Vec<ColliderHandle>,
    errors: EntityHashMap<PhysicsError>,
    joints: JointState,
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

    /// Why the last step excluded this body. Repairing its ECS inputs admits it on a later tick.
    #[must_use]
    pub fn body_error(&self, entity: Entity) -> Option<PhysicsError> {
        self.errors.get(&entity).copied()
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

    /// Iterates committed colliders, including sensors.
    pub fn colliders(&self) -> impl Iterator<Item = ColliderGeometry3d<'_>> + '_ {
        self.bodies.iter().filter_map(|(&entity, entry)| {
            let shape = entry.collider.as_ref()?;
            let collider = self.native.colliders.get(shape.handle)?;
            let body = match self.native.bodies[entry.handle].body_type() {
                RigidBodyType::Fixed => RigidBody3d::Static,
                RigidBodyType::Dynamic | RigidBodyType::SoftFrame => RigidBody3d::Dynamic,
                RigidBodyType::KinematicPositionBased | RigidBodyType::KinematicVelocityBased => {
                    RigidBody3d::Kinematic
                }
            };
            Some(ColliderGeometry3d {
                entity,
                body,
                shape: &shape.spec,
                pose: PhysicsPose3d::from_native(collider.position()),
                sensor: collider.is_sensor(),
            })
        })
    }

    pub(super) fn collider_entity(&self, handle: ColliderHandle) -> Option<Entity> {
        self.collider_entities.get(&handle).copied()
    }

    pub(super) fn body_handle(&self, entity: Entity) -> Option<RigidBodyHandle> {
        self.bodies.get(&entity).map(|entry| entry.handle)
    }

    fn synchronize(
        &mut self,
        input: BodyInputItem<'_, '_>,
        ancestors: &SpatialAncestors,
        visited: &mut EntityHashSet,
    ) -> Result<bool, PhysicsError> {
        let entity = input.entity;
        let body_type = match input.kind.copied().unwrap_or_default() {
            RigidBody3d::Static => RigidBodyType::Fixed,
            RigidBody3d::Kinematic => RigidBodyType::KinematicPositionBased,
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
        let generated = input
            .mesh_collider
            .as_ref()
            .filter(|_| input.collider.is_none());
        if body_type.is_dynamic() && generated.is_some() {
            return Err(PhysicsError::DynamicMeshCollider);
        }
        input.dynamics.validate()?;
        let material = input.material.copied().unwrap_or_default();
        material.validate()?;
        let settings = ColliderSettings {
            sensor: input.sensor,
            groups: input.groups.copied().unwrap_or_default().native(),
            material,
        };

        let prior = self.bodies.get(&entity);
        let prior_body = prior.map(|entry| &self.native.bodies[entry.handle]);
        let pose = match prior_body {
            Some(body) if body.is_dynamic() && body_type.is_dynamic() && !input.teleport => {
                *body.position()
            }
            _ => input.authored_pose(ancestors, visited)?.native()?,
        };

        let prior_collider = prior.and_then(|entry| entry.collider.as_ref());
        let replacement = if let Some(spec) = input.collider.as_ref() {
            (prior_collider.is_none_or(|collider| collider.mesh_residual.is_some())
                || spec.is_changed())
            .then(|| (((**spec).clone(), Pose::IDENTITY), None))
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
                Some((collider_from_mesh(mesh, residual)?, Some(residual)))
            }
        } else {
            None
        };
        let replacement = replacement
            .map(|((spec, local_pose), residual)| {
                let shape = spec.native_shape()?;
                validate_shape_pose(&shape, &(pose * local_pose))?;
                Ok((spec, residual, shape, local_pose))
            })
            .transpose()?;
        if replacement.is_none()
            && let Some(prior_collider) = prior_collider
            && prior_body.is_some_and(|body| body.position() != &pose)
            && (input.collider.is_some() || generated.is_some())
        {
            let collider = &self.native.colliders[prior_collider.handle];
            let positioned = pose
                * collider
                    .position_wrt_parent()
                    .copied()
                    .unwrap_or(Pose::IDENTITY);
            validate_shape_pose(collider.shared_shape(), &positioned)?;
        }

        let entry = self.bodies.entry(entity).or_insert_with(|| BodyEntry {
            handle: self
                .native
                .insert_body(RigidBodyBuilder::new(body_type).pose(pose)),
            collider: None,
        });
        let body = &self.native.bodies[entry.handle];
        let type_changed = body.body_type() != body_type;
        if type_changed || input.teleport {
            let body = &mut self.native.bodies[entry.handle];
            body.set_body_type(body_type, true);
            body.set_position(pose, true);
        } else if body.is_kinematic() && body.next_position() != &pose {
            self.native.bodies[entry.handle].set_next_kinematic_position(pose);
        } else if body.is_fixed() && body.position() != &pose {
            self.native.bodies[entry.handle].set_position(pose, false);
        }
        let ccd_enabled = body_type.is_dynamic() && input.ccd;
        if self.native.bodies[entry.handle].is_ccd_enabled() != ccd_enabled {
            self.native.bodies[entry.handle].enable_ccd(ccd_enabled);
        }

        let mass_changed = type_changed || replacement.is_some();
        if let Some((spec, mesh_residual, shape, local_pose)) = replacement {
            let density = if spec.is_concave() { 0.0 } else { 1.0 };
            let handle = if let Some(collider) = &entry.collider {
                let native = &mut self.native.colliders[collider.handle];
                native.set_shape(shape);
                native.set_density(density);
                if native.position_wrt_parent() != Some(&local_pose) {
                    native.set_position_wrt_parent(local_pose);
                }
                collider.handle
            } else {
                let handle =
                    settings.insert(&mut self.native, entry.handle, shape, density, local_pose);
                self.collider_entities.insert(handle, entity);
                handle
            };
            entry.collider = Some(BodyCollider {
                spec,
                handle,
                mesh_residual,
            });
        } else if input.collider.is_none()
            && generated.is_none()
            && let Some(collider) = entry.collider.take()
        {
            self.native.remove_collider(collider.handle);
            self.removed_colliders.push(collider.handle);
        }
        if let Some(collider) = &entry.collider {
            settings.update(&mut self.native.colliders, collider.handle);
        }
        Ok(input
            .dynamics
            .synchronize(&mut self.native, entry.handle, mass_changed))
    }

    fn collision_event(&self, event: RapierCollisionEvent) -> Option<CollisionEvent> {
        let first = self.collider_entity(event.collider1())?;
        let second = self.collider_entity(event.collider2())?;
        let (first, second) = (first.min(second), first.max(second));
        Some(if event.started() {
            CollisionEvent::Started(first, second)
        } else {
            CollisionEvent::Stopped(first, second)
        })
    }

    fn forget_removed_colliders(&mut self) {
        for handle in self.removed_colliders.drain(..) {
            self.collider_entities.remove(&handle);
        }
    }
}

struct BodyEntry {
    handle: RigidBodyHandle,
    collider: Option<BodyCollider>,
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
    spec: Collider3d,
    handle: ColliderHandle,
    mesh_residual: Option<Mat3>,
}

#[derive(QueryData)]
pub(super) struct BodyInput {
    entity: Entity,
    local: &'static Transform3d,
    global: &'static GlobalTransform3d,
    parent: Option<&'static ChildOf>,
    kind: Option<&'static RigidBody3d>,
    collider: Option<Ref<'static, Collider3d>>,
    mesh_collider: Option<Ref<'static, MeshCollider3d>>,
    groups: Option<&'static CollisionGroups3d>,
    material: Option<&'static PhysicsMaterial3d>,
    dynamics: DynamicsInput,
    ccd: Has<Ccd3d>,
    sensor: Has<Sensor3d>,
    teleport: Has<Teleport3d>,
}

type SpatialAncestors<'w, 's> =
    Query<'w, 's, (Option<&'static Transform3d>, Option<&'static ChildOf>), Allow<Disabled>>;

impl BodyInputItem<'_, '_> {
    fn authored_pose(
        &self,
        ancestors: &SpatialAncestors,
        visited: &mut EntityHashSet,
    ) -> Result<PhysicsPose3d, PhysicsError> {
        let mut rotation = self.local.rotation;
        let Some(parent) = self.parent else {
            return Ok(PhysicsPose3d::new(self.local.translation, rotation));
        };
        if !self.local.translation.is_finite() || !rotation.is_finite() {
            return Err(PhysicsError::InvalidPose);
        }
        rotation = normalize_rotation(rotation);
        // Compose authored orientations so scale, shear, and collapsed visual axes are irrelevant.
        visited.clear();
        visited.insert(self.entity);
        let mut ancestor = Some(parent.parent());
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
            }
            ancestor = parent.map(ChildOf::parent);
        }
        Ok(PhysicsPose3d::new(self.global.translation(), rotation))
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
        parent: RigidBodyHandle,
        shape: SharedShape,
        density: f32,
        local_pose: Pose,
    ) -> ColliderHandle {
        let pair_types = ActiveCollisionTypes::default()
            | ActiveCollisionTypes::KINEMATIC_FIXED
            | ActiveCollisionTypes::KINEMATIC_KINEMATIC;
        let builder = ColliderBuilder::new(shape)
            .position(local_pose)
            .density(density)
            .sensor(self.sensor)
            .collision_groups(self.groups)
            .friction(self.material.friction)
            .restitution(self.material.restitution)
            .active_collision_types(pair_types)
            .active_events(ActiveEvents::COLLISION_EVENTS);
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

type BodyFilter = Or<(With<RigidBody3d>, With<Collider3d>, With<MeshCollider3d>)>;

pub(super) struct RapierEvents {
    collector: ChannelEventCollector,
    collisions: mpsc::Receiver<RapierCollisionEvent>,
}

impl Default for RapierEvents {
    fn default() -> Self {
        let (collision_tx, collisions) = mpsc::channel();
        let (force_tx, _) = mpsc::channel();
        let (tear_tx, _) = mpsc::channel();
        Self {
            collector: ChannelEventCollector::new(collision_tx, force_tx, tear_tx),
            collisions,
        }
    }
}

pub(super) fn step_physics(
    (time, mut physics): (Res<FixedTime>, ResMut<PhysicsWorld3d>),
    bodies: Query<BodyInput, BodyFilter>,
    ancestors: SpatialAncestors,
    joints: Query<(Entity, &Joint3d)>,
    mut collisions: ResMut<Messages<CollisionEvent>>,
    mut commands: Commands,
    (events, mut visited): (Local<RapierEvents>, Local<EntityHashSet>),
) {
    let physics = &mut *physics;
    physics.errors.clear();
    physics.bodies.retain(|entity, entry| {
        if bodies.contains(*entity) {
            true
        } else {
            entry.retire(&mut physics.native, &mut physics.removed_colliders);
            false
        }
    });
    for input in &bodies {
        let (entity, teleport) = (input.entity, input.teleport);
        match physics.synchronize(input, &ancestors, &mut visited) {
            Ok(consumed_impulse) => {
                if teleport {
                    commands.entity(entity).remove::<Teleport3d>();
                }
                if consumed_impulse {
                    commands.entity(entity).insert(ExternalImpulse3d::default());
                }
            }
            Err(error) => {
                if let Some(entry) = physics.bodies.remove(&entity) {
                    entry.retire(&mut physics.native, &mut physics.removed_colliders);
                }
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

    physics.native.integration_parameters.dt = time.delta().as_secs_f32();
    physics.native.step_with_events(&(), &events.collector);
    collisions.write_batch(
        events
            .collisions
            .try_iter()
            .filter_map(|event| physics.collision_event(event)),
    );
    physics.forget_removed_colliders();
}

pub(super) fn write_back_dynamic_state(
    physics: Res<PhysicsWorld3d>,
    mut state: Query<(&mut Transform3d, Option<&mut Velocity3d>), With<RigidBody3d>>,
) {
    for (&entity, entry) in &physics.bodies {
        let body = &physics.native.bodies[entry.handle];
        if body.is_dynamic()
            && let Ok((mut transform, velocity)) = state.get_mut(entity)
        {
            let pose = PhysicsPose3d::from_native(body.position());
            if transform.translation != pose.translation || transform.rotation != pose.rotation {
                transform.translation = pose.translation;
                transform.rotation = pose.rotation;
            }
            if let Some(mut velocity) = velocity {
                let result = Velocity3d::from_native(body);
                if *velocity != result {
                    *velocity = result;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use nara_app::App;

    use super::*;
    use crate::Physics3dPlugin;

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
