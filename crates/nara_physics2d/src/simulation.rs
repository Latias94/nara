use std::{
    collections::HashMap,
    sync::{Arc, Weak},
};

use nara_app::{FixedTime, diagnostics::emit_diagnostic_to_tracing};
use nara_core::{Affine2, Diagnostic, DiagnosticSeverity, Vec2};
use nara_ecs::{
    Commands, Entity, Has, Local, Or, Query, Res, ResMut, Resource, With,
    bevy_ecs::{
        self,
        change_detection::Tick,
        entity::{Entities, EntityHashMap, EntityHashSet},
        query::QueryData,
    },
};
use nara_physics::{
    PhysicsInterpolation, PhysicsInterpolationSettings, RigidBodyMode,
    parented_collider_rotation_2d,
};
use nara_scene::{
    EntityIdentity, EntityOrderKey,
    components::RigidBody3d,
    spatial::{ChildOf, GlobalTransform, Transform},
};
use rapier2d::math::Vector;
use rapier2d::prelude::{
    ActiveCollisionTypes, ActiveEvents, ActiveHooks, ColliderBuilder, ColliderHandle, ColliderSet,
    ImpulseJointHandle, InteractionGroups, PhysicsWorld, RigidBodyBuilder, RigidBodyHandle,
    RigidBodyType, SharedShape,
};

use crate::{
    Ccd2d, CharacterMotor2d, Collider2d, CollisionGroups2d, CompoundBox2d, CompoundCollider2d,
    CompoundPart2d, ExternalImpulse2d, ExternalImpulseAtPoint2d, Joint2d, JointMotor2d,
    MassProperties2d, OneWayCollider2d, OneWayPassThrough2d, PhysicsDisablePolicy2d,
    PhysicsError2d, PhysicsMaterial, PhysicsPose2d, RigidBody2d, Sensor2d, Teleport2d, Velocity2d,
    dynamics::{ConsumedImpulses, DynamicsInput},
    native_groups, native_vector,
    one_way::{OneWayPhysicsHooks, OneWayState},
    positive_finite, scene_vector, validate_shape_pose,
};

mod areas;
mod checkpoint;
pub use checkpoint::PhysicsCheckpoint2d;
mod dirty;
pub(crate) use dirty::Membership;
mod events;
mod stepping;
pub(crate) use stepping::{step_physics, write_back_dynamic_state};

use areas::{AreaInputs, AreaState};
use stepping::registration_order;
mod interpolation;
mod origin;

use crate::events::PhysicsMessages2d;
use events::RapierEvents;
use interpolation::{PreviousPhysicsPose2d, same_planar_pose, same_rotation};
pub(crate) use interpolation::{interpolate_physics_transforms, restore_physics_transforms};
pub(crate) use origin::rebase_physics;

const GRAVITY_METERS_PER_SECOND_SQUARED: f32 = 9.81;

/// Sets the scale used for solver tolerances and default gravity. Insert before the first fixed
/// step. Bodies and custom gravity are still authored directly in scene units. A running world
/// keeps its original scale; changing this resource does not rescale authored or live data.
#[derive(Clone, Copy, Debug, PartialEq, Resource)]
pub struct Physics2dConfig {
    pixels_per_meter: f32,
}

impl Default for Physics2dConfig {
    fn default() -> Self {
        Self {
            pixels_per_meter: 1.0,
        }
    }
}

impl Physics2dConfig {
    pub fn with_pixels_per_meter(pixels_per_meter: f32) -> Result<Self, PhysicsError2d> {
        if !positive_finite(pixels_per_meter)
            || !(GRAVITY_METERS_PER_SECOND_SQUARED * pixels_per_meter).is_finite()
        {
            return Err(PhysicsError2d::InvalidPixelsPerMeter);
        }
        Ok(Self { pixels_per_meter })
    }

    #[must_use]
    pub const fn pixels_per_meter(&self) -> f32 {
        self.pixels_per_meter
    }
}

#[derive(Default)]
pub(super) struct WorldConfigWatch {
    world: Weak<()>,
    active: Option<Physics2dConfig>,
    warned_replacement: bool,
    warned_scale: bool,
}

