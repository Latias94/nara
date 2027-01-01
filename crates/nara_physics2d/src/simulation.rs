use std::sync::Weak;

use nara_app::diagnostics::emit_diagnostic_to_tracing;
use nara_core::{Diagnostic, DiagnosticSeverity, Vec2};
use nara_ecs::{
    Entity, Has, Local, Or, Query, Res, ResMut, Resource, With,
    bevy_ecs::{self, change_detection::Tick, entity::EntityHashSet, query::QueryData},
};
use nara_physics::{ContactManifold, ContactPair, PhysicsInterpolation, RigidBodyMode};
use nara_scene::{
    EntityIdentity, EntityOrderKey,
    components::RigidBody3d,
    spatial::{ChildOf, GlobalTransform, Transform},
};

use crate::{
    Ccd2d, CharacterMotor2d, Collider2d, CollisionGroups2d, CompoundBox2d, CompoundCollider2d,
    CompoundPart2d, Joint2d, JointMotor2d, MassProperties2d, OneWayCollider2d, PhysicsBackend,
    PhysicsError2d, PhysicsMaterial, PhysicsPose2d, RigidBody2d, Sensor2d, Teleport2d,
    backend::WorldInner2d, dynamics::DynamicsInput, positive_finite,
};

#[cfg(feature = "rapier")]
mod areas;
#[cfg(feature = "rapier")]
pub(crate) use areas::{AreaScratch, AreaState};

mod checkpoint;
pub use checkpoint::PhysicsCheckpoint2d;

mod dirty;
pub(crate) use dirty::{Membership, refresh_membership};

#[cfg(feature = "rapier")]
mod events;
#[cfg(feature = "rapier")]
pub(crate) use events::RapierEvents;

mod static_queries;
pub(crate) use static_queries::sync_static_queries;
mod stepping;
#[cfg(feature = "rapier")]
pub(crate) use stepping::BackendStepScratch;
#[cfg(feature = "baryx")]
pub(crate) use stepping::DropThroughs;
pub(crate) use stepping::{
    DisabledBodies, StepQueries, registration_order, should_park, step_physics,
    write_back_dynamic_state,
};

mod interpolation;
#[cfg(any(test, feature = "baryx"))]
pub(crate) use interpolation::BodyPoseMut;
#[cfg(feature = "baryx")]
pub(crate) use interpolation::InterpolationSet;
pub(crate) use interpolation::{
    InterpolatedBody, PreviousPhysicsPose2d, interpolate_physics_transforms,
    restore_physics_transforms, same_planar_pose, same_rotation,
};

mod origin;
pub(crate) use origin::{RebaseContext, RebaseInputs, rebase_physics};

use nara_physics::GRAVITY_METERS_PER_SECOND_SQUARED;

