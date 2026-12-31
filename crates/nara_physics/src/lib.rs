//! Fixed-step and stateless query contracts shared by the 2D and 3D physics crates.

mod area;
mod body;
mod character;
mod collision_filter;
mod contacts;
mod interpolation;
mod jumping;
mod material;
pub use material::PhysicsMaterial;
mod provenance;
mod static_query;

pub use area::{
    AreaOverlaps, AreaProperty, FluidEffects, PhysicsAreaOverrideMode, point_acceleration,
    submerged_fraction,
};
pub use body::{RigidBodyMode, parented_collider_rotation_2d};
pub use character::{
    CharacterPosture, CharacterPush, PendingCharacterPush, PoseSource, PostureAdjustment,
    PostureSnapshot, encode_pending_pushes,
};
pub use collision_filter::{CollisionGroups2d, CollisionGroups3d, CollisionLayerMask};
pub use contacts::{
    ActiveShapePairs, ContactForceEvent, ContactLifecycle, ContactManifold, ContactPoint, HitRank,
    canonical_entity_pair, drain_contact_transitions, encode_active_contacts,
    encode_contact_transitions, merge_contacts, nearest_hit, normalize_forces,
};
pub use interpolation::{collect_writeback_candidates, commit_pose, interpolation_weight};
pub use jumping::{CoyoteTimer, JumpBuffer, JumpTimers};
pub use provenance::PhysicsProvenance;
pub use static_query::{
    StaticColliderId, StaticQueryFilter, StaticRayHit, StaticShapeContact, StaticShapeContacts,
    contact_prediction, valid_query_distance,
};

use nara_app::{App, CoreStage, FixedSimSet, PluginError};
use nara_ecs::{Component, Entity, IntoScheduleConfigs, Resource, SystemSet};

/// Standard Earth surface gravitational acceleration (`m/s²`).
pub const GRAVITY_METERS_PER_SECOND_SQUARED: f32 = 9.81;
/// Minimum upward normal dot product treated as walkable ground.
pub const GROUND_DOT: f32 = 1.0e-3;
/// Default downward ground-probe prediction distance in simulation units.
pub const GROUND_PREDICTION: f32 = 0.05;

/// Converts a single-step Nara damping coefficient (`v' = v / (1 + d * dt)`) into the
/// equivalent per-substep Baryx rate (`v' = v / (1 + d_sub * dt / N)^N`).
#[inline]
#[must_use]
pub fn baryx_equivalent_damping(damping: f32, dt: f32, substeps: u32) -> f32 {
    if damping <= 0.0 || dt <= 0.0 || substeps <= 1 || !damping.is_finite() || !dt.is_finite() {
        return damping;
    }
    let n = f64::from(substeps);
    let dt64 = f64::from(dt);
    let d64 = f64::from(damping);
    let per_substep = (n / dt64) * ((1.0 + d64 * dt64).powf(1.0 / n) - 1.0);
    if per_substep.is_finite() && per_substep >= 0.0 {
        per_substep as f32
    } else {
        damping
    }
}

/// Canonical `f32` bit pattern for deterministic checkpoint sorting (`-0.0 -> +0.0`, NaNs unified).
#[inline]
#[must_use]
pub fn canon_f32_bits(value: f32) -> u32 {
    if value == 0.0 {
        0.0_f32.to_bits()
    } else if value.is_nan() {
        f32::NAN.to_bits()
    } else {
        value.to_bits()
    }
}

/// Converts spring stiffness and damping into `(hertz, damping_ratio)` for soft constraints.
#[inline]
#[must_use]
pub fn spring_softness(
    inv_mass_a: f32,
    inv_mass_b: f32,
    stiffness: f32,
    damping: f32,
    min_eff_mass: f32,
) -> (f32, f32) {
    if !(stiffness > 0.0 && stiffness.is_finite()) {
        return (0.01, 0.0);
    }
    let inv_sum = f64::from(inv_mass_a) + f64::from(inv_mass_b);
    let eff_mass = if inv_sum > 0.0 && inv_sum.is_finite() {
        (1.0 / inv_sum).max(f64::from(min_eff_mass))
    } else {
        1.0
    };
    let k = f64::from(stiffness);
    let omega = (k / eff_mass).sqrt();
    let hertz = (omega / std::f64::consts::TAU).clamp(0.01, 120.0) as f32;
    let denom = 2.0 * (k * eff_mass).sqrt();
    let damping_ratio = if damping <= 0.0 || !damping.is_finite() || denom <= 0.0 {
        0.0
    } else {
        (f64::from(damping) / denom).clamp(0.0, 10.0) as f32
    };
    (hertz, damping_ratio)
}

/// Selects which physics solver backs a Nara physics world or static collision scene.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PhysicsBackend {
    /// Rapier physics solver (`rapier2d` / `rapier3d`).
    Rapier,
    /// Baryx physics solver (`baryx-2d` / `baryx-3d`).
    Baryx,
}

/// Whether a displacement or AABB extent has a representable squared length
/// in Rapier's f32 arithmetic. Nonfinite components also make the sum nonfinite.
#[must_use]
pub fn has_finite_squared_length<const N: usize>(components: [f32; N]) -> bool {
    components
        .into_iter()
        .map(|v| v * v)
        .sum::<f32>()
        .is_finite()
}