pub(super) fn configure_world(
    config: Res<Physics2dConfig>,
    mut physics: ResMut<PhysicsWorld2d>,
    mut watch: Local<WorldConfigWatch>,
) {
    let same_world = std::ptr::eq(watch.world.as_ptr(), Arc::as_ptr(&physics.identity));
    if physics.configured {
        watch.active = Some(Physics2dConfig {
            pixels_per_meter: physics.pixels_per_meter(),
        });
    } else if same_world {
        // A checkpoint before the first step can select a different initial scale on replay.
        watch.active = None;
    }
    let running = watch.active.is_some();
    let active = *watch.active.get_or_insert(*config);
    if active != *config && !watch.warned_scale {
        watch.warned_scale = true;
        warn_config(
            "physics2d.scale-changed",
            "Ignored a 2D physics scale change after simulation started",
        );
    }
    if !physics.configured || !same_world {
        if running && !same_world && !watch.warned_replacement {
            watch.warned_replacement = true;
            warn_config(
                "physics2d.world-replaced",
                "The 2D physics world was replaced after simulation started; live solver state was lost",
            );
        }
        watch.world = Arc::downgrade(&physics.identity);
        physics.configured = true;
        physics.native.integration_parameters.length_unit = active.pixels_per_meter();
        if !physics.custom_gravity {
            physics.native.gravity =
                Vector::NEG_Y * (GRAVITY_METERS_PER_SECOND_SQUARED * active.pixels_per_meter());
        }
    }
}

fn warn_config(code: &str, message: &str) {
    emit_diagnostic_to_tracing(&Diagnostic {
        severity: DiagnosticSeverity::Warning,
        code: Some(code.into()),
        message: message.into(),
        location: None,
    });
}

/// The latest committed fixed-step physics state. Queries reuse the native acceleration structure.
///
/// Changes in ECS become queryable when the next [`crate::Physics2dSet::Step`] completes. Queries
/// made before that boundary use the previous step, or an empty world before the first step.
#[derive(Resource, Default)]
#[require(nara_app::FixedCheckpointRequirement("PhysicsWorld2d (nara_net/physics-2d)"))]
pub struct PhysicsWorld2d {
    pub(super) native: PhysicsWorld,
    pub(super) posture_residuals: EntityHashMap<[f64; 2]>,
    pub(super) pending_pushes: Vec<crate::character::PendingPush>,
    identity: Arc<()>,
    #[cfg(test)]
    synced_last_tick: usize,
    #[cfg(test)]
    written_back_last_tick: usize,
    #[cfg(test)]
    writeback_candidates_last_tick: usize,
    synchronized: bool,
    configured: bool,
    custom_gravity: bool,
    areas: AreaState,
    pub(super) one_way: OneWayState,
    bodies: EntityHashMap<BodyEntry>,
    retired_order: EntityHashMap<BodyOrder>,
    collider_entities: HashMap<ColliderHandle, Entity>,
    active_contacts: nara_physics::ContactLifecycle<Vec2>,
    pending_rebase_contacts: Vec<(nara_physics::ContactPair<Vec2>, bool)>,
    removed_colliders: Vec<ColliderHandle>,
    visual_bodies: Vec<Entity>,
    moving_bodies: Vec<Entity>,
    awake: Vec<Entity>,
    writeback: Vec<Entity>,
    velocity_kinematics: EntityHashSet,
    committed_tick: u64,
    errors: EntityHashMap<PhysicsError2d>,
    joints: EntityHashMap<JointEntry>,
    joint_errors: EntityHashMap<PhysicsError2d>,
}

/// Single shape data for drawing world-space debug outlines from the last completed step.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColliderGeometry2d<'a> {
    pub entity: Entity,
    pub shape: &'a Collider2d,
    pub pose: PhysicsPose2d,
    pub sensor: bool,
}

/// A compound collider's world pose and local shapes from the last completed step.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CompoundColliderGeometry2d<'a> {
    pub entity: Entity,
    pub pose: PhysicsPose2d,
    pub sensor: bool,
    spec: &'a CompoundCollider2d,
}

impl<'a> CompoundColliderGeometry2d<'a> {
    /// Borrows the local boxes for a box-only collider. See [`CompoundCollider2d::boxes`].
    #[must_use]
    pub fn boxes(&self) -> &'a [CompoundBox2d] {
        self.spec.boxes()
    }

    /// Compose each local pose with the collider's world pose.
    #[must_use]
    pub fn parts(&self) -> &'a [CompoundPart2d] {
        self.spec.parts()
    }
}

impl PhysicsWorld2d {
    #[must_use]
    pub fn pixels_per_meter(&self) -> f32 {
        self.native.integration_parameters.length_unit
    }