pub(crate) type AreaInputs<'w, 's> = Query<'w, 's, (Entity, &'static crate::PhysicsArea2d)>;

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
            || !pixels_per_meter.recip().is_finite()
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
pub(crate) struct WorldConfigWatch {
    pub(crate) world: Weak<()>,
    pub(crate) active: Option<Physics2dConfig>,
    pub(crate) warned_replacement: bool,
    pub(crate) warned_scale: bool,
}

impl WorldConfigWatch {
    pub(crate) fn resolve(
        &mut self,
        identity: &std::sync::Arc<()>,
        configured: bool,
        pixels_per_meter: f32,
        config: Physics2dConfig,
    ) -> Option<Physics2dConfig> {
        let same_world = std::ptr::eq(self.world.as_ptr(), std::sync::Arc::as_ptr(identity));
        if configured {
            self.active =
                Some(Physics2dConfig::with_pixels_per_meter(pixels_per_meter).unwrap_or_default());
        } else if same_world {
            self.active = None;
        }
        let running = self.active.is_some();
        let active = *self.active.get_or_insert(config);
        if active != config && !self.warned_scale {
            self.warned_scale = true;
            warn_config(
                "physics2d.scale-changed",
                "Ignored a 2D physics scale change after simulation started",
            );
        }
        if !configured || !same_world {
            if running && !same_world && !self.warned_replacement {
                self.warned_replacement = true;
                warn_config(
                    "physics2d.world-replaced",
                    "The 2D physics world was replaced after simulation started; live solver state was lost",
                );
            }
            self.world = std::sync::Arc::downgrade(identity);
            Some(active)
        } else {
            None
        }
    }
}

pub(crate) fn configure_world(
    config: Res<Physics2dConfig>,
    mut physics: ResMut<PhysicsWorld2d>,
    mut watch: Local<WorldConfigWatch>,
) {
    match &mut physics.inner {
        #[cfg(feature = "rapier")]
        WorldInner2d::Rapier(world) => world.configure(*config, &mut watch),
        #[cfg(feature = "baryx")]
        WorldInner2d::Baryx(world) => world.configure(*config, &mut watch),
    }
}

pub(crate) fn warn_config(code: &str, message: &str) {
    emit_diagnostic_to_tracing(&Diagnostic {
        severity: DiagnosticSeverity::Warning,
        code: Some(code.into()),
        message: message.into(),
        location: None,
    });
}

/// The latest committed fixed-step physics state. Queries reuse the active solver's acceleration
/// structure.
///
/// Changes in ECS become queryable when the next [`crate::Physics2dSet::Step`] completes. Queries
/// made before that boundary use the previous step, or an empty world before the first step.
#[derive(Resource, Default)]
#[require(nara_app::FixedCheckpointRequirement("PhysicsWorld2d (nara_net/physics-2d)"))]
pub struct PhysicsWorld2d {
    pub(crate) inner: WorldInner2d,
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
    pub(crate) const fn new(
        entity: Entity,
        pose: PhysicsPose2d,
        sensor: bool,
        spec: &'a CompoundCollider2d,
    ) -> Self {
        Self {
            entity,
            pose,
            sensor,
            spec,
        }
    }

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
    /// Creates a new physics world backed by the default compiled backend.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a new physics world backed by `backend`, returning an error when `backend` is not
    /// compiled into this build.
    pub fn try_with_backend(backend: PhysicsBackend) -> Result<Self, PhysicsError2d> {
        Ok(Self {
            inner: WorldInner2d::try_new(backend)?,
        })
    }

    /// Creates a new physics world backed by `backend`.
    ///
    /// # Panics
    ///
    /// Panics if `backend` is not compiled into this build. Prefer [`Self::try_with_backend`]
    /// when selecting a backend dynamically.
    #[must_use]
    pub fn with_backend(backend: PhysicsBackend) -> Self {
        Self::try_with_backend(backend).expect("requested PhysicsBackend is not compiled")
    }

    /// Creates a new physics world backed by `baryx-2d`.
    #[cfg(feature = "baryx")]
    #[must_use]
    pub fn new_baryx() -> Self {
        Self::with_backend(PhysicsBackend::Baryx)
    }

    /// Creates a new physics world backed by `rapier2d`.
    #[cfg(feature = "rapier")]
    #[must_use]
    pub fn new_rapier() -> Self {
        Self::with_backend(PhysicsBackend::Rapier)
    }

    /// Returns which solver backend powers this world.
    #[must_use]
    pub fn backend(&self) -> PhysicsBackend {
        self.inner.backend()
    }

    /// Returns the solver provenance metadata for this world's active backend.
    #[must_use]
    pub fn provenance(&self) -> nara_physics::PhysicsProvenance {
        self.inner.provenance()
    }

    /// Returns the deterministic canonical 256-bit state digest when backed by `baryx-2d`.
    #[cfg(feature = "baryx")]
    #[must_use]
    pub fn baryx_state_digest(&self) -> Option<Result<[u8; 32], PhysicsError2d>> {
        match &self.inner {
            WorldInner2d::Baryx(world) => Some(world.state_digest()),
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(_) => None,
        }
    }

    /// Encodes the binary `BARYXWLD` world state when backed by `baryx-2d`.
    #[cfg(feature = "baryx")]
    #[must_use]
    pub fn encode_baryx_binary_state(&self) -> Option<Result<Vec<u8>, PhysicsError2d>> {
        match &self.inner {
            WorldInner2d::Baryx(world) => Some(world.encode_binary_state()),
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(_) => None,
        }
    }

    #[cfg(all(test, feature = "rapier"))]
    pub(crate) fn as_rapier(&self) -> &crate::backend::rapier::RapierWorld2d {
        match &self.inner {
            WorldInner2d::Rapier(world) => world,
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(_) => panic!("expected Rapier 2D backend"),
        }
    }

    #[cfg(all(test, feature = "rapier"))]
    pub(crate) fn as_rapier_mut(&mut self) -> &mut crate::backend::rapier::RapierWorld2d {
        match &mut self.inner {
            WorldInner2d::Rapier(world) => world,
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(_) => panic!("expected Rapier 2D backend"),
        }
    }

    #[must_use]
    pub fn pixels_per_meter(&self) -> f32 {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => world.pixels_per_meter(),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => world.pixels_per_meter(),
        }
    }

    /// World gravity in scene units per second squared.
    #[must_use]
    pub fn gravity(&self) -> Vec2 {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => world.gravity(),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => world.gravity(),
        }
    }

    /// Sets finite gravity for the next tick and wakes sleeping bodies when it changes.
    pub fn set_gravity(&mut self, gravity: Vec2) -> Result<(), PhysicsError2d> {
        match &mut self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => world.set_gravity(gravity),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => world.set_gravity(gravity),
        }
    }

    /// Reports why the last step rejected a body or area input. Repairing ECS inputs admits it on a later tick.
    #[must_use]
    pub fn body_error(&self, entity: Entity) -> Option<PhysicsError2d> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => world.body_error(entity),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => world.body_error(entity),
        }
    }

    /// Reports why a joint owner was excluded by the last step. Physics retries it each tick.
    #[must_use]
    pub fn joint_error(&self, owner: Entity) -> Option<PhysicsError2d> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => world.joint_error(owner),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => world.joint_error(owner),
        }
    }

    /// Whether the joint on this entity is present after the last step.
    #[must_use]
    pub fn contains_joint(&self, owner: Entity) -> bool {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => world.contains_joint(owner),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => world.contains_joint(owner),
        }
    }

    /// Iterates committed single shapes, including sensors. See [`Self::compound_colliders`]
    /// for compound shapes.
    pub fn colliders(&self) -> impl Iterator<Item = ColliderGeometry2d<'_>> {
        let items = match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => world.colliders(),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => world.colliders(),
        };
        items.into_iter()
    }

    /// Iterates committed compound geometry, including sensors.
    pub fn compound_colliders(&self) -> impl Iterator<Item = CompoundColliderGeometry2d<'_>> + '_ {
        let items = match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => world.compound_colliders(),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => world.compound_colliders(),
        };
        items.into_iter()
    }

    /// The committed ordering key. Generated tilemap colliders use the map identity and
    /// their grid slot so rebuilding them preserves the order across different ECS IDs.
    pub fn body_order_key(&self, entity: Entity) -> (EntityOrderKey, Option<usize>) {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => world.body_order_key(entity),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => world.body_order_key(entity),
        }
    }

    /// The last committed world pose, including collider-only and parked entities.
    #[must_use]
    pub fn body_pose(&self, entity: Entity) -> Option<PhysicsPose2d> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => world.body_pose(entity),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => world.body_pose(entity),
        }
    }

    /// Active non-sensor patches for this unordered pair at the last committed fixed step.
    /// Reads the checkpointed solver state, including sleeping contacts.
    pub fn contact_manifolds(&self, first: Entity, second: Entity) -> Vec<ContactManifold<Vec2>> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => world.contact_manifolds(first, second),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => world.contact_manifolds(first, second),
        }
    }

    /// Returns active solid contacts and sensor overlaps in identity order.
    pub fn contacts_with(&self, entity: Entity) -> Vec<ContactPair<Vec2>> {
        let mut contacts = Vec::new();
        self.contacts_with_into(entity, &mut contacts);
        contacts
    }

    /// Reuse caller-owned storage for repeated contact queries in identity order.
    pub fn contacts_with_into(&self, entity: Entity, contacts: &mut Vec<ContactPair<Vec2>>) {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => world.contacts_with_into(entity, contacts),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => world.contacts_with_into(entity, contacts),
        }
    }

    pub(crate) fn record_character_target(&mut self, entity: Entity, target: MotorTarget) {
        match &mut self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => {
                world.record_character_target(entity, target);
            }
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => {
                world.record_character_target(entity, target);
            }
        }
    }

    pub(crate) fn motor_base(&self, entity: Entity, local: &Transform) -> PhysicsPose2d {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => world.motor_base(entity, local),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => world.motor_base(entity, local),
        }
    }

    pub(crate) fn is_synchronized(&self) -> bool {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => world.is_synchronized(),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => world.is_synchronized(),
        }
    }

    pub(crate) fn contains_body(&self, entity: Entity) -> bool {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => world.contains_body(entity),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => world.contains_body(entity),
        }
    }

    pub(crate) fn body_transform_changed(
        &self,
        entity: Entity,
        local: &Transform,
        tick: Tick,
    ) -> bool {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => world.body_transform_changed(entity, local, tick),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => world.body_transform_changed(entity, local, tick),
        }
    }

    pub(crate) fn body_entities(&self) -> Vec<Entity> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => world.body_entities(),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => world.body_entities(),
        }
    }

    pub(crate) fn error_entities(&self) -> Vec<Entity> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => world.error_entities(),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => world.error_entities(),
        }
    }

    pub(crate) fn retain_posture_residuals(&mut self, keep: impl FnMut(Entity) -> bool) {
        match &mut self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => world.retain_posture_residuals(keep),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => world.retain_posture_residuals(keep),
        }
    }

    pub(crate) fn posture_residual(&self, entity: Entity) -> [f64; 2] {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => world.posture_residual(entity),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => world.posture_residual(entity),
        }
    }

    pub(crate) fn set_posture_residual(&mut self, entity: Entity, residual: [f64; 2]) {
        match &mut self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => world.set_posture_residual(entity, residual),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => world.set_posture_residual(entity, residual),
        }
    }

    pub(crate) fn remove_posture_residual(&mut self, entity: Entity) {
        match &mut self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => world.remove_posture_residual(entity),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => world.remove_posture_residual(entity),
        }
    }
}

