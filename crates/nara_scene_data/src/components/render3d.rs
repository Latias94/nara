use std::f32::consts::{FRAC_PI_3, FRAC_PI_4, PI};

use bevy_ecs::component::Component;
use nara_asset::AssetProductRef;
use nara_core::{Color, EntityUuid, Vec3};
use nara_reflect::{ComponentCodecError, Schema};

use super::physics3d::MeshColliderMode;
use crate::spatial::{InheritedVisibility, Transform3d};

/// A camera targeting the primary window. Add `Projection3dSource` to change its lens.
#[derive(Component, Schema, Debug, Clone, Copy, PartialEq)]
#[require(Transform3d)]
#[schema(
    crate = "nara_reflect",
    id = "nara.Camera3dSource",
    version = 1,
    default,
    alias = "Camera 3D"
)]
pub struct Camera3dSource {
    pub enabled: bool,
    pub order: i32,
    pub clear_color: Option<Color>,
    pub aspect_ratio: Option<f32>,
    pub msaa_4x: bool,
}

impl Camera3dSource {
    pub fn validate(self) -> Result<(), ComponentCodecError> {
        if self
            .aspect_ratio
            .is_none_or(|aspect| aspect.is_finite() && aspect > 0.0)
        {
            Ok(())
        } else {
            Err(ComponentCodecError::invalid_field(
                "aspect_ratio",
                "a finite positive aspect ratio",
            ))
        }
    }
}

impl Default for Camera3dSource {
    fn default() -> Self {
        Self {
            enabled: true,
            order: 0,
            clear_color: None,
            aspect_ratio: None,
            msaa_4x: false,
        }
    }
}

/// A reverse-Z lens with distances in world units and perspective FOV in radians.
#[derive(Component, Schema, Debug, Clone, Copy, PartialEq)]
#[schema(
    crate = "nara_reflect",
    id = "nara.Projection3dSource",
    version = 1,
    default,
    alias = "Projection 3D"
)]
pub struct Projection3dSource {
    /// A vertical span selects orthographic projection. Otherwise the lens is perspective.
    pub orthographic_height: Option<f32>,
    #[schema(range(min_exclusive = 0.0))]
    pub fov_y: f32,
    #[schema(range(min_inclusive = 0.0))]
    pub near: f32,
    /// Infinite in perspective and 1,000 units in orthographic projection when omitted.
    pub far: Option<f32>,
}

impl Default for Projection3dSource {
    fn default() -> Self {
        Self {
            orthographic_height: None,
            fov_y: FRAC_PI_3,
            near: 0.1,
            far: None,
        }
    }
}

impl Projection3dSource {
    pub fn validate(self) -> Result<(), ComponentCodecError> {
        let near = self.near;
        let valid = if let Some(height) = self.orthographic_height {
            let far = self.far.unwrap_or(1_000.0);
            height.is_finite() && height > 0.0 && near >= 0.0 && far.is_finite() && far > near
        } else {
            near.is_finite()
                && near > 0.0
                && (0.0 < self.fov_y && self.fov_y < PI)
                && self.far.is_none_or(|far| far.is_finite() && far > near)
        };
        if valid {
            Ok(())
        } else {
            Err(ComponentCodecError::invalid_field(
                "near",
                "valid 3D lens and clip planes",
            ))
        }
    }
}

/// Light emitted along the entity's world-transformed local `-Z` axis.
#[derive(Component, Schema, Debug, Clone, Copy, PartialEq)]
#[require(Transform3d)]
#[schema(
    crate = "nara_reflect",
    id = "nara.DirectionalLight",
    version = 1,
    default,
    alias = "Directional Light"
)]
pub struct DirectionalLight {
    pub color: Color,
    #[schema(range(min_inclusive = 0.0))]
    pub intensity: f32,
    /// Enables the first eligible light's cascaded shadow map in each view.
    pub shadows_enabled: bool,
}

impl Default for DirectionalLight {
    fn default() -> Self {
        Self {
            color: Color::WHITE,
            intensity: 1.0,
            shadows_enabled: false,
        }
    }
}