    /// World gravity in scene units per second squared.
    #[must_use]
    pub fn gravity(&self) -> Vec2 {
        scene_vector(self.native.gravity)
    }

    /// Sets finite gravity for the next tick and wakes sleeping bodies when it changes.
    pub fn set_gravity(&mut self, gravity: Vec2) -> Result<(), PhysicsError2d> {
        if !gravity.is_finite() {
            return Err(PhysicsError2d::InvalidGravity);
        }
        self.custom_gravity = true;
        let gravity = native_vector(gravity);
        if self.native.gravity != gravity {
            self.native.gravity = gravity;
            let native = &mut self.native;
            let active: Vec<_> = native
                .bodies
                .iter()
                .filter_map(|(handle, body)| body.is_enabled().then_some(handle))
                .collect();
            for handle in active {
                native.wake_up(handle, true);
            }
        }
        Ok(())
    }

    /// Reports why the last step rejected a body or area input. Repairing ECS inputs admits it on a later tick.
    #[must_use]
    pub fn body_error(&self, entity: Entity) -> Option<PhysicsError2d> {
        self.errors
            .get(&entity)
            .or_else(|| self.areas.errors.get(&entity))
            .copied()
    }

    /// Reports why a joint owner was excluded by the last step. Physics retries it each tick.
    #[must_use]
    pub fn joint_error(&self, owner: Entity) -> Option<PhysicsError2d> {
        self.joint_errors.get(&owner).copied()
    }

    /// Whether the joint on this entity is present after the last step.
    #[must_use]
    pub fn contains_joint(&self, owner: Entity) -> bool {
        self.joints.contains_key(&owner)
    }

