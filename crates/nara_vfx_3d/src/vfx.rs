//! Particles, world-space billboards, and ribbons in 3D scenes.

use nara_app::{App, CoreStage, PluginError, VirtualTime};
use nara_asset::{AssetSlot, image::ImageAsset};
use nara_core::{Color, Vec2, Vec3};
use nara_ecs::{Component, Entity, IntoScheduleConfigs, Query, Res, bevy_ecs::query::AnyOf};
use nara_scene::{
    WorldOriginRebase, WorldOriginRebaseEvent, WorldOriginRebasePoses3d,
    spatial::{GlobalTransform, OriginRebaseHandlerSet, SpatialConsumerSet, Transform},
};

mod blade;
pub use blade::BladeTrail3d;
#[derive(Component, Debug, Default, Clone, Copy)]
pub struct VfxLighting3d {
    pub lit: bool,
    pub reactive: bool,
}
mod curve;
mod decal;
#[cfg(feature = "wgpu")]
pub(crate) mod gpu_origin;
mod particle;
#[cfg(any(feature = "wgpu", test))]
mod scene;
mod trail;

pub use curve::{LifetimeCurve, LifetimeCurveError};
pub use decal::{Decal3d, DecalCoverage3d, DecalMaterial3d, DecalPbrMaterial3d};
pub use nara_render_data_3d::NotDecalReceiver;
pub use nara_render_data_3d::gpu_particles3d::{
    GpuParticleEmitter3d, GpuParticleSpawnShape3d, MAX_GPU_PARTICLES_PER_EMITTER,
};
pub use particle::{
    EmissionShape3d, MAX_PARTICLES_PER_EMITTER, ParticleEmitter3d, ParticleFixedState3d,
    ParticleSettings3d, ParticleShape3d,
};
#[cfg(feature = "wgpu")]
pub(crate) use scene::{QuadFacing, RibbonPoint, VfxGeometry, VfxItem, VfxStyle};
#[cfg(any(feature = "wgpu", test))]
pub(crate) use scene::{VfxQueries, VfxScene};
pub use trail::{MAX_POINTS_PER_TRAIL, Trail3d, TrailSettings3d};

#[cfg(any(feature = "wgpu", test))]
pub(crate) const FULL_UV_RECT: [f32; 4] = [0.0, 0.0, 1.0, 1.0];

/// Maximum combined visible particles, billboards and ribbon segments submitted per view.
/// Each category can capture this many candidates independently before view culling.
/// Omitted effects remain in simulation.
pub const MAX_VFX_INSTANCES_PER_FRAME: usize = 65_536;

/// Higher priorities win budget ties, followed by ascending entity ID.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VfxPriority(pub i32);

/// Counts of valid CPU effect instances, before and after each admission step.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VfxBudgetStats {
    pub filtered: usize,
    pub capture_dropped: usize,
    pub captured: usize,
    pub view_culled: usize,
    pub view_dropped: usize,
    pub selected: usize,
}

/// How an effect composites its linear color into the scene.
pub use nara_render_data::{GpuParticlePlayback, GpuParticlePlaybackMode};
pub use nara_render_data_3d::VfxBlendMode;

/// Blend override for particles, billboards, and trails on this entity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Component)]
pub struct VfxBlend3d(pub VfxBlendMode);

/// Orientation of a world-space billboard.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BillboardAlignment3d {
    /// Both axes follow the camera, including camera roll.
    #[default]
    ScreenAligned,
    /// The billboard rotates about world `+Y` to face the camera.
    YAxis,
}

/// A textured world-space quad centered at the entity's world position.
#[derive(Clone, Debug, Component)]
#[require(Transform)]
pub struct Billboard3d {
    pub alignment: BillboardAlignment3d,
    /// Full width and height in world units at unit transform scale.
    pub size: Vec2,
    /// Linear tint with straight alpha.
    pub color: Color,
    /// Optional resident image. The renderer uses white while it is unavailable.
    pub texture: Option<AssetSlot<ImageAsset>>,
    /// Distance in world units over which the quad fades near opaque geometry. Zero uses a hard test.
    pub soft_depth: f32,
}

impl Billboard3d {
    #[must_use]
    pub fn with_image(mut self, image: impl Into<AssetSlot<ImageAsset>>) -> Self {
        self.texture = Some(image.into());
        self
    }
}