pub(crate) type JointInputs<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static Joint2d,
        Option<&'static JointMotor2d>,
        Option<&'static EntityIdentity>,
    ),
>;

#[derive(Clone, Copy)]
pub(crate) struct TransformWrite {
    pub(crate) snapshot: Transform,
    pub(crate) tick: Tick,
}

#[derive(Clone, Copy)]
pub(crate) struct MotorTarget {
    pub(crate) before: Transform,
    pub(crate) posture: Option<PhysicsPose2d>,
    pub(crate) target: PhysicsPose2d,
    pub(crate) written: Transform,
}

impl MotorTarget {
    pub(crate) fn chain(previous: Option<Self>, next: Self) -> Self {
        let Some(prev) = previous.filter(|prev| same_planar_pose(&next.before, &prev.written))
        else {
            return next;
        };
        // Preserve an uncommitted posture baseline if a failed step rolled the native body
        // back to `prev.before` before a retry tick moved from `prev.written`.
        let posture = next.posture.or_else(|| {
            prev.posture
                .map(|p| PhysicsPose2d::new(p.translation, next.target.rotation))
        });
        Self {
            before: prev.before,
            posture,
            target: next.target,
            written: next.written,
        }
    }
}

pub(crate) fn reserves_pose_3d(body: Option<&RigidBody3d>) -> bool {
    body.is_some_and(|body| body.mode != RigidBodyMode::Static)
}