    /// Iterates committed single shapes, including sensors. See [`Self::compound_colliders`]
    /// for compound shapes.
    pub fn colliders(&self) -> impl Iterator<Item = ColliderGeometry2d<'_>> {
        self.bodies.iter().filter_map(|(&entity, entry)| {
            if entry.parked {
                return None;
            }
            let entry = entry.collider.as_ref()?;
            let ColliderSpec::Primitive(shape) = &entry.spec else {
                return None;
            };
            let collider = self.native.colliders.get(entry.handle)?;
            Some(ColliderGeometry2d {
                entity,
                shape,
                pose: PhysicsPose2d::from_native(collider.position()),
                sensor: collider.is_sensor(),
            })
        })
    }

    /// Iterates committed compound geometry, including sensors.
    pub fn compound_colliders(&self) -> impl Iterator<Item = CompoundColliderGeometry2d<'_>> + '_ {
        self.bodies.iter().filter_map(|(&entity, entry)| {
            if entry.parked {
                return None;
            }
            let entry = entry.collider.as_ref()?;
            let ColliderSpec::Compound(spec) = &entry.spec else {
                return None;
            };
            let collider = self.native.colliders.get(entry.handle)?;
            Some(CompoundColliderGeometry2d {
                entity,
                pose: PhysicsPose2d::from_native(collider.position()),
                sensor: collider.is_sensor(),
                spec,
            })
        })
    }

    pub(super) fn collider_entity(&self, handle: ColliderHandle) -> Option<Entity> {
        self.collider_entities.get(&handle).copied()
    }

    #[cfg(feature = "debug-draw")]
    pub(super) fn committed_collider(
        &self,
        entity: Entity,
    ) -> Option<&rapier2d::prelude::Collider> {
        let handle = self.bodies.get(&entity)?.collider.as_ref()?.handle;
        self.native.colliders.get(handle).filter(|c| c.is_enabled())
    }

    /// The committed ordering key. Generated tilemap colliders use the map identity and
    /// their grid slot so rebuilding them preserves the order across different ECS IDs.
    pub fn body_order_key(&self, entity: Entity) -> (EntityOrderKey, Option<usize>) {
        entity_order(&self.bodies, &self.retired_order, entity)
    }

    pub(super) fn body_handle(&self, entity: Entity) -> Option<RigidBodyHandle> {
        self.bodies.get(&entity).map(|entry| entry.handle)
    }

    /// The last committed world pose, including collider-only and parked entities.
    #[must_use]
    pub fn body_pose(&self, entity: Entity) -> Option<PhysicsPose2d> {
        let body = self.native.bodies.get(self.body_handle(entity)?)?;
        Some(PhysicsPose2d::from_native(body.position()))
    }

    pub(super) fn record_character_target(
        &mut self,
        entity: Entity,
        before: Transform,
        target: PhysicsPose2d,
        written: Transform,
    ) {
        if let Some(entry) = self.bodies.get_mut(&entity) {
            entry.pose.character_target = Some(MotorTarget {
                before,
                target,
                written,
            });
        }
    }

    pub(super) fn motor_base(&self, entity: Entity, local: &Transform) -> PhysicsPose2d {
        if let Some(entry) = self.bodies.get(&entity)
            && same_rotation(local.rotation, entry.accepted.rotation)
        {
            PhysicsPose2d::new(local.xy(), entry.pose.current.rotation)
        } else {
            PhysicsPose2d::from_transform(local)
        }
    }

    fn step_native<'a>(
        &'a mut self,
        dt: f32,
        passes: &'a (dyn Fn(Entity) -> Option<&'a OneWayPassThrough2d> + Send + Sync),
        events: &impl rapier2d::pipeline::EventHandler,
    ) {
        let hooks = OneWayPhysicsHooks {
            state: &self.one_way,
            passes,
            dt,
        };
        self.native.integration_parameters.dt = dt;
        self.native.step_with_events(&hooks, events);
    }

    fn synchronize(
        &mut self,
        input: BodyInputItem<'_, '_>,
        default_mode: PhysicsInterpolation,
    ) -> Result<ConsumedImpulses, PhysicsError2d> {
        let entity = input.entity;
        let local = input.local.ok_or(PhysicsError2d::MissingBodyTransform)?;
        let motion = input.kind.copied().unwrap_or_default().mode;
        if (motion.requires_root() || input.motor) && reserves_pose_3d(input.body_3d) {
            return Err(PhysicsError2d::ConflictingPoseWriters);
        }
        if !local.xy().is_finite() || !local.rotation.is_finite() {
            return Err(PhysicsError2d::InvalidPose);
        }
        if input.parented && motion.requires_root() {
            return Err(if motion == RigidBodyMode::Dynamic {
                PhysicsError2d::ParentedDynamic
            } else {
                PhysicsError2d::ParentedVelocityKinematic
            });
        }
        let body_type = match motion {
            RigidBodyMode::Static => RigidBodyType::Fixed,
            RigidBodyMode::KinematicPosition => RigidBodyType::KinematicPositionBased,
            RigidBodyMode::KinematicVelocity => RigidBodyType::KinematicVelocityBased,
            RigidBodyMode::Dynamic => RigidBodyType::Dynamic,
        };

        input.dynamics.validate()?;
        let mass = input.mass.copied();
        if let Some(mass) = mass {
            mass.validate()?;
        }
        if body_type.is_dynamic()
            && (input.collider.is_some_and(Collider2d::is_line)
                || input.compound.is_some_and(|spec| spec.massless))
        {
            return Err(PhysicsError2d::MasslessDynamicCollider);
        }
        let material = input.material.copied().unwrap_or_default();
        if !material.is_valid() {
            return Err(PhysicsError2d::InvalidMaterial);
        }
        let one_way = input.one_way.map(|one_way| one_way.surface()).transpose()?;
        let settings = ColliderSettings {
            sensor: input.sensor,
            hooks: if one_way.is_some() {
                ActiveHooks::MODIFY_SOLVER_CONTACTS | ActiveHooks::FILTER_CONTACT_PAIRS
            } else {
                ActiveHooks::empty()
            },
            groups: native_groups(input.groups.copied().unwrap_or_default()),
            material,
        };

        let prior = self.bodies.get(&entity);
        let prior_body = prior.map(|entry| &self.native.bodies[entry.handle]);
        let motor = prior
            .and_then(|entry| entry.pose.character_target.as_ref())
            .filter(|target| !input.teleport && same_planar_pose(local, &target.written));
        let edited_input = motor.map_or(local, |motor| &motor.before);
        let edited = prior.is_some_and(|entry| !same_planar_pose(edited_input, &entry.accepted));
        let mode = input.interpolation.copied().unwrap_or(default_mode);
        let velocity_driven = motion == RigidBodyMode::KinematicVelocity;
        let resumed = prior.is_some_and(|entry| entry.parked);
        let reposition = resumed || motion.should_reposition(edited, input.teleport, mode);
        let parent_axes = if input.parented {
            let (origin, x, y, _) = input
                .global
                .ok_or(PhysicsError2d::MissingBodyTransform)?
                .affine_2d_axes();
            Some(Affine2::from_cols(x, y, origin))
        } else {
            None
        };
        let parent_changed = prior.is_some_and(|entry| {
            entry.parent_axes != parent_axes
                || input.parented && entry.accepted.scale.truncate() != local.scale.truncate()
        });
        let matching_body = prior_body.filter(|body| body.body_type() == body_type);
        let update_pose = matching_body.is_none()
            || reposition
            || !(motion.requires_root() || !edited && motor.is_none() && !parent_changed);
        let local_target = if let Some(motor) = motor {
            motor.target
        } else if update_pose
            && prior.is_none_or(|entry| {
                input.teleport || resumed || !same_rotation(local.rotation, entry.accepted.rotation)
            })
        {
            PhysicsPose2d::from_transform(local)
        } else {
            PhysicsPose2d::new(
                local.xy(),
                prior.map_or(0.0, |entry| entry.local_target.rotation),
            )
        };
        let pose = match prior_body {
            Some(body) if !update_pose => {
                if body_type == RigidBodyType::KinematicPositionBased {
                    *body.next_position()
                } else {
                    *body.position()
                }
            }
            _ => {
                let pose = if let Some(axes) = parent_axes {
                    let angle = parented_collider_rotation_2d(axes, local.scale.truncate())
                        .ok_or(PhysicsError2d::InvalidPose)?;
                    PhysicsPose2d::new(axes.translation, angle)
                } else {
                    local_target
                };
                pose.native()?
            }
        };

        let prior_collider = prior.and_then(|entry| entry.collider.as_ref());
        let prior_spec = prior_collider.map(|entry| &entry.spec);
        let has_collider = input.collider.is_some() || input.compound.is_some();
        let replacement = match (input.collider, input.compound) {
            (Some(_), Some(_)) => {
                return Err(PhysicsError2d::ConflictingColliders);
            }
            (Some(spec), None) if !matches!(prior_spec, Some(ColliderSpec::Primitive(previous)) if spec == previous) => {
                Some((ColliderSpec::Primitive(spec.clone()), spec.native_shape()?))
            }
            (None, Some(spec)) if !matches!(prior_spec, Some(ColliderSpec::Compound(previous)) if spec == previous) => {
                Some((ColliderSpec::Compound(spec.clone()), spec.shape.clone()))
            }
            _ => None,
        };
        let pose_changed = prior_body.is_some_and(|body| body.position() != &pose);
        if has_collider && (replacement.is_some() || pose_changed) {
            if let Some(spec) = input.compound {
                spec.validate_world_edges(&pose)?;
            }
            if let Some((_, shape)) = &replacement {
                validate_shape_pose(shape, &pose)?;
            } else if let Some(collider) = prior_collider {
                validate_shape_pose(self.native.colliders[collider.handle].shared_shape(), &pose)?;
            }
        }

        let order = input.order_key();
        let initial_pose = if motion.requires_root() {
            PhysicsPose2d::from_native(&pose)
        } else {
            local_target
        };
        let entry = self.bodies.entry(entity).or_insert_with(|| BodyEntry {
            handle: self.native.insert_body(
                RigidBodyBuilder::new(body_type)
                    .pose(pose)
                    .user_data(entity.to_bits().into()),
            ),
            collider: None,
            parked: false,
            explicit_body: input.kind.is_some(),
            pose: PreviousPhysicsPose2d::new(initial_pose),
            accepted: *local,
            written: None,
            local_target,
            parent_axes,
            order,
        });
        entry.order = order;
        entry.explicit_body = input.kind.is_some();
        if resumed {
            entry.parked = false;
            entry.pose = PreviousPhysicsPose2d::new(initial_pose);
            let body = &mut self.native.bodies[entry.handle];
            body.set_enabled(true);
            body.wake_up(true);
            if let Some(collider) = &entry.collider {
                self.native.colliders[collider.handle].set_enabled(true);
            }
        }
        if velocity_driven {
            self.velocity_kinematics.insert(entity);
        } else {
            self.velocity_kinematics.remove(&entity);
        }
        let body = &self.native.bodies[entry.handle];
        let type_changed = body.body_type() != body_type;
        if update_pose || !edited {
            entry.accepted = *local;
        }
        if update_pose {
            entry.local_target = local_target;
        }
        entry.parent_axes = parent_axes;
        if type_changed && body_type == RigidBodyType::Fixed {
            // Freeze the last effective commit tick when leaving the moving body set.
            entry.pose.tick = self.committed_tick;
        }
        entry.pose.snap |= reposition || type_changed || edited && !motion.requires_root();
        entry.pose.character_target = None;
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
        let mass_changed = resumed
            || type_changed
            || shape_changed
            || entry
                .collider
                .as_ref()
                .is_some_and(|collider| !has_collider || collider.mass != mass);
        if let Some((spec, shape)) = replacement {
            let handle = if let Some(collider) = &entry.collider {
                self.one_way.invalidate_geometry(collider.handle, entity);
                self.native.colliders[collider.handle].set_shape(shape);
                collider.handle
            } else {
                let handle = settings.insert(&mut self.native, entity, entry.handle, shape);
                self.collider_entities.insert(handle, entity);
                handle
            };
            entry.collider = Some(BodyCollider {
                spec,
                handle,
                mass: None,
            });
        } else if !has_collider && let Some(collider) = entry.collider.take() {
            self.one_way.set_surface(collider.handle, None);
            self.native.remove_collider(collider.handle);
            self.removed_colliders.push(collider.handle);
        }
        if let Some(collider) = &mut entry.collider {
            if body_type.is_dynamic() && (shape_changed || type_changed || reposition) {
                self.areas.moved_colliders.push(collider.handle);
            }
            let surface_changed = self.one_way.surface(collider.handle) != one_way;
            self.one_way.set_surface(collider.handle, one_way);
            settings.update(&mut self.native.colliders, collider.handle, surface_changed);
            if mass_changed {
                let native = &mut self.native.colliders[collider.handle];
                if let Some(spec) = mass {
                    native.set_mass_properties(spec.native(native.shape())?);
                } else {
                    native.set_density(1.0);
                }
                collider.mass = mass;
            }
        }
        input
            .dynamics
            .synchronize(&mut self.native, entry.handle, mass_changed)
    }

    fn synchronize_joints(&mut self, joints: &JointInputs, ordered: &mut Vec<Entity>) {
        self.joint_errors.clear();
        ordered.extend(self.joints.keys().filter(|&&owner| !joints.contains(owner)));
        ordered.sort_unstable_by_key(|owner| registration_order((self.joints[owner].order, None)));
        for owner in ordered.drain(..) {
            if let Some(entry) = self.joints.remove(&owner) {
                entry.retire(&mut self.native);
            }
        }

        ordered.extend(joints.iter().map(|(owner, ..)| owner));
        let order =
            |owner| EntityOrderKey::new(owner, joints.get(owner).ok().and_then(|(.., id)| id));
        ordered.sort_unstable_by_key(|&owner| registration_order((order(owner), None)));
        for owner in ordered.drain(..) {
            let Ok((_, &joint, motor, identity)) = joints.get(owner) else {
                continue;
            };
            let motor = motor.copied();
            let order = EntityOrderKey::new(owner, identity);
            if let Some(entry) = self.joints.get_mut(&owner)
                && entry.spec == joint
                && entry.motor == motor
                && self
                    .bodies
                    .get(&joint.first)
                    .is_some_and(|body| !body.parked)
                && self
                    .bodies
                    .get(&joint.second)
                    .is_some_and(|body| !body.parked)
                && self.native.impulse_joints.contains(entry.handle)
            {
                entry.order = order;
                continue;
            }
            if let Some(entry) = self.joints.remove(&owner) {
                entry.retire(&mut self.native);
            }
            match self.insert_joint(joint, motor, order) {
                Ok(entry) => {
                    self.joints.insert(owner, entry);
                }
                Err(error) => {
                    self.joint_errors.insert(owner, error);
                }
            }
        }
    }

    fn insert_joint(
        &mut self,
        joint: Joint2d,
        motor: Option<JointMotor2d>,
        order: EntityOrderKey,
    ) -> Result<JointEntry, PhysicsError2d> {
        if joint.first == joint.second {
            return Err(PhysicsError2d::JointSameBody);
        }
        let endpoint = |entity| {
            self.bodies
                .get(&entity)
                .filter(|body| !body.parked)
                .map(|body| body.handle)
                .ok_or(PhysicsError2d::JointBodyUnavailable(entity))
        };
        let first = endpoint(joint.first)?;
        let second = endpoint(joint.second)?;
        let handle = self
            .native
            .insert_impulse_joint(first, second, joint.native(motor)?);
        if !joint.contacts_enabled {
            refresh_joint_contacts(&mut self.native, [first, second]);
        }
        Ok(JointEntry {
            spec: joint,
            motor,
            handle,
            order,
        })
    }

    fn park_body(&mut self, entity: Entity) {
        self.retire_character_passages(entity);
        self.velocity_kinematics.remove(&entity);
        let entry = self.bodies.get_mut(&entity).unwrap();
        entry.parked = true;
        let body = &mut self.native.bodies[entry.handle];
        body.reset_forces(false);
        body.reset_torques(false);
        // Rapier sleep clears both linear and angular velocity.
        body.sleep();
        body.set_enabled(false);
        if let Some(collider) = &entry.collider {
            self.one_way.set_surface(collider.handle, None);
            self.native.colliders[collider.handle].set_enabled(false);
        }
    }

    fn retire_body(&mut self, entity: Entity) {
        self.posture_residuals.remove(&entity);
        self.retire_character_passages(entity);
        self.velocity_kinematics.remove(&entity);
        if let Some(entry) = self.bodies.remove(&entity) {
            self.retired_order.insert(entity, entry.order);
            if let Some(collider) = &entry.collider {
                self.one_way.set_surface(collider.handle, None);
            }
            entry.retire(&mut self.native, &mut self.removed_colliders);
        }
    }

    fn forget_removed_colliders(&mut self) {
        for handle in self.removed_colliders.drain(..) {
            self.collider_entities.remove(&handle);
        }
        self.retired_order.clear();
    }
}

