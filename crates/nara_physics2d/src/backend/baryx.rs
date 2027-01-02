//! Native `baryx-2d` backend for `nara_physics2d`.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, HashMap},
    f32::consts::{FRAC_1_SQRT_2, PI, TAU},
    sync::Arc,
    time::Duration,
};

use baryx_2d::{
    Aabb2, BodyDesc2d, BodyId, BodyType, Box2d, Capsule2d, Circle2d, CollisionFilter,
    ContactContext2d, ContactEventKind, ConvexPolygon2d, DigestMode, InlineScheduler,
    JointDesc2d as BxJointDesc2d, JointDrive2d, JointId, JointKind2d as BxJointKind2d,
    PhysicsHooks2d, QueryFilter2d, Ray2d, Rot2, Segment2d, SensorMode, Shape2d, ShapeCastStatus2d,
    ShapeDesc2d, ShapeId, SimdMode, SolverConfig, SolverContact2d, Transform2, Vec2 as BxVec2,
    World2d, World2dSnapshot, WorldShapeCastHit2d,
    geom::{
        cast_shape_2d, collide_shapes_2d, point_in_shape_2d, project_point_2d, raycast_shape_2d,
    },
};
use nara_app::{FixedBytes, FixedTime};
use nara_core::{Affine2, Vec2};
use nara_ecs::{
    Commands, DetectChanges, DetectChangesMut, Entity, Messages, Query,
    bevy_ecs::{
        change_detection::Tick,
        entity::{EntityHashMap, EntityHashSet},
    },
};
use nara_physics::{
    AreaOverlaps, ContactManifold, ContactPair, ContactPoint, GRAVITY_METERS_PER_SECOND_SQUARED,
    GROUND_DOT, GROUND_PREDICTION, PhysicsBodySample, PhysicsInterpolation, PhysicsMaterial,
    RigidBodyMode, baryx_equivalent_damping, parented_collider_rotation_2d,
};
use nara_scene::{
    EntityOrderKey,
    spatial::{SpatialRoots, Transform},
};

#[cfg(not(feature = "rapier"))]
use crate::stateless::StaticAabb2d;
use crate::{
    CharacterMovement, Collider2d, ColliderMass2d, CollisionGroups2d, CompoundPart2d,
    ContactEvent2d, ContactForceEvent2d, ExternalImpulse2d, ExternalImpulseAtPoint2d,
    ImpactEvent2d, Joint2d, JointKind2d, JointMotor2d, LockedAxes2d, MassProperties2d,
    OneWayCollider2d, OneWayPassThrough2d, Physics2dConfig, PhysicsArea2d, PhysicsAreaEvent2d,
    PhysicsError2d, PhysicsPose2d, PhysicsQueryFilter2d, PlatformerCharacter, PlatformerConfig,
    PlatformerMovement, PointProjection2d, PreparedShape2d, RayHit2d, ShapeHit2d, Teleport2d,
    TopDownCharacter, Velocity2d,
    events::PhysicsMessages2d,
    nonnegative_finite, positive_finite,
    simulation::{
        BodyFilter, BodyInput, BodyInputItem, BodyOrder, ColliderGeometry2d, ColliderSpec,
        CompoundColliderGeometry2d, DisabledBodies, DropThroughs, JointInputs, MotorTarget,
        PreviousPhysicsPose2d, RebaseContext, RebaseInputs, RejectionWarnings, TransformWrite,
        WorldConfigWatch, reserves_pose_3d, same_planar_pose, same_rotation,
    },
    stateless::{
        CollisionError, StaticColliderId, StaticQueryFilter, StaticRayHit, StaticShapeContact,
        StaticShapeContacts,
    },
};

use crate::platformer::{MAX_SWEEP_ITERS, NORMAL_NUDGE, ONE_WAY_EPSILON, SWEEP_MIN_STEP};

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
                .get_or_insert(PhysicsError2d::NetworkNative(error));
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
mod one_way;
mod queries;
mod rebase;
mod shapes;
mod solver_cache;
mod static_scene;
mod step;
mod sync;
#[cfg(test)]
mod tests;
#[cfg(test)]
use crate::PhysicsDisablePolicy2d;