pub(crate) type BodyOrder = (EntityOrderKey, Option<usize>);

#[derive(Clone)]
/// Collider definition in the committed solver, which can lag a pending ECS edit.
pub enum ColliderSpec {
    Primitive(Collider2d),
    Compound(CompoundCollider2d),
}

#[derive(QueryData)]
pub(crate) struct BodyInput {
    pub(crate) entity: Entity,
    pub(crate) identity: Option<&'static EntityIdentity>,
    pub(crate) tilemap_order: Option<&'static crate::tilemap::TilemapColliderOrder>,
    pub(crate) local: Option<&'static Transform>,
    pub(crate) global: Option<&'static GlobalTransform>,
    pub(crate) kind: Option<&'static RigidBody2d>,
    pub(crate) body_3d: Option<&'static RigidBody3d>,
    pub(crate) collider: Option<&'static Collider2d>,
    pub(crate) compound: Option<&'static CompoundCollider2d>,
    pub(crate) groups: Option<&'static CollisionGroups2d>,
    pub(crate) material: Option<&'static PhysicsMaterial>,
    pub(crate) one_way: Option<&'static OneWayCollider2d>,
    pub(crate) mass: Option<&'static MassProperties2d>,
    pub(crate) interpolation: Option<&'static PhysicsInterpolation>,
    pub(crate) dynamics: DynamicsInput,
    pub(crate) ccd: Has<Ccd2d>,
    pub(crate) motor: Has<CharacterMotor2d>,
    pub(crate) parented: Has<ChildOf>,
    pub(crate) sensor: Has<Sensor2d>,
    pub(crate) teleport: Has<Teleport2d>,
}

