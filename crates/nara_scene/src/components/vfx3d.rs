use bevy_ecs::component::Component;
use nara_asset::AssetProductRef;
use nara_core::{Color, Vec2, Vec3};
use nara_reflect::Schema;

use crate::spatial::Transform3d;

#[derive(Component, Schema, Debug, Clone, Copy, PartialEq)]
#[require(Transform3d)]
#[schema(
    crate = "nara_reflect",
    id = "nara.Billboard3dSource",
    version = 1,
    default,
    alias = "Billboard 3D"
)]
pub struct Billboard3dSource {
    pub y_axis: bool,
    pub size: Vec2,
    pub color: Color,
    pub texture: Option<AssetProductRef>,
    pub soft_depth: f32,
}

impl Default for Billboard3dSource {
    fn default() -> Self {
        Self {
            y_axis: false,
            size: Vec2::ONE,
            color: Color::WHITE,
            texture: None,
            soft_depth: 0.0,
        }
    }
}

#[derive(Component, Schema, Debug, Clone, Copy, PartialEq)]
#[require(Transform3d)]
#[schema(
    crate = "nara_reflect",
    id = "nara.Decal3dSource",
    version = 1,
    default,
    alias = "Decal 3D"
)]
pub struct Decal3dSource {
    pub half_extents: Vec3,
    pub color: Color,
    pub ellipse: bool,
    #[schema(range = 0.0..=1.0)]
    pub feather: f32,
    pub order: i32,
}

impl Default for Decal3dSource {
    fn default() -> Self {
        Self {
            half_extents: Vec3::new(0.5, 0.5, 0.1),
            color: Color::WHITE,
            ellipse: true,
            feather: 0.2,
            order: 0,
        }
    }
}

#[derive(Component, Schema, Debug, Clone, Copy, PartialEq)]
#[require(Transform3d)]
#[schema(
    crate = "nara_reflect",
    id = "nara.ParticleEmitter3dSource",
    version = 1,
    default,
    alias = "Particle Emitter 3D"
)]
pub struct ParticleEmitter3dSource {
    pub rate: f32,
    pub lifetime: f32,
    pub velocity: Vec3,
    pub velocity_spread: Vec3,
    pub gravity: Vec3,
    pub drag: f32,
    pub start_size: f32,
    pub end_size: f32,
    pub start_color: Color,
    pub end_color: Color,
    pub texture: Option<AssetProductRef>,
    pub soft_depth: f32,
    pub max_particles: u32,
    pub seed: u64,
    /// A mesh takes precedence over the optional velocity stretch of camera-facing particles.
    pub mesh: Option<AssetProductRef>,
    pub stretch_seconds: Option<f32>,
}

impl Default for ParticleEmitter3dSource {
    fn default() -> Self {
        Self {
            rate: 12.0,
            lifetime: 1.0,
            velocity: Vec3::Y,
            velocity_spread: Vec3::splat(0.5),
            gravity: Vec3::ZERO,
            drag: 0.0,
            start_size: 0.2,
            end_size: 0.2,
            start_color: Color::WHITE,
            end_color: Color::rgba(1.0, 1.0, 1.0, 0.0),
            texture: None,
            soft_depth: 0.0,
            max_particles: 256,
            seed: 0,
            mesh: None,
            stretch_seconds: None,
        }
    }
}

#[derive(Component, Schema, Debug, Clone, Copy, PartialEq)]
#[require(Transform3d)]
#[schema(
    crate = "nara_reflect",
    id = "nara.Trail3dSource",
    version = 1,
    default,
    alias = "Trail 3D"
)]
pub struct Trail3dSource {
    pub emitting: bool,
    pub lifetime: f32,
    pub min_distance: f32,
    pub start_width: f32,
    pub end_width: f32,
    pub start_color: Color,
    pub end_color: Color,
    pub texture: Option<AssetProductRef>,
    pub soft_depth: f32,
    pub max_points: u32,
}

impl Default for Trail3dSource {
    fn default() -> Self {
        Self {
            emitting: true,
            lifetime: 0.5,
            min_distance: 0.05,
            start_width: 0.25,
            end_width: 0.0,
            start_color: Color::WHITE,
            end_color: Color::rgba(1.0, 1.0, 1.0, 0.0),
            texture: None,
            soft_depth: 0.0,
            max_points: 64,
        }
    }
}