use areas::BaryxAreaState;
use character::BaryxGroundHit2d;
pub(crate) use checkpoint::BaryxCheckpoint2d;
#[cfg(feature = "reelback")]
use contacts::canonical_shape_pair_2d;
use contacts::{ShapeKey2d, ShapePairKey2d, shape_key_2d};
use joints::BaryxJointEntry;
#[cfg(any(feature = "reelback", test))]
use nara_physics::CharacterPush;
use nara_physics::{ActiveShapePairs, HitRank, PendingCharacterPush};
use one_way::{BaryxCharPassage, BaryxOneWayHooks, one_way_world_outward};
pub(crate) use shapes::*;
pub(crate) use static_scene::*;
use sync::{BaryxBodyEntry, BodySyncError};

#[cfg(feature = "reelback")]
pub mod network;
#[allow(clippy::large_enum_variant)]
pub(crate) enum BaryxStorage {
    Standalone(World2d),
    #[cfg(feature = "reelback")]
    Networked(Box<network::NaraBaryxHost2d>),
}

impl BaryxStorage {
    pub(crate) fn world(&self) -> &World2d {
        match self {
            Self::Standalone(w) => w,
            #[cfg(feature = "reelback")]
            Self::Networked(h) => h.world(),
        }
    }

    fn world_mut(&mut self) -> &mut World2d {
        match self {
            Self::Standalone(w) => w,
            #[cfg(feature = "reelback")]
            Self::Networked(h) => h.world_mut(),
        }
    }

    pub(super) fn standalone(&self) -> Option<&World2d> {
        match self {
            Self::Standalone(w) => Some(w),
            #[cfg(feature = "reelback")]
            Self::Networked(_) => None,
        }
    }

    pub(super) fn standalone_mut(&mut self) -> Option<&mut World2d> {
        match self {
            Self::Standalone(w) => Some(w),
            #[cfg(feature = "reelback")]
            Self::Networked(_) => None,
        }
    }
}

/// Wrapper continuation shared by standalone checkpoints and network snapshots.
#[derive(Clone)]
pub(super) struct BaryxWorldState2d {
    posture_residuals: EntityHashMap<[f64; 2]>,
    pending_pushes: Vec<PendingCharacterPush<Vec2>>,
    identity: Arc<()>,
    synchronized: bool,
    configured: bool,
    custom_gravity: bool,
    pixels_per_meter: f32,
    gravity: Vec2,
    areas: BaryxAreaState,
    disabled_contact_joint_count: HashMap<(Entity, Entity), u32>,
    bodies: EntityHashMap<BaryxBodyEntry>,
    compound_entities: EntityHashSet,
    dynamic_bodies: EntityHashSet,
    kinematic_bodies: EntityHashSet,
    one_way_platforms: EntityHashSet,
    sensor_bodies: EntityHashSet,
    retired_order: EntityHashMap<BodyOrder>,
    shape_entities: HashMap<ShapeId, Entity>,
    body_entities: HashMap<BodyId, Entity>,
    zero_mask_entities: EntityHashSet,
    active_contacts: nara_physics::ContactLifecycle<Vec2>,
    active_shape_pairs: ActiveShapePairs<ShapePairKey2d>,
    pending_rebase_contacts: Vec<(ContactPair<Vec2>, bool)>,
    visual_bodies: Vec<Entity>,
    moving_bodies: Vec<Entity>,
    committed_tick: u64,
    errors: EntityHashMap<PhysicsError2d>,
    joints: EntityHashMap<BaryxJointEntry>,
    joint_errors: EntityHashMap<PhysicsError2d>,
    one_way_passages: BTreeMap<Entity, BTreeMap<Entity, BaryxCharPassage>>,
    one_way_exits: BTreeSet<(Entity, Entity)>,
    solver_passages: BTreeSet<(Entity, Entity)>,
}