impl BodyInputItem<'_, '_> {
    pub(crate) fn order_key(&self) -> BodyOrder {
        self.tilemap_order.map_or_else(
            || (EntityOrderKey::new(self.entity, self.identity), None),
            |order| (order.0, Some(order.1)),
        )
    }
}

pub(crate) type BodyFilter = Or<(
    With<RigidBody2d>,
    With<Collider2d>,
    With<CompoundCollider2d>,
)>;

pub(crate) fn warn_rejection(entity: Entity, kind: &str, error: PhysicsError2d) {
    emit_diagnostic_to_tracing(&Diagnostic {
        severity: DiagnosticSeverity::Warning,
        code: Some("physics2d.rejected-input".into()),
        message: format!("Rejected 2D physics {kind} on {entity}: {error}"),
        location: None,
    });
}

#[derive(Default)]
pub(crate) struct RejectionWarnings(pub(crate) EntityHashSet);

impl RejectionWarnings {
    pub(crate) fn report(&mut self, entity: Entity, kind: &str, error: PhysicsError2d) {
        if self.0.insert(entity) {
            warn_rejection(entity, kind, error);
        }
    }
}

#[cfg(test)]
pub(crate) const TEST_BACKENDS: &[PhysicsBackend] = &[
    #[cfg(feature = "rapier")]
    PhysicsBackend::Rapier,
    #[cfg(feature = "baryx")]
    PhysicsBackend::Baryx,
];
#[cfg(test)]
impl PhysicsWorld2d {
    fn test_body(&mut self, e: Entity) -> (bool, BodyPoseMut<'_>) {
        match &mut self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(w) => {
                let b = w.bodies.get_mut(&e).unwrap();
                (b.parked, b.interpolation())
            }
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(w) => w.test_body(e),
        }
    }
    fn test_counts(&self) -> (usize, usize, usize) {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(w) => (
                w.synced_last_tick,
                w.writeback_candidates_last_tick,
                w.written_back_last_tick,
            ),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(w) => (
                w.synced_last_tick,
                w.writeback_candidates_last_tick,
                w.written_back_last_tick,
            ),
        }
    }
}

#[test]
fn pixels_per_meter_rejects_infinite_reciprocal() {
    assert!(Physics2dConfig::with_pixels_per_meter(f32::from_bits(1)).is_err());
}
