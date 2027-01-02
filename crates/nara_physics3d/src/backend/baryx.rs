use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    f32::consts::{FRAC_PI_2, PI, TAU},
    sync::Arc,
    time::Duration,
};

use baryx_3d::{
    Aabb3, AngularMotor3d, AngularMotorSpring3d, BackFaceMode, BodyDesc3d, BodyId, BodyPose3d,
    BodyType, Box3d, Capsule3d, CastControl3d, CollisionFilter, CommandBuffer3d, ContactEventKind,
    ConvexHull3d, Cylinder3d, DigestMode, HeightField3d, JointDesc3d, JointDrive3d, JointFrame3d,
    JointId, JointKind3d as BxJointKind3d, LockedAxes3d as BxLockedAxes3d, Quat as BxQuat,
    QueryFilter3d, Ray3d, SensorMode, Shape3d, ShapeCastStatus, ShapeDesc3d, ShapeId, SimdMode,
    Sphere3d, SwingTwistJoint3d, SymMat3, Transform3, TriMesh3d, Vec3 as BxVec3, World3d,
    WorldShapeCastHit3d,
    foundation::binary::{BinaryLimits, BinaryReader, WorldKind, decode_frame},
    geom::{
        cast_shape_3d, collide_shapes_3d, manifold::visit_oriented_patches_3d, overlap_shape_3d,
        point_in_shape_3d, project_point_bounded_3d, raycast_shape_3d,
    },
};
use baryx_character::{
    CharacterContact, CharacterContactListener, CharacterSettings3d, CharacterVirtual3d,
    GroundState, UpdateSettings,
};
use nara_app::{FixedBytes, FixedTime};

use nara_core::{Mat3, Quat, Vec3};
use nara_ecs::{
    DetectChanges, Entity, EntityHashMap, EntityHashSet, Query, With,
    bevy_ecs::change_detection::Tick,
};
use nara_physics::{
    AreaOverlaps, ContactManifold, ContactPair, ContactPoint, GRAVITY_METERS_PER_SECOND_SQUARED,
    GROUND_DOT, GROUND_PREDICTION, HitRank, PendingCharacterPush, PhysicsBodySample,
    PhysicsInterpolation, PhysicsInterpolationSettings, RigidBodyMode, baryx_equivalent_damping,
    canonical_entity_pair,
};
use nara_scene::{
    EntityOrderKey, SpatialRoots, WorldOriginRebaseEvent, WorldOriginRebasePoses3d,
    components::{MeshCollider3d, MeshColliderMode},
};

#[cfg(not(feature = "rapier"))]
use crate::stateless::StaticAabb3d;
use crate::{
    BodyMassInput3d, BodyMassProperties3d, CharacterConfig3d, CharacterMovement3d, CharacterPush,
    Collider3d, ColliderGeometry3d, ColliderMass3d, ColliderSpec, CollisionGroups3d,
    CompoundColliderGeometry3d, ContactForceEvent3d, ExternalImpulse3d, ImpactEvent3d, Joint3d,
    JointKind3d, JointMotor3d, LockedAxes3d, MassProperties3d, PhysicsArea3d, PhysicsAreaEvent3d,
    PhysicsError3d, PhysicsMaterial, PhysicsPose3d, PhysicsQueryFilter3d, PointProjection3d,
    PreparedShape3d, RayHit3d, RigidBody3d, ShapeHit3d, Sleeping3d, StepForce3d, Velocity3d,
    collider::collider_from_mesh_pose,
    dynamics::ConsumedImpulses,
    events::PhysicsMessages3d,
    joint::JointInputs,
    nonnegative_finite, normalize_rotation, positive_finite,
    simulation::{
        AreaEffectResolver, AreaEffectTracker, AreaInputs, BodyFilter, BodyForces, BodyInput,
        BodyOutput, DirtyBodies, HierarchyPosition, PreviousPhysicsPose3d, RebaseInputs,
        SpatialAncestors, registration_order,
    },
    stateless::{
        CollisionError, StaticCollider3d, StaticColliderId, StaticQueryFilter, StaticRayHit,
        StaticShape3d, StaticShapeContact, StaticShapeContacts,
    },
    unit_vector,
    vehicle::{Support, VehicleBodySnapshot, VehicleInputs, VehiclePhysicsBackend, VehicleStep},
};