/// Reusable workspace. Each phase resets its buffers before reading them after a restore.
#[derive(Default)]
pub(super) struct BaryxStepScratch2d {
    writeback_ready: bool,
    areas: areas::AreaScratch,
    refresh: rebase::RefreshScratch,
    rebase: rebase::RebaseScratch,
    contacts: contacts::ContactScratch,
    hooks: BaryxOneWayHooks,
    poses: step::StepPoses,
    consumed: Vec<(Entity, bool, crate::dynamics::ConsumedImpulses)>,
    area_events: Vec<PhysicsAreaEvent2d>,
    ordered: Vec<Entity>,
    dirty_changes: Vec<(bool, Entity)>,
    retired_joints: Vec<Entity>,
    ordered_joints: Vec<Entity>,
    rollback_snapshot: World2dSnapshot,
    static_sync_backup: Option<BaryxWorldState2d>,
}

/// Complete `baryx-2d` simulation world owned by [`crate::PhysicsWorld2d`].
pub(crate) struct BaryxWorld2d {
    pub(crate) storage: BaryxStorage,
    #[cfg(feature = "reelback")]
    network: network::NetworkBindings,
    #[cfg(feature = "reelback")]
    failure: Option<PhysicsError2d>,
    edit_scratch: baryx_2d::CoreCheckpoint2d,
    #[cfg(test)]
    fail_attach_at: Option<usize>,
    #[cfg(test)]
    pub(crate) writeback_candidates_last_tick: usize,
    #[cfg(test)]
    pub(crate) written_back_last_tick: usize,
    #[cfg(test)]
    pub(crate) synced_last_tick: usize,
    #[cfg(test)]
    pub(crate) standalone_backups_captured: usize,
    pub(super) state: BaryxWorldState2d,
    scratch: BaryxStepScratch2d,
}

impl BaryxWorld2d {
    pub(crate) fn is_standalone(&self) -> bool {
        self.storage.standalone().is_some()
    }

    pub(crate) fn discard_standalone_backup(&mut self) {
        self.scratch.static_sync_backup = None;
        self.reclaim_standalone_snapshot();
    }

    fn reclaim_standalone_snapshot(&mut self) {
        if let Some(w) = self.storage.standalone_mut() {
            w.reclaim_snapshot(&mut self.scratch.rollback_snapshot);
        }
    }

    fn capture_standalone_backup(&mut self) -> Option<BaryxWorldState2d> {
        self.scratch.static_sync_backup = None;
        if let Some(w) = self.storage.standalone_mut() {
            let mut snapshot = std::mem::take(&mut self.scratch.rollback_snapshot);
            w.reclaim_snapshot(&mut snapshot);
            let ok = w.capture_snapshot_read_only(&mut snapshot).is_ok();
            self.scratch.rollback_snapshot = snapshot;
            if ok {
                #[cfg(test)]
                {
                    self.standalone_backups_captured += 1;
                }
                return Some(self.state.clone());
            }
        }
        None
    }

    fn finish_standalone_backup(&mut self, saved: Option<BaryxWorldState2d>, failed: bool) {
        if let Some(w) = self.storage.standalone_mut() {
            if let Some(saved_state) = saved
                && failed
                && w.restore_snapshot(&self.scratch.rollback_snapshot).is_ok()
            {
                let _ = w.sync_queries();
                self.state = saved_state;
            }
            w.reclaim_snapshot(&mut self.scratch.rollback_snapshot);
        }
    }

    fn sync_native_queries(&mut self) -> Result<(), PhysicsError2d> {
        self.storage
            .world_mut()
            .sync_queries()
            .map(|_| ())
            .map_err(|error| {
                #[cfg(feature = "reelback")]
                if self.storage.host().is_some() {
                    return PhysicsError2d::NetworkNative(error);
                }
                PhysicsError2d::SimulationFailed(error)
            })
    }