type JointInputs<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static Joint2d,
        Option<&'static JointMotor2d>,
        Option<&'static EntityIdentity>,
    ),
>;

#[derive(Clone)]
struct JointEntry {
    order: EntityOrderKey,
    spec: Joint2d,
    motor: Option<JointMotor2d>,
    handle: ImpulseJointHandle,
}

impl JointEntry {
    fn retire(&self, native: &mut PhysicsWorld) {
        // The native world also removes joints when either body is retired.
        if let Some(joint) = native.impulse_joints.remove(self.handle, true)
            && !joint.data.contacts_enabled()
        {
            refresh_joint_contacts(native, [joint.body1(), joint.body2()]);
        }
    }
}

fn refresh_joint_contacts(native: &mut PhysicsWorld, bodies: [RigidBodyHandle; 2]) {
    for handle in bodies {
        for &collider in native.bodies[handle].colliders() {
            let collider = &mut native.colliders[collider];
            refresh_contacts(collider);
        }
    }
}

fn refresh_contacts(collider: &mut rapier2d::prelude::Collider) {
    // Rapier skips pair updates for sleeping bodies and may recycle unchanged manifolds.
    // A groups edit invalidates an existing pair and wakes its connected bodies.
    let groups = collider.collision_groups();
    collider.set_collision_groups(InteractionGroups::new(
        !groups.memberships,
        groups.filter,
        groups.test_mode,
    ));
    collider.set_collision_groups(groups);
}