const MIN_BARYX_HALF_EXTENT: f32 = 0.0025;

// Standalone integrations retain their best-effort edit policy. Networked
// ticks keep the first error and roll back before consuming ECS commands.
macro_rules! checked_native {
    ($this:ident,$operation:expr) => {{
        let result = $operation;
        #[cfg(feature = "reelback")]
        if let Err(error) = result
            && $this.storage.host().is_some()
        {
            $this
                .failure
                .get_or_insert(PhysicsError3d::NetworkNative(error));
        }
        #[cfg(not(feature = "reelback"))]
        let _ = result;
    }};
}

mod areas;
mod character;
mod checkpoint;
mod contacts;
#[cfg(feature = "debug-draw")]
mod debug_draw;
mod joints;
mod queries;
mod rebase;
mod shapes;
mod solver_cache;
mod static_scene;
mod step;
mod sync;
#[cfg(test)]
#[path = "baryx/tests.rs"]
mod unit_tests;
mod vehicle;
use areas::BaryxAreaState;
pub(crate) use checkpoint::BaryxCheckpoint3d;
use joints::BaryxJointEntry;
#[cfg(feature = "reelback")]
use joints::encode_pose;
use shapes::validate_shape_3d_pose;
pub(crate) use shapes::*;
use solver_cache::*;
pub(crate) use static_scene::*;
use sync::{BaryxBodyCollider, BaryxBodyEntry, BodySyncError};
#[cfg(feature = "reelback")]
pub mod network;
#[allow(clippy::large_enum_variant)]
pub(crate) enum BaryxStorage {
    Standalone(World3d),
    #[cfg(feature = "reelback")]
    Networked(Box<network::NaraBaryxHost3d>),
}

impl BaryxStorage {
    pub(crate) fn world(&self) -> &World3d {
        match self {
            Self::Standalone(w) => w,
            #[cfg(feature = "reelback")]
            Self::Networked(h) => h.world(),
        }
    }

    fn world_mut(&mut self) -> &mut World3d {
        match self {
            Self::Standalone(w) => w,
            #[cfg(feature = "reelback")]
            Self::Networked(h) => h.world_mut(),
        }
    }

    pub(super) fn standalone(&self) -> Option<&World3d> {
        match self {
            Self::Standalone(w) => Some(w),
            #[cfg(feature = "reelback")]
            Self::Networked(_) => None,
        }
    }
}

/// Continuation state shared by standalone checkpoints and network companions.
#[derive(Clone, Default)]
pub(super) struct BaryxWorldState3d {
    gravity: Vec3,
    per_contact_friction: bool,
    last_step_dt: f32,
    posture_residuals: EntityHashMap<[f64; 3]>,
    pending_pushes: Vec<PendingCharacterPush<Vec3>>,
    areas: BaryxAreaState,
    bodies: EntityHashMap<BaryxBodyEntry>,
    body_entities: HashMap<BodyId, Entity>,
    shape_entities: HashMap<ShapeId, Entity>,
    sensor_entities: EntityHashSet,
    zero_mask_entities: EntityHashSet,
    compound_bounds: EntityHashMap<ColliderBounds>,
    retired_order: EntityHashMap<EntityOrderKey>,
    active_contacts: nara_physics::ContactLifecycle<Vec3>,
    active_shape_pairs: nara_physics::ActiveShapePairs<(ShapeId, ShapeId)>,
    pending_rebase_contacts: Vec<(ContactPair<Vec3>, bool)>,
    vehicle_supports: EntityHashMap<Support>,
    pending_wakes: Vec<Entity>,
    visual_bodies: Vec<Entity>,
    moving_bodies: Vec<Entity>,
    errors: EntityHashMap<PhysicsError3d>,
    joints: EntityHashMap<BaryxJointEntry>,
    disabled_contact_joint_count: HashMap<(Entity, Entity), u32>,
    joint_errors: EntityHashMap<PhysicsError3d>,
    initialized: bool,
    reconcile_ecs: bool,
    velocity_kinematics: EntityHashSet,
    awake_dynamic: Vec<Entity>,
    persistent_loads: EntityHashSet,
    writeback: Vec<Entity>,
    written: Vec<Entity>,
    kinematics: EntityHashSet,
}
#[derive(Default)]
struct OverlapScratch {
    candidates: Vec<ShapeId>,
    part_hits: Vec<ShapeId>,
    visited: EntityHashSet,
}

