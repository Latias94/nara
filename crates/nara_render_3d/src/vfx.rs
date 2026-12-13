//! Particles, world-space billboards, and ribbons for the 3D renderer.

use nara_app::{App, CoreStage, PluginError, VirtualTime};
use nara_core::{Color, Vec2};
use nara_ecs::{
    Component, IntoScheduleConfigs, Query, Res, World,
    bevy_ecs::{
        entity_disabling::DefaultQueryFilters,
        query::{AnyOf, FilteredAccess, QueryBuilder},
    },
};
use nara_render_data::TextureRef;
use nara_scene::{
    WorldOriginRebase, WorldOriginRebaseEvent, WorldOriginRebaseSet,
    spatial::{GlobalTransform3d, SpatialSet, Transform3d},
};

mod curve;
mod decal;
mod gpu_particles;
mod particle;
mod scene;
mod trail;

pub use curve::{LifetimeCurve, LifetimeCurveError};
pub use decal::{Decal3d, DecalCoverage3d, DecalMaterial3d, NotDecalReceiver};
pub(crate) use gpu_particles::GpuParticleSpawnClock;
pub use gpu_particles::{
    GpuParticleEmitter3d, GpuParticleSpawnShape3d, MAX_GPU_PARTICLES_PER_EMITTER,
};
pub use particle::{
    EmissionShape3d, MAX_PARTICLES_PER_EMITTER, ParticleEmitter3d, ParticleSettings3d,
    ParticleShape3d,
};
pub(crate) use scene::{QuadFacing, RibbonPoint, VfxGeometry, VfxItem, VfxScene, VfxStyle};
pub use trail::{MAX_POINTS_PER_TRAIL, Ribbon3d, Trail3d, TrailSettings3d};

pub(crate) const FULL_UV_RECT: [f32; 4] = [0.0, 0.0, 1.0, 1.0];

/// Maximum captured particle, billboard, and ribbon segment instances per render frame.
/// Effects that exceed the cap are omitted from that capture and remain in simulation.
pub const MAX_VFX_INSTANCES_PER_FRAME: usize = 65_536;

/// How an effect composites its linear color into the scene.
pub use nara_render_data::{GpuParticlePlayback, GpuParticlePlaybackMode, VfxBlendMode};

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
#[require(Transform3d)]
pub struct Billboard3d {
    pub alignment: BillboardAlignment3d,
    /// Full width and height in world units at unit transform scale.
    pub size: Vec2,
    /// Linear tint with straight alpha.
    pub color: Color,
    /// Optional resident image. The renderer uses white while it is unavailable.
    pub texture: Option<TextureRef>,
    /// Distance in world units over which the quad fades near opaque geometry. Zero uses a hard test.
    pub soft_depth: f32,
}

impl Billboard3d {
    #[must_use]
    pub fn with_image(mut self, image: impl Into<TextureRef>) -> Self {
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
    app.world_mut()?
        .register_component_hooks::<GpuParticleEmitter3d>()
        .try_on_remove(|mut world, context| {
            if let Some(mut playback) = world.get_mut::<GpuParticlePlayback>(context.entity) {
                *playback = GpuParticlePlayback::default();
            }
        })
        .ok_or_else(|| PluginError::SetupFailed {
            plugin: crate::RENDER_3D_CORE_PLUGIN_ID,
            message: "GPU particle emitter already has a removal hook".into(),
        })?;
    app.add_systems(WorldOriginRebase, rebase_vfx.in_set(WorldOriginRebaseSet))?
        .add_systems(
            CoreStage::PostUpdate,
            (advance_particles, record_trails, gpu_particles::advance)
                .after(SpatialSet::PostUpdate)
                .after(WorldOriginRebaseSet)
                .in_set(VfxSimulationSet)
                .after(nara_animation::PosePostProcessSet::SyncSockets),
        )?;
    Ok(())
}

fn rebase_vfx(world: &mut World) {
    let delta = -world.resource::<WorldOriginRebaseEvent>().delta;
    // Sleeping effects still need to cross the origin barrier with the rest of the world.
    let mut access = FilteredAccess::default();
    if let Some(filters) = world.get_resource::<DefaultQueryFilters>() {
        for component in filters.disabling_ids() {
            access.access_mut().add_archetypal(component);
        }
    }
    let mut query = QueryBuilder::<AnyOf<(&mut ParticleEmitter3d, &mut Trail3d)>>::new(world);
    query.extend_access(access);
    for (emitter, trail) in query.build().iter_mut(world) {
        if let Some(mut emitter) = emitter {
            emitter.translate_origin(delta);
        }
        if let Some(mut trail) = trail {
            trail.translate_origin(delta);
        }
    }
}

fn advance_particles(
    time: Res<VirtualTime>,
    mut emitters: Query<(&GlobalTransform3d, &mut ParticleEmitter3d)>,
) {
    let delta = time.delta.as_secs_f64();
    for (transform, mut emitter) in &mut emitters {
        emitter.advance(transform.affine(), delta);
    }
}

fn record_trails(time: Res<VirtualTime>, mut trails: Query<(&GlobalTransform3d, &mut Trail3d)>) {
    let delta = time.delta_seconds();
    for (transform, mut trail) in &mut trails {
        trail.advance(transform.translation(), delta);
    }
}

pub(crate) fn nonnegative(value: f32) -> f32 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    }
}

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