#[derive(Clone)]
struct BodyEntry {
    handle: RigidBodyHandle,
    parked: bool,
    explicit_body: bool,
    collider: Option<BodyCollider>,
    pose: PreviousPhysicsPose2d,
    accepted: Transform,
    written: Option<TransformWrite>,
    local_target: PhysicsPose2d,
    parent_axes: Option<Affine2>,
    order: BodyOrder,
}

#[derive(Clone, Copy)]
struct TransformWrite {
    snapshot: Transform,
    tick: Tick,
}

#[derive(Clone, Copy)]
struct MotorTarget {
    before: Transform,
    target: PhysicsPose2d,
    written: Transform,
}

pub(super) fn reserves_pose_3d(body: Option<&RigidBody3d>) -> bool {
    body.is_some_and(|body| body.mode != RigidBodyMode::Static)
}

type BodyOrder = (EntityOrderKey, Option<usize>);

fn entity_order(
    bodies: &EntityHashMap<BodyEntry>,
    retired: &EntityHashMap<BodyOrder>,
    entity: Entity,
) -> BodyOrder {
    bodies
        .get(&entity)
        .map(|entry| entry.order)
        .or_else(|| retired.get(&entity).copied())
        .unwrap_or((EntityOrderKey::Runtime(entity), None))
}