/// Reusable step-local buffers. No references to native events survive a tick.
#[derive(Default)]
pub(super) struct BaryxStepScratch3d {
    #[cfg(feature = "baryx-afterpose")]
    afterpose_exclusions: queries::ExclusionLists,
    contacts: contacts::ContactScratch,
    overlaps: OverlapScratch,
    step_area_forces: EntityHashMap<Vec3>,
    islands: vehicle::IslandScratch,
    vehicle_wrenched_this_step: EntityHashSet,
    vehicle_woken_this_step: EntityHashSet,
    kin_contacts: contacts::OverlapMap,
    pre_step_awake: HashSet<BodyId>,
    pre_kinematic_poses: Vec<(Entity, PhysicsPose3d, Vec3)>,
    velocity_start: EntityHashMap<BodyPose3d>,
    ordered_dynamic: Vec<Entity>,
    ordered_joints: Vec<(EntityOrderKey, Entity)>,
    retired_joints: Vec<Entity>,
    consumed_inputs: Vec<(Entity, bool, ConsumedImpulses)>,
    area_events: Vec<PhysicsAreaEvent3d>,
    #[cfg(test)]
    bodies_synced_last_tick: usize,
    #[cfg(test)]
    bodies_written_back_last_tick: usize,
    #[cfg(test)]
    body_rows_scanned_last_tick: usize,
    #[cfg(test)]
    character_micro_worlds_built: std::sync::atomic::AtomicUsize,
}

pub(crate) struct BaryxWorld3d {
    pub(crate) storage: BaryxStorage,
    #[cfg(feature = "reelback")]
    network: network::NetworkBindings,
    #[cfg(feature = "reelback")]
    failure: Option<PhysicsError3d>,
    edit_scratch: baryx_3d::World3dCoreCheckpoint,
    #[cfg(test)]
    fail_attach_at: Option<usize>,
    #[cfg(all(test, feature = "reelback"))]
    fail_refresh: bool,
    pub(super) state: BaryxWorldState3d,
    scratch: BaryxStepScratch3d,
}

impl Default for BaryxWorld3d {
    fn default() -> Self {
        let mut world = World3d::new();
        let gravity = Vec3::new(0., -GRAVITY_METERS_PER_SECOND_SQUARED, 0.);
        let _ = world.set_gravity(to_bx_vec3(gravity));
        let _ = world.sync_queries();
        Self {
            storage: BaryxStorage::Standalone(world),
            #[cfg(feature = "reelback")]
            network: Default::default(),
            #[cfg(feature = "reelback")]
            failure: None,
            edit_scratch: Default::default(),
            #[cfg(test)]
            fail_attach_at: None,
            #[cfg(all(test, feature = "reelback"))]
            fail_refresh: false,
            state: BaryxWorldState3d {
                gravity,
                ..Default::default()
            },
            scratch: Default::default(),
        }
    }
}