/// Transforms local bounds by the supplied world basis columns and rounds each
/// endpoint outward. Projecting endpoints avoids cancellation in center ± half-size.
#[must_use]
pub fn transformed_aabb<const N: usize>(
    mins: [f32; N],
    maxs: [f32; N],
    translation: [f32; N],
    basis: [[f64; N]; N],
) -> ([f32; N], [f32; N]) {
    let mut lower = translation.map(f64::from);
    let mut upper = lower;
    for ((column, min), max) in basis.into_iter().zip(mins).zip(maxs) {
        for (axis, scale) in column.into_iter().enumerate() {
            let a = scale * f64::from(min);
            let b = scale * f64::from(max);
            lower[axis] += a.min(b);
            upper[axis] += a.max(b);
        }
    }
    let round_up = |x: f64| {
        let rounded = x as f32;
        if f64::from(rounded) < x {
            rounded.next_up()
        } else {
            rounded
        }
    };
    (lower.map(|x| -round_up(-x)), upper.map(round_up))
}

/// Geometry for an active contact query. The point is in world space and the normal points
/// from `a` to `b`. A zero normal indicates that geometry was unavailable for the overlap.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContactPair<V> {
    /// First collider in stable identity order where available.
    pub a: Entity,
    pub b: Entity,
    pub point: V,
    pub normal: V,
    pub penetration: f32,
    pub is_sensor: bool,
}

/// Solver output for a committed rigid body at a fixed boundary.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PhysicsBodySample<P, V> {
    pub entity: Entity,
    pub pose: P,
    pub velocity: V,
    pub sleeping: bool,
}

/// Per-entity visual transform interpolation mode between fixed physics steps.
///
/// Attaching this component overrides [`PhysicsInterpolationSettings::default_mode`].
/// `Default` selects [`Self::Interpolate`] so spawning `(RigidBody, PhysicsInterpolation::default())`
/// enables smooth high-refresh rendering immediately.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[component(summary_tick)]
pub enum PhysicsInterpolation {
    /// Do not smooth visual transforms between fixed physics ticks.
    None,
    /// Smoothly interpolate visual transforms from the previous fixed pose to the current pose
    /// using [`nara_app::RenderTime::interpolation_alpha`].
    #[default]
    Interpolate,
    /// Predict visual transforms ahead of the current fixed pose using the latest step delta
    /// and [`nara_app::RenderTime::interpolation_alpha`].
    Extrapolate,
}

/// World-wide default interpolation mode for physics bodies without an explicit
/// [`PhysicsInterpolation`] component.
///
/// Defaults to [`PhysicsInterpolation::None`] so headless deterministic simulations read exact
/// post-step transforms; interactive games can set [`Self::interpolated()`].
#[derive(Resource, Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhysicsInterpolationSettings {
    pub default_mode: PhysicsInterpolation,
}

impl Default for PhysicsInterpolationSettings {
    fn default() -> Self {
        Self {
            default_mode: PhysicsInterpolation::None,
        }
    }
}

impl PhysicsInterpolationSettings {
    #[must_use]
    pub const fn interpolated() -> Self {
        Self {
            default_mode: PhysicsInterpolation::Interpolate,
        }
    }

    #[must_use]
    pub const fn extrapolated() -> Self {
        Self {
            default_mode: PhysicsInterpolation::Extrapolate,
        }
    }

    #[must_use]
    pub const fn disabled() -> Self {
        Self {
            default_mode: PhysicsInterpolation::None,
        }
    }
}

/// Physics systems run in dimension order within [`FixedSimSet::PhysicsStep`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub enum PhysicsStep {
    TwoD,
    ThreeD,
}

#[derive(Resource, Default)]
struct SharedPhysicsInstalled;

/// Installs shared interpolation settings and physics dimension order once.
pub fn install_physics_schedule(app: &mut App) -> Result<(), PluginError> {
    if app.world().contains_resource::<SharedPhysicsInstalled>() {
        return Ok(());
    }
    app.register_fixed_checkpoint::<CharacterPosture>()?
        .register_fixed_checkpoint::<CharacterPush>()?
        .init_resource::<PhysicsInterpolationSettings>()?
        .configure_sets(
            CoreStage::FixedUpdate,
            (PhysicsStep::TwoD, PhysicsStep::ThreeD)
                .chain()
                .in_set(FixedSimSet::PhysicsStep),
        )?
        .init_resource::<SharedPhysicsInstalled>()?;
    Ok(())
}

#[cfg(test)]
mod param_hygiene {
    use nara_ecs::{Local, SystemParam, bevy_ecs::world::FromWorld};
    trait Fetch<'s, 'a> {}
    impl Fetch<'_, '_> for u32 {}
    trait Flag<const N: usize> {}
    impl Flag<1> for u32 {}
    macro_rules! flag {
        ('s) => {
            1
        };
    }

    #[derive(SystemParam)]
    #[system_param(builder)]
    struct P<'s, PBuilder: Send + FromWorld + 'static>(Local<'s, PBuilder>)
    where
        &'s PBuilder: 's,
        PBuilder: for<'a> Fetch<'s, 'a> + Flag<{ flag!('s) }>;

    #[test]
    fn local_param_supports_borrow_bounds_and_builder_names() {
        fn check<T: nara_ecs::bevy_ecs::system::SystemParam>() {}
        check::<P<'static, u32>>();
        let _builder = PBuilder(nara_ecs::bevy_ecs::system::ParamBuilder);
        let _read = |p: P<'_, u32>| *p.0;
    }
}