/// Omnidirectional light at the entity's world position.
#[derive(Component, Schema, Debug, Clone, Copy, PartialEq)]
#[require(Transform3d)]
#[schema(
    crate = "nara_reflect",
    id = "nara.PointLight",
    version = 1,
    default,
    alias = "Point Light 3D"
)]
pub struct PointLight {
    pub color: Color,
    #[schema(range(min_inclusive = 0.0))]
    pub intensity: f32,
    #[schema(range(min_exclusive = 0.0))]
    pub range: f32,
    /// Enables six shadow faces in the local-light atlas.
    pub shadows_enabled: bool,
}

impl Default for PointLight {
    fn default() -> Self {
        Self {
            color: Color::WHITE,
            intensity: 1.0,
            range: 10.0,
            shadows_enabled: false,
        }
    }
}

/// A light cone emitted along the entity's world-transformed local `-Z` axis.
#[derive(Component, Schema, Debug, Clone, Copy, PartialEq)]
#[require(Transform3d)]
#[schema(
    crate = "nara_reflect",
    id = "nara.SpotLight",
    version = 1,
    default,
    alias = "Spot Light 3D"
)]
pub struct SpotLight {
    pub color: Color,
    #[schema(range(min_inclusive = 0.0))]
    pub intensity: f32,
    #[schema(range(min_exclusive = 0.0))]
    pub range: f32,
    /// Half-angle in radians at which the falloff starts.
    #[schema(range(min_inclusive = 0.0))]
    pub inner_angle: f32,
    /// Half-angle in radians at which the falloff reaches zero.
    #[schema(range(min_exclusive = 0.0))]
    pub outer_angle: f32,
    /// Enables a tile in the local-light atlas for outer half-angles below `π/2`.
    pub shadows_enabled: bool,
}

impl Default for SpotLight {
    fn default() -> Self {
        Self {
            color: Color::WHITE,
            intensity: 1.0,
            range: 10.0,
            inner_angle: FRAC_PI_4 * 0.75,
            outer_angle: FRAC_PI_4,
            shadows_enabled: false,
        }
    }
}

/// Uniform scene light independent of position and direction.
#[derive(Component, Schema, Debug, Clone, Copy, PartialEq)]
#[require(InheritedVisibility)]
#[schema(
    crate = "nara_reflect",
    id = "nara.AmbientLight",
    version = 1,
    default,
    alias = "Ambient Light 3D"
)]
pub struct AmbientLight {
    pub color: Color,
    #[schema(range(min_inclusive = 0.0))]
    pub intensity: f32,
}

impl Default for AmbientLight {
    fn default() -> Self {
        Self {
            color: Color::WHITE,
            intensity: 0.1,
        }
    }
}

/// Background on the same entity as an authored or code-first camera.
#[derive(Component, Schema, Debug, Clone, Copy, PartialEq)]
#[schema(
    crate = "nara_reflect",
    id = "nara.SkyboxSource",
    version = 1,
    default,
    alias = "Skybox"
)]
pub struct SkyboxSource {
    pub color: Color,
    pub image: Option<AssetProductRef>,
    /// Enables the procedural gradient when the image is absent.
    pub gradient: bool,
    pub zenith: Color,
    pub horizon: Color,
    pub ground: Color,
}

impl Default for SkyboxSource {
    fn default() -> Self {
        Self {
            color: Color::BLACK,
            image: None,
            gradient: false,
            zenith: Color::rgb(0.2, 0.4, 0.8),
            horizon: Color::rgb(0.6, 0.7, 0.9),
            ground: Color::rgb(0.15, 0.12, 0.1),
        }
    }
}

/// Equirectangular image product for a camera's environment lighting and background.
#[derive(Component, Schema, Debug, Clone, Copy, PartialEq, Eq)]
#[schema(
    crate = "nara_reflect",
    id = "nara.EnvironmentMapSource",
    version = 1,
    alias = "Environment Map"
)]
pub struct EnvironmentMapSource {
    pub image: AssetProductRef,
}

/// Fog parameters on a 3D camera. Distances and heights use scene units.
#[derive(Component, Schema, Debug, Clone, PartialEq)]
#[schema(
    crate = "nara_reflect",
    id = "nara.Fog3dSource",
    version = 1,
    default,
    alias = "Fog 3D"
)]
pub struct Fog3dSource {
    #[schema(choices("linear", "exponential", "exponential_squared"))]
    pub mode: String,
    pub color: Color,
    #[schema(range(min_inclusive = 0.0))]
    pub density: f32,
    #[schema(range(min_inclusive = 0.0))]
    pub start: f32,
    #[schema(range(min_exclusive = 0.0))]
    pub end: f32,
    pub base_height: f32,
    #[schema(range(min_inclusive = 0.0))]
    pub height_falloff: f32,
    pub sun_scattering: Color,
}

