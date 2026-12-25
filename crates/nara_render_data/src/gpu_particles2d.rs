use nara_asset::{AssetSlot, image::ImageAsset};
use nara_core::{Color, RenderLayerMask, Vec2};
use nara_ecs::{
    Component,
    bevy_ecs::{lifecycle::HookContext, world::DeferredWorld},
};
use nara_reflect::{Schema, SchemaValue};
use nara_scene::spatial::Transform;

use crate::{
    AlphaMode, EmissionBatch, EmissionState, GpuParticleDimension, GpuParticlePlayback,
    TextureRegion,
};

pub const MAX_GPU_PARTICLES_PER_EMITTER_2D: u32 = crate::particles::MAX_GPU_POOL_SIZE;

#[derive(Debug, Default, Clone, Copy, PartialEq, SchemaValue)]
pub enum GpuParticleSpawnShape2d {
    #[default]
    #[schema(discriminant = 0)]
    Point,
    #[schema(discriminant = 1)]
    Circle { radius: f32, ring_only: bool },
    #[schema(discriminant = 2)]
    Box { half_extents: Vec2 },
    /// A line segment on the emitter's local X axis.
    #[schema(discriminant = 3)]
    Edge { half_length: f32 },
}

/// An unlit GPU particle system. Particle sizes and speeds are in 2D world units.
#[derive(Debug, Clone, PartialEq, Component, Schema)]
#[schema(
    id = "nara.GpuParticleEmitter2d",
    version = 1,
    group = "Rendering",
    default,
    authoring_initial
)]
#[require(Transform, GpuParticlePlayback)]
#[component(on_add = attach_playback, on_remove = detach_playback)]
pub struct GpuParticleEmitter2d {
    pub max_particles: u32,
    pub emission_rate: f32,
    /// Number emitted on the first running step after creation or reset.
    pub initial_burst: u32,
    /// Emit the initial burst once, then let it finish its lifetime.
    pub one_shot: bool,
    pub lifetime_min: f32,
    pub lifetime_max: f32,
    pub speed_min: f32,
    pub speed_max: f32,
    pub direction: Vec2,
    /// Total width of the spawn cone centered on `direction`.
    pub spread_radians: f32,
    pub gravity: Vec2,
    pub drag: f32,
    pub radial_accel: f32,
    pub tangential_accel: f32,
    pub start_size: f32,
    pub end_size: f32,
    pub start_color: Color,
    pub end_color: Color,
    pub shape: GpuParticleSpawnShape2d,
    pub texture: Option<AssetSlot<ImageAsset>>,
    pub uv_rect: TextureRegion,
    pub alpha_mode: AlphaMode,
    /// Primary painter order before the world Z and `z_order` offset.
    pub layer: i32,
    /// Added to the entity's world Z for painter ordering.
    pub z_order: f32,
    /// Effective layers can be overridden by a [`crate::RenderLayers`] component.
    pub layers: RenderLayerMask,
    /// Seeds subsequent births. Editing this does not reset existing particles.
    pub seed: u32,
    /// Simulate and draw in emitter space, including gravity and particle size.
    /// World-space particles inherit the authored affine transform at birth, independent of view parallax.
    pub local_space: bool,
}

fn attach_playback(world: DeferredWorld<'_>, context: HookContext) {
    GpuParticleDimension::TwoD.attach(world, context.entity);
}

fn detach_playback(world: DeferredWorld<'_>, context: HookContext) {
    GpuParticleDimension::TwoD.detach(world, context.entity);
}

impl Default for GpuParticleEmitter2d {
    fn default() -> Self {
        Self {
            max_particles: 16_384,
            emission_rate: 256.0,
            initial_burst: 0,
            one_shot: false,
            lifetime_min: 0.5,
            lifetime_max: 1.5,
            speed_min: 60.0,
            speed_max: 140.0,
            direction: Vec2::Y,
            spread_radians: std::f32::consts::FRAC_PI_2,
            gravity: Vec2::new(0.0, -240.0),
            drag: 0.0,
            radial_accel: 0.0,
            tangential_accel: 0.0,
            start_size: 8.0,
            end_size: 2.0,
            start_color: Color::WHITE,
            end_color: Color::rgba(1.0, 1.0, 1.0, 0.0),
            shape: GpuParticleSpawnShape2d::Point,
            texture: None,
            uv_rect: TextureRegion::FULL,
            alpha_mode: AlphaMode::Blend(nara_asset::BlendMode::Straight),
            layer: 0,
            z_order: 0.0,
            layers: RenderLayerMask::DEFAULT,
            seed: 0,
            local_space: false,
        }
    }
}

impl GpuParticleEmitter2d {
    /// Headless birth budget for one running step. The GPU applies the live free-slot limit
    /// in its compute pass and keeps its own fractional clock.
    pub fn advance_emission(
        &self,
        state: &mut EmissionState,
        dt: f32,
        extra_burst: u32,
    ) -> EmissionBatch {
        let rate = if self.one_shot {
            0.0
        } else {
            self.emission_rate
        };
        state.advance_gpu(
            f64::from(dt),
            rate,
            self.capacity(),
            self.initial_burst,
            extra_burst,
        )
    }

    pub const fn capacity(&self) -> u32 {
        if self.max_particles > MAX_GPU_PARTICLES_PER_EMITTER_2D {
            MAX_GPU_PARTICLES_PER_EMITTER_2D
        } else {
            self.max_particles
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_and_explicit_gpu_bursts_share_capacity() {
        let emitter = GpuParticleEmitter2d {
            max_particles: 5,
            initial_burst: 4,
            one_shot: true,
            ..Default::default()
        };
        let mut state = EmissionState::default();
        assert_eq!(emitter.advance_emission(&mut state, 0.0, 0).spawn_count, 0);
        assert_eq!(emitter.advance_emission(&mut state, 1.0, 3).spawn_count, 5);
        assert_eq!(emitter.advance_emission(&mut state, 1.0, 2).spawn_count, 2);
    }
}