    pub(crate) fn new() -> Self {
        let mut world = World2d::new();
        let gravity = Vec2::new(0.0, -GRAVITY_METERS_PER_SECOND_SQUARED);
        let _ = world.set_gravity(to_bx_vec2(gravity));
        world
            .sync_queries()
            .expect("empty world has a valid query epoch");
        Self {
            storage: BaryxStorage::Standalone(world),
            #[cfg(feature = "reelback")]
            network: Default::default(),
            #[cfg(feature = "reelback")]
            failure: None,
            edit_scratch: Default::default(),
            #[cfg(test)]
            fail_attach_at: None,
            #[cfg(test)]
            writeback_candidates_last_tick: 0,
            #[cfg(test)]
            written_back_last_tick: 0,
            #[cfg(test)]
            synced_last_tick: 0,
            #[cfg(test)]
            standalone_backups_captured: 0,
            scratch: Default::default(),
            state: BaryxWorldState2d {
                posture_residuals: EntityHashMap::default(),
                pending_pushes: Vec::new(),
                identity: Arc::new(()),
                synchronized: false,
                configured: false,
                custom_gravity: false,
                pixels_per_meter: 1.0,
                gravity,
                areas: BaryxAreaState::default(),
                compound_entities: Default::default(),
                dynamic_bodies: Default::default(),
                kinematic_bodies: Default::default(),
                one_way_platforms: Default::default(),
                sensor_bodies: Default::default(),
                disabled_contact_joint_count: Default::default(),
                bodies: EntityHashMap::default(),
                retired_order: EntityHashMap::default(),
                shape_entities: HashMap::new(),
                body_entities: HashMap::new(),
                zero_mask_entities: EntityHashSet::default(),
                active_contacts: nara_physics::ContactLifecycle::default(),
                active_shape_pairs: ActiveShapePairs::default(),
                pending_rebase_contacts: Vec::new(),
                visual_bodies: Vec::new(),
                moving_bodies: Vec::new(),
                committed_tick: 0,
                errors: EntityHashMap::default(),
                joints: EntityHashMap::default(),
                joint_errors: EntityHashMap::default(),
                one_way_passages: BTreeMap::new(),
                one_way_exits: BTreeSet::new(),
                solver_passages: BTreeSet::new(),
            },
        }
    }

    pub(crate) fn pixels_per_meter(&self) -> f32 {
        self.state.pixels_per_meter
    }

    pub(crate) fn gravity(&self) -> Vec2 {
        self.state.gravity
    }

    pub(crate) fn set_gravity(&mut self, gravity: Vec2) -> Result<(), PhysicsError2d> {
        if !gravity.is_finite() {
            return Err(PhysicsError2d::InvalidGravity);
        }
        let native = gravity * self.inv_ppm();
        if !native.is_finite() {
            return Err(PhysicsError2d::InvalidGravity);
        }
        if self.state.gravity != gravity {
            self.storage
                .world_mut()
                .set_gravity(to_bx_vec2(native))
                .map_err(|_| PhysicsError2d::InvalidGravity)?;
            self.state.gravity = gravity;
            let ordered = &mut self.scratch.ordered;
            ordered.clear();
            ordered.extend(self.state.dynamic_bodies.iter().copied());
            ordered.sort_unstable_by_key(|&e| (self.state.body_order_key(e), e));
            for entity in ordered.drain(..) {
                let entry = &self.state.bodies[&entity];
                if entry.parked {
                    continue;
                }
                let id = entry.body_id;
                checked_native!(self, self.storage.world_mut().wake_body(id));
            }
        }
        self.state.custom_gravity = true;
        Ok(())
    }

    #[cfg(feature = "reelback")]
    pub(crate) fn configure_before_rebase(&mut self, config: Physics2dConfig) {
        if !self.state.configured && self.storage.host().is_some() {
            self.configure(config, &mut WorldConfigWatch::default());
        }
    }