impl BodyEntry {
    fn retire(&self, native: &mut PhysicsWorld, removed_colliders: &mut Vec<ColliderHandle>) {
        native.remove_body(self.handle);
        if let Some(collider) = &self.collider {
            removed_colliders.push(collider.handle);
        }
    }
}

#[derive(Clone)]
struct BodyCollider {
    spec: ColliderSpec,
    handle: ColliderHandle,
    mass: Option<MassProperties2d>,
}

#[derive(Clone)]
/// Collider definition in the committed solver, which can lag a pending ECS edit.
pub enum ColliderSpec {
    Primitive(Collider2d),
    Compound(CompoundCollider2d),
}

#[derive(QueryData)]
pub(super) struct BodyInput {
    entity: Entity,
    identity: Option<&'static EntityIdentity>,
    tilemap_order: Option<&'static crate::tilemap::TilemapColliderOrder>,
    local: Option<&'static Transform>,
    global: Option<&'static GlobalTransform>,
    kind: Option<&'static RigidBody2d>,
    body_3d: Option<&'static RigidBody3d>,
    collider: Option<&'static Collider2d>,
    compound: Option<&'static CompoundCollider2d>,
    groups: Option<&'static CollisionGroups2d>,
    material: Option<&'static PhysicsMaterial>,
    one_way: Option<&'static OneWayCollider2d>,
    mass: Option<&'static MassProperties2d>,
    interpolation: Option<&'static PhysicsInterpolation>,
    dynamics: DynamicsInput,
    ccd: Has<Ccd2d>,
    motor: Has<CharacterMotor2d>,
    parented: Has<ChildOf>,
    sensor: Has<Sensor2d>,
    teleport: Has<Teleport2d>,
}

