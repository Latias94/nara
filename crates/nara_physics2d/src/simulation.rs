use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Weak},
};

use nara_app::{FixedTime, diagnostics::emit_diagnostic_to_tracing};
use nara_core::{Diagnostic, DiagnosticSeverity, Vec2};
use nara_ecs::{
    Commands, Entity, Has, Local, Or, Query, Res, ResMut, Resource, With,
    bevy_ecs::{
        self,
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
    spatial::{ChildOf, GlobalTransform2d, Transform2d},
};
use rapier2d::math::Vector;
use rapier2d::prelude::{
    ActiveCollisionTypes, ActiveEvents, ActiveHooks, ColliderBuilder, ColliderHandle, ColliderSet,
    ImpulseJointHandle, InteractionGroups, PhysicsWorld, RigidBodyBuilder, RigidBodyHandle,
    RigidBodyType, SharedShape,
};

use crate::{
    Ccd2d, Collider2d, ColliderShape2d, CollisionGroups2d, CompoundBox2d, CompoundCollider2d,
    ExternalImpulse2d, ExternalImpulseAtPoint2d, Joint2d, MassProperties2d, OneWayCollider2d,
    OneWayPassThrough2d, PhysicsError2d, PhysicsMaterial2d, PhysicsPose2d, RigidBody2d, Sensor2d,
    Teleport2d, Velocity2d,
    dynamics::{ConsumedImpulses, DynamicsInput},
    native_groups, native_vector,
    one_way::{OneWayPhysicsHooks, OneWayState},
    positive_finite, scene_vector, validate_shape_pose,
};

mod areas;
mod events;

use areas::{AreaInputs, AreaState};
mod interpolation;

use crate::events::PhysicsMessages2d;
use events::RapierEvents;
use interpolation::PreviousPhysicsPose2d;
pub(crate) use interpolation::{interpolate_physics_transforms, restore_physics_transforms};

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
    let running = watch.active.is_some();
    let active = *watch.active.get_or_insert(*config);
    if active != *config && !watch.warned_scale {
        watch.warned_scale = true;
        warn_config(
            "physics2d.scale-changed",
            "Ignored a 2D physics scale change after simulation started",
        );
    }
    if !std::ptr::eq(watch.world.as_ptr(), Arc::as_ptr(&physics.identity)) {
        if running && !watch.warned_replacement {
            watch.warned_replacement = true;
            warn_config(
                "physics2d.world-replaced",
                "The 2D physics world was replaced after simulation started; live solver state was lost",
            );
        }
        watch.world = Arc::downgrade(&physics.identity);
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
pub struct PhysicsWorld2d {
    pub(super) native: PhysicsWorld,
    identity: Arc<()>,
    custom_gravity: bool,
    areas: AreaState,
    pub(super) one_way: OneWayState,
    bodies: EntityHashMap<BodyEntry>,
    collider_entities: HashMap<ColliderHandle, Entity>,
    active_contacts: HashMap<(Entity, Entity, bool), nara_physics::ContactPair<Vec2>>,
    removed_colliders: Vec<ColliderHandle>,
    visual_bodies: Vec<Entity>,
    moving_bodies: Vec<Entity>,
    errors: EntityHashMap<PhysicsError2d>,
    joints: EntityHashMap<JointEntry>,
    joint_errors: EntityHashMap<PhysicsError2d>,
}

/// Primitive shape data for drawing world-space debug outlines from the last completed step.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColliderGeometry2d {
    pub entity: Entity,
    pub shape: Collider2d,
    pub pose: PhysicsPose2d,
    pub sensor: bool,
}

/// A compound collider's world pose and local boxes from the last completed step.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CompoundColliderGeometry2d<'a> {
    pub entity: Entity,
    pub pose: PhysicsPose2d,
    pub sensor: bool,
    boxes: &'a [CompoundBox2d],
}