    pub(crate) fn configure(&mut self, config: Physics2dConfig, watch: &mut WorldConfigWatch) {
        if let Some(active) = watch.resolve(
            &self.state.identity,
            self.state.configured,
            self.state.pixels_per_meter,
            config,
        ) {
            self.state.configured = true;
            let ppm = active.pixels_per_meter();
            let scale_changed = self.state.pixels_per_meter != ppm;
            self.state.pixels_per_meter = ppm;
            if !self.state.custom_gravity {
                self.state.gravity = Vec2::NEG_Y * (GRAVITY_METERS_PER_SECOND_SQUARED * ppm);
            }
            let world_gravity = self.to_world_vec(self.state.gravity);
            #[cfg(feature = "reelback")]
            if self.storage.host().is_some() {
                // The Host owns this world even before the first registration.
                checked_native!(self, self.storage.world_mut().set_gravity(world_gravity));
                return;
            }
            if scale_changed && self.state.bodies.is_empty() {
                if let Ok(mut scaled) =
                    World2d::try_with_config(world_gravity, SolverConfig::default())
                {
                    scaled
                        .sync_queries()
                        .expect("empty world has a valid query epoch");
                    self.reclaim_standalone_snapshot();
                    self.scratch.static_sync_backup = None;
                    *self.storage.world_mut() = scaled;
                }
            } else {
                checked_native!(self, self.storage.world_mut().set_gravity(world_gravity));
            }
        }
    }

    pub(crate) fn body_error(&self, entity: Entity) -> Option<PhysicsError2d> {
        self.state
            .errors
            .get(&entity)
            .or_else(|| self.state.areas.errors.get(&entity))
            .copied()
    }

    pub(crate) fn joint_error(&self, owner: Entity) -> Option<PhysicsError2d> {
        self.state.joint_errors.get(&owner).copied()
    }

    pub(crate) fn contains_joint(&self, owner: Entity) -> bool {
        self.state.joints.contains_key(&owner)
    }

    pub(crate) fn body_order_key(&self, entity: Entity) -> BodyOrder {
        self.state.body_order_key(entity)
    }

    pub(crate) fn body_pose(&self, entity: Entity) -> Option<PhysicsPose2d> {
        let entry = self.state.bodies.get(&entity)?;
        self.storage
            .world()
            .body_transform(entry.body_id)
            .map(|tf| self.from_world_tf(tf))
    }

