use nara_asset::AssetProductRef;
use nara_core::{Color, Vec2, Vec3};
use nara_core::{EntityUuid, Vec4};
use nara_ecs::Component;
use nara_reflect::{ComponentCodecError, Schema, SchemaValue};

use crate::spatial::Transform;

#[derive(Component, Schema, Debug, Clone, Copy, PartialEq)]
#[require(Transform)]
#[schema(
    crate = "nara_reflect",
    id = "nara.Billboard3dSource",
    validate = Self::validate,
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

#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, SchemaValue)]
pub enum VfxBlendMode {
    /// Premultiplied alpha compositing.
    #[default]
    #[schema(discriminant = 0)]
    Alpha,
    /// Adds alpha-weighted RGB and composites alpha coverage.
    #[schema(discriminant = 1)]
    Additive,
}

#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Copy, Clone, Default, PartialEq, Eq, SchemaValue)]
pub enum DecalMode3d {
    #[default]
    #[schema(discriminant = 0)]
    Projected,
    #[schema(discriminant = 1)]
    ClusteredLitPbr,
}
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Copy, Clone, PartialEq, SchemaValue)]
pub struct DecalAngleFade3d {
    pub start_radians: f32,
    pub end_radians: f32,
}
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Copy, Clone, PartialEq, SchemaValue)]
pub struct DecalDistanceFade3d {
    pub start: f32,
    pub end: f32,
}
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Copy, Clone, PartialEq, SchemaValue)]
pub struct DecalFlipbook3d {
    pub columns: u32,
    pub rows: u32,
    pub first_frame: u32,
    pub frame_count: u32,
    pub frames_per_second: f32,
    pub looping: bool,
}
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Copy, Clone, PartialEq, Eq, SchemaValue)]
pub struct DecalAffectMask3d {
    pub albedo: bool,
    pub normal: bool,
    pub occlusion: bool,
    pub roughness: bool,
    pub metallic: bool,
    pub emissive: bool,
}
impl Default for DecalAffectMask3d {
    fn default() -> Self {
        Self {
            albedo: true,
            normal: true,
            occlusion: true,
            roughness: true,
            metallic: true,
            emissive: true,
        }
    }
}

#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Component, Schema, Debug, Clone, Copy, PartialEq)]
#[require(Transform)]
#[schema(
    crate = "nara_reflect",
    id = "nara.Decal3dSource",
    validate = Self::validate,
    version = 1,
    default,
    alias = "Decal 3D"
)]
#[cfg_attr(feature = "serde", serde(default))]
pub struct Decal3dSource {
    pub half_extents: Vec3,
    pub color: Color,
    pub ellipse: bool,
    #[schema(range = 0.0..=1.0)]
    pub feather: f32,
    pub order: i32,
    pub mode: DecalMode3d,
    /// Texture origin and size in normalized coordinates.
    pub uv_rect: Vec4,
    pub flipbook: Option<DecalFlipbook3d>,
    pub angle_fade: Option<DecalAngleFade3d>,
    pub distance_fade: Option<DecalDistanceFade3d>,
    pub albedo_texture: Option<AssetProductRef>,
    pub normal_texture: Option<AssetProductRef>,
    pub orm_texture: Option<AssetProductRef>,
    pub roughness: f32,
    pub metallic: f32,
    pub normal_strength: f32,
    pub emissive_strength: f32,
    pub affect_mask: DecalAffectMask3d,
}

impl Default for Decal3dSource {
    fn default() -> Self {
        Self {
            half_extents: Vec3::new(0.5, 0.5, 0.1),
            color: Color::WHITE,
            ellipse: true,
            feather: 0.2,
            order: 0,
            mode: DecalMode3d::Projected,
            uv_rect: Vec4::new(0., 0., 1., 1.),
            flipbook: None,
            angle_fade: None,
            distance_fade: None,
            albedo_texture: None,
            normal_texture: None,
            orm_texture: None,
            roughness: 0.5,
            metallic: 0.,
            normal_strength: 1.,
            emissive_strength: 0.,
            affect_mask: Default::default(),
        }
    }
}

#[derive(Component, Schema, Debug, Clone, Copy, PartialEq)]
#[require(Transform)]
#[schema(
    crate = "nara_reflect",
    id = "nara.ParticleEmitter3dSource",
    validate = Self::validate,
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
#[require(Transform)]
#[schema(
    crate = "nara_reflect",
    id = "nara.Trail3dSource",
    validate = Self::validate,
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

#[derive(Component, Schema, Debug, Clone, Copy, PartialEq)]
#[require(Transform)]
#[schema(id = "nara.BladeTrail3dSource", validate = Self::validate, version = 1, alias = "Blade Trail 3D")]
pub struct BladeTrail3dSource {
    pub root_socket: EntityUuid,
    pub tip_socket: EntityUuid,
    #[schema(default = 0.25)]
    pub lifetime: f32,
    #[schema(default = 0.01)]
    pub min_distance: f32,
    #[schema(default = 0.25)]
    pub max_angle_radians: f32,
    #[schema(default = 10.0)]
    pub teleport_distance: f32,
    #[schema(default = 64)]
    pub max_points: u32,
    #[schema(default=Color::WHITE)]
    pub color: Color,
    #[schema(default = true)]
    pub emitting: bool,
    #[schema(default)]
    pub soft_depth: f32,
    #[schema(default)]
    pub blend: VfxBlendMode,
    #[schema(default)]
    pub lit: bool,
    #[schema(default)]
    pub texture: Option<AssetProductRef>,
}
#[derive(Component, Schema, Debug, Clone, PartialEq)]
#[require(Transform)]
#[schema(id = "nara.VfxEffect3dSource", version = 1, alias = "VFX Effect 3D")]
pub struct VfxEffect3dSource {
    pub effect: AssetProductRef,
    #[schema(default = true)]
    pub playing: bool,
    #[schema(default)]
    pub seed_override: Option<u64>,
    #[schema(default)]
    pub parameter_overrides: std::collections::BTreeMap<String, nara_asset::VfxParameterValue3d>,
}