fn assemble_baryx_mass_properties(
    pose: PhysicsPose3d,
    mass: f32,
    local_com: Vec3,
    local_inertia: SymMat3,
    locks: LockedAxes3d,
) -> BodyMassProperties3d {
    let inv_m = if mass > 0.0 { 1.0 / mass } else { 0.0 };
    let effective_inv_mass = Vec3::new(
        if locks.lock_translation_x { 0.0 } else { inv_m },
        if locks.lock_translation_y { 0.0 } else { inv_m },
        if locks.lock_translation_z { 0.0 } else { inv_m },
    );
    let effective_world_inv_inertia = if mass > 0.0 {
        if let Some(local_inv) = shapes::invert_spd_sym_mat3_scale_aware(local_inertia) {
            let r = Mat3::from_quat(pose.rotation);
            let world_inv = r * local_inv * r.transpose();
            let rot_mask = Vec3::new(
                if locks.lock_rotation_x { 0.0 } else { 1.0 },
                if locks.lock_rotation_y { 0.0 } else { 1.0 },
                if locks.lock_rotation_z { 0.0 } else { 1.0 },
            );
            Mat3::from_cols(
                world_inv.x_axis * rot_mask * rot_mask.x,
                world_inv.y_axis * rot_mask * rot_mask.y,
                world_inv.z_axis * rot_mask * rot_mask.z,
            )
        } else {
            Mat3::ZERO
        }
    } else {
        Mat3::ZERO
    };
    let center_of_mass = pose.translation + pose.rotation * local_com;
    BodyMassProperties3d {
        mass,
        effective_inv_mass,
        effective_world_inv_inertia,
        center_of_mass,
    }
}

pub(crate) fn compute_body_mass_properties(
    input: BodyMassInput3d<'_>,
) -> Option<BodyMassProperties3d> {
    if input.body != RigidBody3d::Dynamic {
        return None;
    }
    let pose = input.pose.validated().ok()?;
    let col_local = shapes::to_bx_tf3(
        input
            .collider_offset
            .map_or(PhysicsPose3d::IDENTITY, |offset| offset.0),
    )
    .ok()?;
    let unit_props = match (input.collider, input.compound) {
        (Some(collider), None) => {
            if collider.is_concave() {
                return None;
            }
            let bx_shape = BaryxShape3d::from_collider(collider).ok()?;
            let tf = shapes::compose_tf3(col_local, bx_shape.local_offset);
            BaryxShape3d::shape_mass(&bx_shape.shape, tf)
        }
        (None, Some(compound)) => {
            let bx_compound = compound.inner.baryx_compound(compound.parts()).ok()?;
            bx_compound.unit_mass_properties(col_local)
        }
        _ => return None,
    };
    let (mass, local_com, local_inertia) =
        BaryxWorld3d::compute_collider_mass_props(unit_props, col_local, input.mass, true).ok()?;
    Some(assemble_baryx_mass_properties(
        pose,
        mass,
        local_com,
        local_inertia,
        input.locked_axes.unwrap_or_default(),
    ))
}

impl BaryxWorld3d {
    pub(crate) fn enable_per_contact_friction(&mut self) {
        self.state.per_contact_friction = true;
    }

    pub(crate) fn state_digest(&self) -> Result<[u8; 32], PhysicsError3d> {
        self.storage
            .world()
            .state_digest(DigestMode::ExactInternal)
            .map_err(|_| PhysicsError3d::CheckpointFailed)
    }

    pub(crate) fn encode_binary_state(&self) -> Result<Vec<u8>, PhysicsError3d> {
        let mut bytes = Vec::new();
        self.storage
            .world()
            .encode_binary_state(&mut bytes)
            .map_err(|_| PhysicsError3d::CheckpointFailed)?;
        Ok(bytes)
    }

    pub(crate) fn gravity(&self) -> Vec3 {
        self.state.gravity
    }