    pub(crate) fn colliders(&self) -> Vec<ColliderGeometry2d<'_>> {
        self.body_entities()
            .into_iter()
            .filter_map(|entity| {
                let entry = &self.state.bodies[&entity];
                if entry.parked {
                    return None;
                }
                let collider = entry.collider.as_ref()?;
                let ColliderSpec::Primitive(shape) = &collider.spec else {
                    return None;
                };
                let pose = self.from_world_tf(self.storage.world().body_transform(entry.body_id)?);
                Some(ColliderGeometry2d {
                    entity,
                    shape,
                    pose,
                    sensor: collider.sensor,
                })
            })
            .collect()
    }

    pub(crate) fn compound_colliders(&self) -> Vec<CompoundColliderGeometry2d<'_>> {
        self.body_entities()
            .into_iter()
            .filter_map(|entity| {
                let entry = &self.state.bodies[&entity];
                if entry.parked {
                    return None;
                }
                let collider = entry.collider.as_ref()?;
                let ColliderSpec::Compound(spec) = &collider.spec else {
                    return None;
                };
                let pose = self.from_world_tf(self.storage.world().body_transform(entry.body_id)?);
                Some(CompoundColliderGeometry2d::new(
                    entity,
                    pose,
                    collider.sensor,
                    spec,
                ))
            })
            .collect()
    }

    pub(crate) fn committed_collider_spec(
        &self,
        entity: Entity,
    ) -> Option<(&ColliderSpec, Option<MassProperties2d>)> {
        self.state
            .bodies
            .get(&entity)?
            .collider
            .as_ref()
            .map(|c| (&c.spec, c.mass))
    }

    pub(crate) fn committed_joint(&self, entity: Entity) -> Option<Joint2d> {
        self.state.joints.get(&entity).map(|j| j.spec)
    }

    pub(crate) fn committed_bodies(&self) -> Vec<PhysicsBodySample<PhysicsPose2d, Velocity2d>> {
        let mut samples: Vec<_> = self
            .state
            .bodies
            .iter()
            .filter_map(|(&entity, entry)| {
                let pose = self.from_world_tf(self.storage.world().body_transform(entry.body_id)?);
                let velocity = if entry.motion == RigidBodyMode::KinematicPosition {
                    Velocity2d {
                        linear: entry.kinematic_vel.0 * self.state.pixels_per_meter,
                        angular: entry.kinematic_vel.1,
                    }
                } else {
                    let (lin, ang) = self.storage.world().body_velocity(entry.body_id)?;
                    Velocity2d {
                        linear: self.from_world_vec(lin),
                        angular: ang,
                    }
                };
                let sleeping = !self
                    .storage
                    .world()
                    .is_body_awake(entry.body_id)
                    .unwrap_or(false);
                Some(PhysicsBodySample {
                    entity,
                    pose,
                    velocity,
                    sleeping,
                })
            })
            .collect();
        samples.sort_unstable_by_key(|sample| self.body_order_key(sample.entity));
        samples
    }

    pub(crate) fn committed_contacts(&self) -> Vec<ContactPair<Vec2>> {
        let mut contacts: Vec<_> = self
            .state
            .active_contacts
            .values()
            .map(|p| p.ordered_by(|e| self.body_order_key(e)))
            .collect();
        contacts.sort_unstable_by_key(|pair| {
            (
                self.body_order_key(pair.a),
                self.body_order_key(pair.b),
                pair.is_sensor,
            )
        });
        contacts
    }

    fn shape_part_index(&self, sid: ShapeId) -> u32 {
        self.state.shape_part_index(sid)
    }

    pub(crate) fn is_synchronized(&self) -> bool {
        self.state.synchronized
    }

    pub(crate) fn contains_body(&self, entity: Entity) -> bool {
        self.state.bodies.contains_key(&entity)
    }

    pub(crate) fn body_transform_changed(
        &self,
        entity: Entity,
        local: &Transform,
        tick: Tick,
    ) -> bool {
        let Some(entry) = self.state.bodies.get(&entity) else {
            return true;
        };
        !entry
            .written
            .is_some_and(|write| write.tick == tick && write.snapshot == *local)
            || !same_planar_pose(local, &entry.accepted)
    }

    pub(crate) fn body_entities(&self) -> Vec<Entity> {
        let mut entities: Vec<_> = self.state.bodies.keys().copied().collect();
        entities.sort_unstable_by_key(|&e| (self.body_order_key(e), e));
        entities
    }

    pub(crate) fn error_entities(&self) -> Vec<Entity> {
        self.state.errors.keys().copied().collect()
    }
}

impl BaryxWorldState2d {
    pub(crate) fn body_order_key(&self, entity: Entity) -> BodyOrder {
        self.bodies
            .get(&entity)
            .map(|entry| entry.order)
            .or_else(|| self.retired_order.get(&entity).copied())
            .unwrap_or((EntityOrderKey::Runtime(entity), None))
    }

    fn shape_part_index(&self, sid: ShapeId) -> u32 {
        self.shape_entities
            .get(&sid)
            .and_then(|e| self.bodies.get(e))
            .and_then(|entry| entry.collider.as_ref())
            .and_then(|col| col.shapes.iter().find(|s| s.id == sid))
            .map_or(0, |s| s.part_index as u32)
    }

    pub(super) fn is_sensor_entity(&self, entity: Entity) -> bool {
        self.bodies
            .get(&entity)
            .and_then(|entry| entry.collider.as_ref())
            .is_some_and(|col| col.sensor)
    }
}

impl crate::simulation::InterpolatedBody for BaryxBodyEntry {
    fn interpolation(&mut self) -> crate::simulation::BodyPoseMut<'_> {
        crate::simulation::BodyPoseMut {
            local_target: &mut self.local_target,
            parent_axes: &mut self.parent_axes,
            pose: &mut self.pose,
            accepted: &mut self.accepted,
            written: &mut self.written,
        }
    }
}
impl BaryxWorld2d {
    pub(crate) fn interpolation(
        &mut self,
    ) -> crate::simulation::InterpolationSet<'_, impl crate::simulation::InterpolatedBody> {
        crate::simulation::InterpolationSet {
            bodies: &mut self.state.bodies,
            visual: &mut self.state.visual_bodies,
            moving: &self.state.moving_bodies,
        }
    }
}