impl Default for Billboard3d {
    fn default() -> Self {
        Self {
            alignment: BillboardAlignment3d::ScreenAligned,
            size: Vec2::ONE,
            color: Color::WHITE,
            texture: None,
            soft_depth: 0.0,
        }
    }
}

/// World-space effects sample completed presentation transforms in this set.
pub use nara_render_data::VfxSimulationSet;

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    #[cfg(feature = "wgpu")]
    gpu_origin::install(app)?;
    app.register_fixed_checkpoint::<ParticleEmitter3d>()?;
    app.add_systems(
        CoreStage::FixedUpdate,
        advance_fixed_particles.in_set(nara_scene::spatial::SpatialFixedSet::Particles),
    )?;
    app.add_systems(
        WorldOriginRebase,
        blade::rebase_blades.in_set(OriginRebaseHandlerSet::Vfx3d),
    )?;
    app.add_systems(
        WorldOriginRebase,
        rebase_vfx.in_set(OriginRebaseHandlerSet::Vfx3d),
    )?
    .add_systems(
        CoreStage::PostUpdate,
        (
            advance_particles,
            record_trails,
            blade::record_blade_trails,
            (
                nara_render_data_3d::gpu_particles3d::advance,
                crate::effect::gpu_bursts,
            )
                .chain(),
        )
            .in_set(VfxSimulationSet)
            .in_set(SpatialConsumerSet::Vfx),
    )?;
    Ok(())
}

fn rebase_vfx(
    event: Res<WorldOriginRebaseEvent>,
    poses: Res<WorldOriginRebasePoses3d>,
    mut effects: Query<(Entity, AnyOf<(&mut ParticleEmitter3d, &mut Trail3d)>)>,
) {
    let fallback = -event.delta;
    for (entity, (emitter, trail)) in &mut effects {
        let displacement = poses.translate_position(entity, Vec3::ZERO, fallback);
        let residual = poses.translate_position(entity, -displacement, fallback);
        if displacement == Vec3::ZERO && residual == Vec3::ZERO {
            continue;
        }
        if let Some(mut emitter) = emitter {
            emitter.translate_origin((displacement.as_dvec3() + residual.as_dvec3()).to_array());
        }
        if let Some(mut trail) = trail {
            trail.rebase_positions(|position| poses.translate_position(entity, position, fallback));
        }
    }
}

fn advance_fixed_particles(
    time: Res<nara_app::FixedTime>,
    mut emitters: Query<(
        &GlobalTransform,
        &mut ParticleEmitter3d,
        Option<&crate::ParticleInteractions3d>,
    )>,
) {
    for (transform, mut emitter, options) in &mut emitters {
        if emitter.is_fixed(options) {
            emitter.advance(transform.affine(), time.delta().as_secs_f64());
        }
    }
}
fn advance_particles(
    time: Res<VirtualTime>,
    presentation: Option<Res<nara_render_data::CameraPresentationPoses>>,
    mut emitters: Query<(
        Entity,
        &GlobalTransform,
        &mut ParticleEmitter3d,
        Option<&crate::ParticleInteractions3d>,
    )>,
) {
    let delta = time.delta.as_secs_f64();
    for (entity, transform, mut emitter, options) in &mut emitters {
        if emitter.is_fixed(options) {
            continue;
        }
        let pose = presentation.as_deref().map_or_else(
            || transform.affine(),
            |poses| poses.resolve(entity, transform),
        );
        emitter.advance(pose, delta);
    }
}

fn record_trails(
    time: Res<VirtualTime>,
    presentation: Option<Res<nara_render_data::CameraPresentationPoses>>,
    mut trails: Query<(Entity, &GlobalTransform, &mut Trail3d)>,
) {
    let delta = time.delta_seconds();
    for (entity, transform, mut trail) in &mut trails {
        let pose = presentation.as_deref().map_or_else(
            || transform.affine(),
            |poses| poses.resolve(entity, transform),
        );
        trail.advance(pose.translation.into(), delta);
    }
}

pub(crate) fn nonnegative(value: f32) -> f32 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    }
}

#[cfg(any(feature = "wgpu", test))]
pub(crate) fn visible_color(color: Color) -> [f32; 4] {
    [
        nonnegative(color.r),
        nonnegative(color.g),
        nonnegative(color.b),
        nonnegative(color.a).min(1.0),
    ]
}

#[cfg(test)]
#[path = "../tests/unit/vfx/tests.rs"]
mod tests;