    pub(crate) fn set_gravity(&mut self, gravity: Vec3) -> Result<(), PhysicsError3d> {
        if !gravity.is_finite() {
            return Err(PhysicsError3d::InvalidGravity);
        }
        if self.state.gravity != gravity {
            self.storage
                .world_mut()
                .set_gravity(to_bx_vec3(gravity))
                .map_err(|_| PhysicsError3d::InvalidGravity)?;
            self.state.gravity = gravity;
            for id in self.rebase_order() {
                let entry = self.state.bodies.get_mut(&id).unwrap();
                if entry.motion == RigidBodyMode::Dynamic {
                    entry.vehicle_quiet_time = 0.0;
                    checked_native!(
                        self,
                        self.storage
                            .world_mut()
                            .set_body_sleeping(entry.body_id, false)
                    );
                }
            }
        }
        Ok(())
    }

    pub(crate) fn body_error(&self, entity: Entity) -> Option<PhysicsError3d> {
        self.state
            .errors
            .get(&entity)
            .or_else(|| self.state.areas.errors.get(&entity))
            .copied()
    }

    pub(crate) fn joint_error(&self, entity: Entity) -> Option<PhysicsError3d> {
        self.state.joint_errors.get(&entity).copied()
    }

    pub(crate) fn contains_joint(&self, entity: Entity) -> bool {
        self.state.joints.contains_key(&entity)
    }

    pub(crate) fn body_pose(&self, entity: Entity) -> Option<PhysicsPose3d> {
        let entry = self.state.bodies.get(&entity)?;
        let pose = self.storage.world().body_transform(entry.body_id)?;
        Some(from_bx_pose3(pose))
    }

    pub(crate) fn body_mass_properties(&self, entity: Entity) -> Option<BodyMassProperties3d> {
        let entry = self.state.bodies.get(&entity)?;
        let bx_pose = self.storage.world().body_transform(entry.body_id)?;
        let pose = from_bx_pose3(bx_pose);
        let is_dynamic = entry.motion == RigidBodyMode::Dynamic;
        let mass = if is_dynamic && entry.cached_mass.is_finite() && entry.cached_mass > 0.0 {
            entry.cached_mass
        } else {
            0.0
        };
        Some(assemble_baryx_mass_properties(
            pose,
            mass,
            entry.cached_local_com,
            entry.cached_local_inertia,
            entry.locked_axes,
        ))
    }

    pub(crate) fn entity_order(&self, entity: Entity) -> EntityOrderKey {
        self.state.entity_order(entity)
    }

    pub(crate) fn record_character_target(
        &mut self,
        entity: Entity,
        base: PhysicsPose3d,
        target: PhysicsPose3d,
    ) {
        if let Some(entry) = self.state.bodies.get_mut(&entity)
            && base == entry.pose.current
        {
            entry.pose.character_target = Some(target);
        }
    }

    fn shape_part_index(&self, entity: Entity, sid: ShapeId) -> u32 {
        self.state.shape_part_index(entity, sid)
    }

    pub(crate) fn is_initialized(&self) -> bool {
        self.state.initialized
    }

    pub(crate) fn needs_reconcile_ecs(&self) -> bool {
        self.state.reconcile_ecs
    }

    pub(crate) fn posture_residual(&self, entity: Entity) -> [f64; 3] {
        self.state
            .posture_residuals
            .get(&entity)
            .copied()
            .unwrap_or_default()
    }

    pub(crate) fn body_is_dynamic(&self, entity: Entity) -> Option<bool> {
        self.state
            .bodies
            .get(&entity)
            .map(|entry| entry.motion == RigidBodyMode::Dynamic)
    }

    pub(crate) fn body_transform_written(&self, entity: Entity) -> Option<Option<Tick>> {
        self.state
            .bodies
            .get(&entity)
            .map(|entry| entry.transform_written)
    }

    pub(crate) fn body_velocity_written(&self, entity: Entity) -> Option<Option<Tick>> {
        self.state
            .bodies
            .get(&entity)
            .map(|entry| entry.velocity_written)
    }