impl BodyInputItem<'_, '_> {
    fn order_key(&self) -> BodyOrder {
        self.tilemap_order.map_or_else(
            || (EntityOrderKey::new(self.entity, self.identity), None),
            |order| (order.0, Some(order.1)),
        )
    }
}

struct ColliderSettings {
    sensor: bool,
    hooks: ActiveHooks,
    groups: InteractionGroups,
    material: PhysicsMaterial,
}

impl ColliderSettings {
    fn insert(
        &self,
        native: &mut PhysicsWorld,
        entity: Entity,
        parent: RigidBodyHandle,
        shape: SharedShape,
    ) -> ColliderHandle {
        let pair_types = ActiveCollisionTypes::default()
            | ActiveCollisionTypes::KINEMATIC_FIXED
            | ActiveCollisionTypes::KINEMATIC_KINEMATIC;
        let builder = ColliderBuilder::new(shape)
            .user_data(entity.to_bits().into())
            .sensor(self.sensor)
            .collision_groups(self.groups)
            .friction(self.material.friction)
            .restitution(self.material.restitution)
            .active_collision_types(pair_types)
            .active_hooks(self.hooks)
            .active_events(ActiveEvents::COLLISION_EVENTS | ActiveEvents::CONTACT_FORCE_EVENTS)
            .contact_force_event_threshold(0.0);
        native.insert_collider(builder, Some(parent))
    }

    fn update(&self, colliders: &mut ColliderSet, handle: ColliderHandle, surface_changed: bool) {
        let collider = &colliders[handle];
        if surface_changed
            || collider.active_hooks() != self.hooks
            || collider.is_sensor() != self.sensor
            || collider.collision_groups() != self.groups
            || collider.friction() != self.material.friction
            || collider.restitution() != self.material.restitution
        {
            let collider = &mut colliders[handle];
            collider.set_sensor(self.sensor);
            collider.set_active_hooks(self.hooks);
            if surface_changed && collider.collision_groups() == self.groups {
                refresh_contacts(collider);
            } else {
                collider.set_collision_groups(self.groups);
            }
            collider.set_friction(self.material.friction);
            collider.set_restitution(self.material.restitution);
        }
    }
}

type BodyFilter = Or<(
    With<RigidBody2d>,
    With<Collider2d>,
    With<CompoundCollider2d>,
)>;

pub(super) fn warn_rejection(entity: Entity, kind: &str, error: PhysicsError2d) {
    emit_diagnostic_to_tracing(&Diagnostic {
        severity: DiagnosticSeverity::Warning,
        code: Some("physics2d.rejected-input".into()),
        message: format!("Rejected 2D physics {kind} on {entity}: {error}"),
        location: None,
    });
}

#[derive(Default)]
pub(super) struct RejectionWarnings(pub(super) EntityHashSet);

impl RejectionWarnings {
    pub(super) fn report(&mut self, entity: Entity, kind: &str, error: PhysicsError2d) {
        if self.0.insert(entity) {
            warn_rejection(entity, kind, error);
        }
    }
}