impl<'a> CompoundColliderGeometry2d<'a> {
    /// Borrows the local boxes. Apply `pose` to draw them in world space.
    #[must_use]
    pub fn boxes(&self) -> &'a [CompoundBox2d] {
        self.boxes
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
            self.native.wake_up_all(true);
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

    /// Iterates committed primitive shapes, including sensors. See [`Self::compound_colliders`]
    /// for compound shapes.
    pub fn colliders(&self) -> impl Iterator<Item = ColliderGeometry2d> + '_ {
        self.bodies.iter().filter_map(|(&entity, entry)| {
            let entry = entry.collider.as_ref()?;
            let shape = match &entry.spec {
                ColliderSpec::Primitive(shape)
                | ColliderSpec::Extended(ColliderShape2d::Primitive(shape)) => *shape,
                _ => return None,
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
            let entry = entry.collider.as_ref()?;
            let ColliderSpec::Compound(spec) = &entry.spec else {
                return None;
            };
            let collider = self.native.colliders.get(entry.handle)?;
            Some(CompoundColliderGeometry2d {
                entity,
                pose: PhysicsPose2d::from_native(collider.position()),
                sensor: collider.is_sensor(),
                boxes: spec.boxes(),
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
        self.native.colliders.get(handle)
    }

    pub(super) fn entity_order(&self, entity: Entity) -> EntityOrderKey {
        self.bodies[&entity].order
    }

    pub(super) fn body_handle(&self, entity: Entity) -> Option<RigidBodyHandle> {
        self.bodies.get(&entity).map(|entry| entry.handle)
    }

    /// The last committed world pose, including collider-only entities.
    #[must_use]
    pub fn body_pose(&self, entity: Entity) -> Option<PhysicsPose2d> {
        let body = self.native.bodies.get(self.body_handle(entity)?)?;
        Some(PhysicsPose2d::from_native(body.position()))
    }

    pub(super) fn record_character_target(
        &mut self,
        entity: Entity,
        base: PhysicsPose2d,
        target: PhysicsPose2d,
    ) {
        if let Some(entry) = self.bodies.get_mut(&entity)
            && base == entry.pose.current
        {
            entry.pose.character_target = Some(target);
        }
    }

    fn step_native(
        &mut self,
        dt: f32,
        passes: &BTreeMap<Entity, &OneWayPassThrough2d>,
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
        let (local, global) = input
            .local
            .zip(input.global)
            .ok_or(PhysicsError2d::MissingBodyTransform)?;
        let motion = input.kind.copied().unwrap_or_default().mode;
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
        if body_type.is_dynamic() && input.extended.is_some_and(ColliderShape2d::is_line) {
            return Err(PhysicsError2d::MasslessDynamicCollider);
        }
        let material = input.material.copied().unwrap_or_default();
        material.validate()?;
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
        let local_pose = PhysicsPose2d::from_transform(local);
        let edited = prior.is_some_and(|entry| {
            local_pose != entry.pose.current && Some(local_pose) != entry.pose.character_target
        });
        let mode = input.interpolation.copied().unwrap_or(default_mode);
        let velocity_driven = motion == RigidBodyMode::KinematicVelocity;
        let reposition = motion.should_reposition(edited, input.teleport, mode);
        let pose = match prior_body {
            Some(body)
                if body.body_type() == body_type
                    && (body.is_dynamic() || velocity_driven)
                    && !reposition =>
            {
                *body.position()
            }
            _ => input.authored_pose(local, global)?.native()?,
        };

        let prior_collider = prior.and_then(|entry| entry.collider.as_ref());
        let prior_spec = prior_collider.map(|entry| &entry.spec);
        let has_collider =
            input.collider.is_some() || input.extended.is_some() || input.compound.is_some();
        let replacement = match (input.collider, input.extended, input.compound) {
            (Some(_), Some(_), _) | (_, Some(_), Some(_)) | (Some(_), _, Some(_)) => {
                return Err(PhysicsError2d::ConflictingColliders);
            }
            (Some(spec), None, None) if !matches!(prior_spec, Some(ColliderSpec::Primitive(previous)) if spec == previous) => {
                Some((ColliderSpec::Primitive(*spec), spec.native_shape()?))
            }
            (None, Some(spec), None) if !matches!(prior_spec, Some(ColliderSpec::Extended(previous)) if spec == previous) => {
                Some((ColliderSpec::Extended(spec.clone()), spec.native_shape()?))
            }
            (None, None, Some(spec)) if !matches!(prior_spec, Some(ColliderSpec::Compound(previous)) if spec == previous) => {
                Some((ColliderSpec::Compound(spec.clone()), spec.shape.clone()))
            }
            _ => None,
        };
        if let Some((_, shape)) = &replacement {
            validate_shape_pose(shape, &pose)?;
        } else if has_collider
            && let Some(collider) = prior_collider
            && prior_body.is_some_and(|body| body.position() != &pose)
        {
            validate_shape_pose(self.native.colliders[collider.handle].shared_shape(), &pose)?;
        }

        let order = EntityOrderKey::new(entity, input.identity);
        let entry = self.bodies.entry(entity).or_insert_with(|| BodyEntry {
            handle: self
                .native
                .insert_body(RigidBodyBuilder::new(body_type).pose(pose)),
            collider: None,
            pose: PreviousPhysicsPose2d::new(local_pose),
            order,
        });
        entry.order = order;
        let body = &self.native.bodies[entry.handle];
        let type_changed = body.body_type() != body_type;
        entry.pose.snap |= edited || type_changed || input.teleport;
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
        let mass_changed = type_changed
            || shape_changed
            || entry
                .collider
                .as_ref()
                .is_some_and(|collider| !has_collider || collider.mass != mass);
        if let Some((spec, shape)) = replacement {
            let handle = if let Some(collider) = &entry.collider {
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

    fn synchronize_joints(
        &mut self,
        joints: &Query<(Entity, &Joint2d)>,
        ordered: &mut Vec<Entity>,
    ) {
        self.joint_errors.clear();
        ordered.extend(self.joints.keys().filter(|&&owner| !joints.contains(owner)));
        ordered.sort_unstable_by_key(entity_order);
        for owner in ordered.drain(..) {
            if let Some(entry) = self.joints.remove(&owner) {
                entry.retire(&mut self.native);
            }
        }

        ordered.extend(joints.iter().map(|(owner, _)| owner));
        ordered.sort_unstable_by_key(entity_order);
        for owner in ordered.drain(..) {
            let Ok((_, &joint)) = joints.get(owner) else {
                continue;
            };
            if self.joints.get(&owner).is_some_and(|entry| {
                entry.spec == joint && self.native.impulse_joints.contains(entry.handle)
            }) {
                continue;
            }
            if let Some(entry) = self.joints.remove(&owner) {
                entry.retire(&mut self.native);
            }
            match self.insert_joint(joint) {
                Ok(entry) => {
                    self.joints.insert(owner, entry);
                }
                Err(error) => {
                    self.joint_errors.insert(owner, error);
                }
            }
        }
    }

    fn insert_joint(&mut self, joint: Joint2d) -> Result<JointEntry, PhysicsError2d> {
        if joint.first == joint.second {
            return Err(PhysicsError2d::JointSameBody);
        }
        let first = self
            .body_handle(joint.first)
            .ok_or(PhysicsError2d::JointBodyUnavailable(joint.first))?;
        let second = self
            .body_handle(joint.second)
            .ok_or(PhysicsError2d::JointBodyUnavailable(joint.second))?;
        let handle = self
            .native
            .insert_impulse_joint(first, second, joint.native()?);
        if !joint.contacts_enabled {
            refresh_joint_contacts(&mut self.native, [first, second]);
        }
        Ok(JointEntry {
            spec: joint,
            handle,
        })
    }

    fn retire_body(&mut self, entity: Entity) {
        self.retire_character_passages(entity);
        if let Some(entry) = self.bodies.remove(&entity) {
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
    }
}

struct JointEntry {
    spec: Joint2d,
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

struct BodyEntry {
    handle: RigidBodyHandle,
    collider: Option<BodyCollider>,
    pose: PreviousPhysicsPose2d,
    order: EntityOrderKey,
}

impl BodyEntry {
    fn retire(&self, native: &mut PhysicsWorld, removed_colliders: &mut Vec<ColliderHandle>) {
        native.remove_body(self.handle);
        if let Some(collider) = &self.collider {
            removed_colliders.push(collider.handle);
        }
    }
}

struct BodyCollider {
    spec: ColliderSpec,
    handle: ColliderHandle,
    mass: Option<MassProperties2d>,
}

enum ColliderSpec {
    Primitive(Collider2d),
    Extended(ColliderShape2d),
    Compound(CompoundCollider2d),
}

#[derive(QueryData)]
pub(super) struct BodyInput {
    entity: Entity,
    identity: Option<&'static EntityIdentity>,
    local: Option<&'static Transform2d>,
    global: Option<&'static GlobalTransform2d>,
    kind: Option<&'static RigidBody2d>,
    collider: Option<&'static Collider2d>,
    extended: Option<&'static ColliderShape2d>,
    compound: Option<&'static CompoundCollider2d>,
    groups: Option<&'static CollisionGroups2d>,
    material: Option<&'static PhysicsMaterial2d>,
    one_way: Option<&'static OneWayCollider2d>,
    mass: Option<&'static MassProperties2d>,
    interpolation: Option<&'static PhysicsInterpolation>,
    dynamics: DynamicsInput,
    ccd: Has<Ccd2d>,
    parented: Has<ChildOf>,
    sensor: Has<Sensor2d>,
    teleport: Has<Teleport2d>,
}

impl BodyInputItem<'_, '_> {
    fn authored_pose(
        &self,
        local: &Transform2d,
        global: &GlobalTransform2d,
    ) -> Result<PhysicsPose2d, PhysicsError2d> {
        if !self.parented {
            return Ok(PhysicsPose2d::from_transform(local));
        }
        if !local.translation.is_finite() || !local.rotation.is_finite() {
            return Err(PhysicsError2d::InvalidPose);
        }
        let rotation = parented_collider_rotation_2d(global.affine(), local.scale)
            .ok_or(PhysicsError2d::InvalidPose)?;
        Ok(PhysicsPose2d::new(global.translation(), rotation))
    }
}

struct ColliderSettings {
    sensor: bool,
    hooks: ActiveHooks,
    groups: InteractionGroups,
    material: PhysicsMaterial2d,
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
    With<ColliderShape2d>,
    With<CompoundCollider2d>,
)>;

fn entity_order(entity: &Entity) -> (u32, u64) {
    (entity.index_u32(), entity.to_bits())
}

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

pub(super) fn step_physics(
    (time, settings): (Res<FixedTime>, Res<PhysicsInterpolationSettings>),
    mut physics: ResMut<PhysicsWorld2d>,
    (bodies, area_inputs, mut drop_throughs): (
        Query<BodyInput, BodyFilter>,
        AreaInputs,
        Query<(Entity, &mut OneWayPassThrough2d)>,
    ),
    joints: Query<(Entity, &Joint2d)>,
    mut messages: PhysicsMessages2d<'_>,
    mut commands: Commands,
    (mut events, mut ordered, mut warnings, entities): (
        Local<RapierEvents>,
        Local<Vec<Entity>>,
        Local<RejectionWarnings>,
        &Entities,
    ),
) {
    let physics = &mut *physics;
    physics.errors.clear();
    ordered.extend(
        physics
            .bodies
            .keys()
            .filter(|&&entity| !bodies.contains(entity)),
    );
    ordered.sort_unstable_by_key(entity_order);
    for entity in ordered.drain(..) {
        physics.retire_body(entity);
    }
    ordered.extend(bodies.iter().map(|input| input.entity));
    ordered.sort_unstable_by_key(entity_order);
    for entity in ordered.drain(..) {
        let Ok(input) = bodies.get(entity) else {
            continue;
        };
        let teleport = input.teleport;
        match physics.synchronize(input, settings.default_mode) {
            Ok(consumed) => {
                if teleport {
                    commands.entity(entity).remove::<Teleport2d>();
                }
                if consumed.center {
                    commands.entity(entity).insert(ExternalImpulse2d::default());
                }
                if consumed.at_point {
                    commands
                        .entity(entity)
                        .insert(ExternalImpulseAtPoint2d::default());
                }
            }
            Err(error) => {
                physics.retire_body(entity);
                physics.errors.insert(entity, error);
            }
        }
    }

    physics.synchronize_joints(&joints, &mut ordered);
    let dt = time.delta().as_secs_f32();
    let passes: BTreeMap<_, _> = drop_throughs
        .iter()
        .filter(|(_, pass)| pass.requested())
        .collect();
    if physics.one_way.has_surfaces() {
        for &entity in passes.keys() {
            if let Some(handle) = physics.body_handle(entity) {
                let body = &mut physics.native.bodies[handle];
                if body.is_dynamic() && body.is_sleeping() {
                    body.wake_up(true);
                }
            }
        }
    }
    let areas = physics.active_areas(&area_inputs);
    physics.apply_areas(&areas, &mut messages.areas);
    physics.step_native(dt, &passes, events.handler());
    physics.areas.restore_authored(&mut physics.native);
    if !areas.is_empty() {
        physics.finish_areas(&areas, &mut messages.areas);
    }
    let passages = physics.one_way.finish_step(&physics.native, entities);
    for (entity, mut pass) in &mut drop_throughs {
        if !pass.remaining_seconds.is_finite() {
            physics
                .errors
                .entry(entity)
                .or_insert(PhysicsError2d::InvalidOneWayPassThrough);
            pass.remaining_seconds = 0.0;
        }
        let remaining = (pass.remaining_seconds - dt).max(0.0);
        if pass.remaining_seconds != remaining {
            pass.remaining_seconds = remaining;
        }
        if pass
            .ignored_platforms
            .iter()
            .any(|&platform| passages.ended(entity, platform))
        {
            pass.ignored_platforms
                .retain(|&platform| !passages.ended(entity, platform));
        }
    }
    warnings
        .0
        .retain(|entity| physics.body_error(*entity).is_some());
    for (&entity, &error) in &physics.errors {
        warnings.report(entity, "body input", error);
    }
    for (&entity, &error) in &physics.areas.errors {
        if !physics.errors.contains_key(&entity) {
            warnings.report(entity, "area input", error);
        }
    }
    events.publish(physics, &mut messages);
    physics.forget_removed_colliders();
}

pub(super) fn write_back_dynamic_state(
    time: Res<FixedTime>,
    mut physics: ResMut<PhysicsWorld2d>,
    mut state: Query<(&mut Transform2d, Option<&mut Velocity2d>), With<RigidBody2d>>,
) {
    let physics = &mut *physics;
    physics.moving_bodies.clear();
    for (&entity, entry) in &mut physics.bodies {
        let body = &physics.native.bodies[entry.handle];
        if !body.is_fixed()
            && let Ok((mut transform, velocity)) = state.get_mut(entity)
        {
            let local = PhysicsPose2d::from_transform(&transform);
            let pose = if body.body_type() != RigidBodyType::KinematicPositionBased {
                let pose = PhysicsPose2d::from_native(body.position());
                if local != pose {
                    pose.write_transform(&mut transform);
                }
                if body.is_dynamic()
                    && let Some(mut velocity) = velocity
                {
                    let result = Velocity2d::from_native(body);
                    if *velocity != result {
                        *velocity = result;
                    }
                }
                pose
            } else {
                local
            };
            if entry.pose.commit(pose, time.tick()) {
                physics.moving_bodies.push(entity);
            }
        }
    }
}