fn require(valid: bool, field: &str, expected: &'static str) -> Result<(), ComponentCodecError> {
    valid
        .then_some(())
        .ok_or_else(|| ComponentCodecError::invalid_field(field, expected))
}
fn nonnegative(x: f32) -> bool {
    x.is_finite() && x >= 0.0
}
fn finite_color(color: Color) -> bool {
    color.to_array().into_iter().all(f32::is_finite)
}
fn validate_trail(
    lifetime: f32,
    min_distance: f32,
    soft_depth: f32,
    max_points: u32,
) -> Result<(), ComponentCodecError> {
    require(
        lifetime.is_finite() && lifetime > 0.,
        "lifetime",
        "a positive lifetime",
    )?;
    require(
        nonnegative(min_distance) && nonnegative(soft_depth),
        "min_distance",
        "non-negative distance and soft depth",
    )?;
    require(max_points >= 2, "max_points", "at least two trail points")
}
impl Billboard3dSource {
    fn validate(&self) -> Result<(), ComponentCodecError> {
        require(
            self.size.is_finite() && self.size.min_element() > 0.,
            "size",
            "positive finite dimensions",
        )?;
        require(finite_color(self.color), "color", "finite color")?;
        require(
            nonnegative(self.soft_depth),
            "soft_depth",
            "finite non-negative depth",
        )
    }
}
impl Decal3dSource {
    fn validate(&self) -> Result<(), ComponentCodecError> {
        require(
            self.half_extents.is_finite() && self.half_extents.min_element() > 0.,
            "half_extents",
            "positive half extents",
        )?;
        require(finite_color(self.color), "color", "finite color")?;
        require(
            super::valid_uv_rect(self.uv_rect),
            "uv_rect",
            "a positive normalized UV rectangle",
        )?;
        require(
            [self.roughness, self.metallic, self.feather]
                .into_iter()
                .all(|x| (0.0..=1.0).contains(&x))
                && nonnegative(self.normal_strength)
                && nonnegative(self.emissive_strength),
            "roughness",
            "unit material factors and non-negative strengths",
        )?;
        if let Some(f) = self.flipbook {
            require(
                f.frame_count > 0
                    && f.columns.checked_mul(f.rows).is_some_and(|total| {
                        f.first_frame
                            .checked_add(f.frame_count)
                            .is_some_and(|end| end <= total)
                    })
                    && nonnegative(f.frames_per_second),
                "flipbook",
                "a valid frame range and playback rate",
            )?;
        }
        if let Some(f) = self.angle_fade {
            require(
                nonnegative(f.start_radians)
                    && (f.start_radians..=std::f32::consts::PI).contains(&f.end_radians),
                "angle_fade",
                "ordered angles within zero to pi",
            )?;
        }
        if let Some(f) = self.distance_fade {
            require(
                nonnegative(f.start) && f.end.is_finite() && f.end >= f.start,
                "distance_fade",
                "ordered non-negative distances",
            )?;
        }
        Ok(())
    }
}
impl ParticleEmitter3dSource {
    fn validate(&self) -> Result<(), ComponentCodecError> {
        require(
            self.lifetime.is_finite() && self.lifetime > 0.,
            "lifetime",
            "a positive lifetime",
        )?;
        require(
            self.max_particles > 0,
            "max_particles",
            "a positive particle capacity",
        )?;
        require(
            [
                self.rate,
                self.drag,
                self.start_size,
                self.end_size,
                self.soft_depth,
            ]
            .into_iter()
            .all(nonnegative)
                && self.stretch_seconds.is_none_or(nonnegative),
            "rate",
            "finite non-negative emission parameters",
        )?;
        require(
            self.velocity.is_finite()
                && self.velocity_spread.is_finite()
                && self.velocity_spread.min_element() >= 0.
                && self.gravity.is_finite(),
            "velocity",
            "finite motion and non-negative spread",
        )?;
        require(
            finite_color(self.start_color) && finite_color(self.end_color),
            "start_color",
            "finite colors",
        )
    }
}
impl Trail3dSource {
    fn validate(&self) -> Result<(), ComponentCodecError> {
        validate_trail(
            self.lifetime,
            self.min_distance,
            self.soft_depth,
            self.max_points,
        )?;
        require(
            nonnegative(self.start_width) && nonnegative(self.end_width),
            "start_width",
            "non-negative widths",
        )?;
        require(
            finite_color(self.start_color) && finite_color(self.end_color),
            "start_color",
            "finite colors",
        )
    }
}
impl BladeTrail3dSource {
    fn validate(&self) -> Result<(), ComponentCodecError> {
        validate_trail(
            self.lifetime,
            self.min_distance,
            self.soft_depth,
            self.max_points,
        )?;
        require(
            (0.0..=std::f32::consts::PI).contains(&self.max_angle_radians),
            "max_angle_radians",
            "an angle within zero to pi",
        )?;
        require(
            nonnegative(self.teleport_distance),
            "teleport_distance",
            "a non-negative distance",
        )?;
        require(finite_color(self.color), "color", "finite color")
    }
}