    pub(crate) fn body_sleeping_written(&self, entity: Entity) -> Option<Option<Tick>> {
        self.state
            .bodies
            .get(&entity)
            .map(|entry| entry.sleeping_written)
    }

    #[cfg(test)]
    pub(crate) fn bodies_synced_last_tick(&self) -> usize {
        self.scratch.bodies_synced_last_tick
    }

    #[cfg(test)]
    pub(crate) fn bodies_written_back_last_tick(&self) -> usize {
        self.scratch.bodies_written_back_last_tick
    }

    #[cfg(test)]
    pub(crate) fn body_rows_scanned_last_tick(&self) -> usize {
        self.scratch.body_rows_scanned_last_tick
    }

    #[cfg(test)]
    pub(crate) fn character_micro_worlds_built(&self) -> usize {
        self.scratch
            .character_micro_worlds_built
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn reset_character_micro_worlds_built(&self) {
        self.scratch
            .character_micro_worlds_built
            .store(0, std::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) fn retain_posture_residuals(&mut self, mut keep: impl FnMut(Entity) -> bool) {
        self.state.posture_residuals.retain(|&e, _| keep(e));
    }

    pub(crate) fn remove_posture_residual(&mut self, e: Entity) {
        self.state.posture_residuals.remove(&e);
    }

    pub(crate) fn set_posture_residual(&mut self, e: Entity, r: [f64; 3]) {
        self.state.posture_residuals.insert(e, r);
    }

    pub(crate) fn extend_registered_entities(&self, dirty: &mut EntityHashSet) {
        dirty.extend(
            self.state
                .bodies
                .keys()
                .chain(self.state.errors.keys())
                .copied(),
        );
    }

    pub(crate) fn retry_entities(&self) -> impl Iterator<Item = Entity> + '_ {
        self.state
            .errors
            .keys()
            .filter(|id| self.state.bodies.contains_key(*id))
            .copied()
    }

    #[cfg(test)]
    pub(crate) fn rehash_bodies_for_test(&mut self) {
        let original = std::mem::take(&mut self.state.bodies);
        self.state.bodies.reserve(128);
        self.state.bodies.extend(original);
    }

    pub(crate) fn has_visual_bodies(&self) -> bool {
        !self.state.visual_bodies.is_empty()
    }

    pub(crate) fn restore_visual_bodies(
        &mut self,
        mut restore: impl FnMut(Entity, &mut PreviousPhysicsPose3d, &mut Option<Tick>, &mut Vec<Entity>),
    ) {
        for entity in self.state.visual_bodies.drain(..) {
            if let Some(entry) = self.state.bodies.get_mut(&entity) {
                restore(
                    entity,
                    &mut entry.pose,
                    &mut entry.transform_written,
                    &mut self.state.written,
                );
            }
        }
    }

    pub(crate) fn interpolate_moving_bodies(
        &mut self,
        mut interpolate: impl FnMut(Entity, &mut PreviousPhysicsPose3d, &mut Vec<Entity>),
    ) {
        self.state.visual_bodies.clear();
        for &entity in &self.state.moving_bodies {
            if let Some(entry) = self.state.bodies.get_mut(&entity) {
                interpolate(entity, &mut entry.pose, &mut self.state.visual_bodies);
            }
        }
    }
}

impl BaryxWorldState3d {
    fn shape_part_index(&self, entity: Entity, sid: ShapeId) -> u32 {
        self.bodies
            .get(&entity)
            .and_then(|entry| entry.collider.as_ref())
            .and_then(|col| col.shapes.iter().position(|&id| id == sid))
            .unwrap_or(usize::MAX) as u32
    }

    pub(super) fn entity_order(&self, entity: Entity) -> EntityOrderKey {
        self.bodies
            .get(&entity)
            .map(|entry| entry.order)
            .or_else(|| self.retired_order.get(&entity).copied())
            .unwrap_or(EntityOrderKey::Runtime(entity))
    }
}