impl Default for Fog3dSource {
    fn default() -> Self {
        Self {
            mode: "exponential".into(),
            color: Color::rgb(0.5, 0.6, 0.7),
            density: 0.02,
            start: 0.0,
            end: 100.0,
            base_height: 0.0,
            height_falloff: 0.0,
            sun_scattering: Color::BLACK,
        }
    }
}

/// Local box projection of an equirectangular environment image.
#[derive(Component, Schema, Debug, Clone, Copy, PartialEq)]
#[require(Transform3d)]
#[schema(
    crate = "nara_reflect",
    id = "nara.ReflectionProbe3dSource",
    version = 1,
    alias = "Reflection Probe 3D"
)]
pub struct ReflectionProbe3dSource {
    pub image: AssetProductRef,
    #[schema(default = Vec3::ONE)]
    pub half_extents: Vec3,
    #[schema(default = 0.25, range = 0.0..=1.0)]
    pub edge_blend: f32,
    /// Higher values take precedence where probes overlap.
    #[schema(default = 0)]
    pub priority: i32,
}

/// An exact mesh product, including meshes imported as auxiliary products of a model.
#[derive(Component, Schema, Debug, Clone, Copy, PartialEq, Eq)]
#[require(Transform3d)]
#[schema(
    crate = "nara_reflect",
    id = "nara.Mesh3dSource",
    version = 1,
    alias = "Mesh 3D"
)]
pub struct Mesh3dSource {
    pub mesh: AssetProductRef,
}

/// An exact cooked material product for a `Mesh3dSource`.
#[derive(Component, Schema, Debug, Clone, Copy, PartialEq, Eq)]
#[schema(
    crate = "nara_reflect",
    id = "nara.StandardMaterialSource",
    version = 1,
    alias = "Standard Material"
)]
pub struct StandardMaterialSource {
    pub material: AssetProductRef,
}

/// Instantiates a model and its linked products beneath this entity.
#[derive(Component, Schema, Debug, Clone, PartialEq, Eq)]
#[require(Transform3d)]
#[schema(
    crate = "nara_reflect",
    id = "nara.ModelScene3dSource",
    version = 1,
    alias = "Model Scene 3D"
)]
pub struct ModelScene3dSource {
    pub model: AssetProductRef,
    pub material: Option<AssetProductRef>,
    #[schema(default)]
    pub enable_cameras: bool,
    #[schema(default)]
    pub enable_shadows: bool,
    /// Model node UUID in the source model's scope.
    pub animation_root: Option<String>,
    /// Selects primitive bounds or triangles, or attaches one rest-pose compound from the
    /// logical meshes' cooked convex hulls. The convex hulls require `geometry.vhacd` in Cook.
    #[schema(default = "none".to_owned(), choices("none", "bounds", "trimesh", "convex_hull_set"))]
    pub collider: String,
}

impl ModelScene3dSource {
    /// Primitive modes use renderer-spawned geometry. Physics hydrates cooked compounds directly.
    pub fn collider_mode(&self) -> Result<Option<MeshColliderMode>, ComponentCodecError> {
        match self.collider.as_str() {
            "none" | "convex_hull_set" => Ok(None),
            "bounds" => Ok(Some(MeshColliderMode::Bounds)),
            "trimesh" => Ok(Some(MeshColliderMode::TriMesh)),
            _ => Err(ComponentCodecError::invalid_field(
                "collider",
                "none, bounds, trimesh, or convex_hull_set",
            )),
        }
    }

    #[must_use]
    pub fn uses_convex_hull_set(&self) -> bool {
        self.collider == "convex_hull_set"
    }

    pub fn animation_root(&self) -> Result<Option<EntityUuid>, ComponentCodecError> {
        self.animation_root
            .as_deref()
            .map(str::parse)
            .transpose()
            .map_err(|_| ComponentCodecError::invalid_field("animation_root", "a model node UUID"))
    }
}
