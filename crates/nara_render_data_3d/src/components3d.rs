use nara_asset::{
    AssetSlot,
    model::{Material3dAsset, MeshAsset},
};
use nara_core::{Color, Vec4};
use nara_ecs::Component;
use nara_reflect::{ComponentCodecError, Schema, SchemaValue};
use nara_scene::spatial::Transform;

/// Four application-defined values available to this mesh instance's material vertex hook.
#[derive(Debug, Default, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.MaterialInstanceData3d",
    version = 1,
    group = "Rendering",
    transparent,
    default,
    authoring_initial
)]
pub struct MaterialInstanceData3d(pub Vec4);

/// Excludes an entity from shadow-map rendering.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Component, Schema)]
#[schema(
    id = "nara.NotShadowCaster",
    version = 1,
    group = "Lighting",
    authoring_initial
)]
pub struct NotShadowCaster;

/// Excludes an entity from receiving shadows.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Component, Schema)]
#[schema(
    id = "nara.NotShadowReceiver",
    version = 1,
    group = "Lighting",
    authoring_initial
)]
pub struct NotShadowReceiver;

/// Declares whether a shadow caster is eligible for cached static directional shadow cascade pages.
///
/// Rigid opaque meshes without skinning, morphs, or animated custom materials can already qualify
/// automatically; custom-material or masked meshes can opt into [`Self::Static`] when their shadow
/// depth stays invariant across frames.
#[derive(Debug, Default, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.ShadowMobility3d",
    version = 1,
    group = "Lighting",
    default,
    authoring_initial
)]
pub enum ShadowMobility3d {
    /// Always rasterize in the dynamic overlay pass (`LoadOp::Load`).
    #[default]
    #[schema(discriminant = 0)]
    Dynamic,
    /// Eligible for cached static cascade pages when no dynamic deformation or transform edit occurs.
    #[schema(discriminant = 1)]
    Static,
    /// Fixed root with bounded wind displacement in world units. Cached indirect shadows
    /// use a neutral wind pose. The material's shadow_coverage must be independent of
    /// time_seconds and wind. Include the displacement in the mesh's culling margin.
    #[schema(discriminant = 2)]
    AnchoredDisplacement { max_displacement: f32 },
}

impl ShadowMobility3d {
    #[must_use]
    pub const fn anchored_displacement(max_displacement: f32) -> Self {
        Self::AnchoredDisplacement { max_displacement }.sanitized()
    }

    #[must_use]
    pub const fn sanitized(self) -> Self {
        match self {
            Self::AnchoredDisplacement { max_displacement }
                if !max_displacement.is_finite() || max_displacement <= 0.0 =>
            {
                Self::AnchoredDisplacement {
                    max_displacement: 0.0,
                }
            }
            other => other,
        }
    }
}

/// Suppresses decal projection onto the visible opaque or alpha-masked fragments of a mesh.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Component, Schema)]
#[schema(
    id = "nara.NotDecalReceiver",
    version = 1,
    group = "Rendering",
    authoring_initial
)]
pub struct NotDecalReceiver;

/// Includes a visible mesh in ray and pointer picking using its bind-pose geometry.
/// Submitted views use their recorded geometry. Direct world rays use the authored mesh and
/// propagated transform. A picked instance reports its [`crate::MultiMesh3d`] host entity.
#[derive(Component, Schema, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[schema(
    id = "nara.Pickable3d",
    version = 1,
    group = "Rendering",
    default,
    authoring_initial
)]
pub enum Pickable3d {
    /// Intersects the local AABB. Rays starting inside report the exit surface.
    #[default]
    #[schema(discriminant = 0)]
    Bounds,
    /// Intersects indexed triangles from both sides. Geometric normals oppose the ray.
    #[schema(discriminant = 1)]
    Triangles,
}

/// Includes a mesh or model subtree in the 3D selection mask.
#[derive(Debug, Clone, Copy, Default, PartialEq, Component, Schema)]
#[schema(
    id = "nara.Outline3d",
    version = 1,
    group = "Rendering",
    default,
    authoring_initial
)]
pub struct Outline3d {
    pub occluded: bool,
    /// Overrides the selection outline color for this mesh or model subtree.
    #[schema(default)]
    pub color: Option<Color>,
}

impl Outline3d {
    /// Premultiplied RGBA mask published by the 3D renderer. Alpha stores coverage × opacity.
    pub const MASK_LABEL: &'static str = "3d.outline_mask";
    pub const VISIBLE: Self = Self {
        occluded: false,
        color: None,
    };
    pub const OCCLUDED: Self = Self {
        occluded: true,
        color: None,
    };

    #[must_use]
    pub const fn with_color(mut self, color: Color) -> Self {
        self.color = Some(color);
        self
    }
}

/// Renders a Fresnel-weighted X-Ray silhouette strictly where this mesh or model subtree is
/// occluded behind foreground geometry (Reverse-Z `CompareFunction::Less`, read-only depth).
///
/// Unoccluded fragments retain normal PBR shading. Works on both static and skinned meshes.
#[derive(Debug, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.OccludedSilhouette3d",
    version = 1,
    group = "Rendering",
    default,
    authoring_initial,
    validate = Self::validate_schema
)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(default)
)]
pub struct OccludedSilhouette3d {
    pub enabled: bool,
    /// Linear RGBA tint of the occluded silhouette. Alpha scales overall visibility.
    pub color: Color,
    /// Fresnel exponent controlling rim sharpness (`0.5..=16.0`).
    pub rim_power: f32,
    /// Interior fill weight relative to the bright Fresnel rim (`0.0..=1.0`).
    pub fill_opacity: f32,
}

impl Default for OccludedSilhouette3d {
    fn default() -> Self {
        Self::ally()
    }
}

impl OccludedSilhouette3d {
    render_setters!(
        with_enabled(enabled: bool),
        with_color(color: Color),
        with_rim_power(rim_power: f32),
        with_fill_opacity(fill_opacity: f32),
    );

    /// Creates an enabled occluded silhouette with the given linear RGBA tint.
    #[must_use]
    pub const fn new(color: Color) -> Self {
        Self {
            enabled: true,
            color,
            rim_power: 2.4,
            fill_opacity: 0.28,
        }
    }

    /// Preset cyan X-Ray silhouette for allied units.
    #[must_use]
    pub const fn ally() -> Self {
        Self::new(Color::rgba(0.18, 0.85, 0.96, 0.85))
    }

    /// Preset crimson X-Ray silhouette for hostile units.
    #[must_use]
    pub const fn enemy() -> Self {
        Self::new(Color::rgba(0.95, 0.22, 0.20, 0.88))
    }

    /// Preset amber X-Ray silhouette for neutral or objective units.
    #[must_use]
    pub const fn neutral() -> Self {
        Self::new(Color::rgba(0.96, 0.72, 0.18, 0.85))
    }

    /// Returns whether this silhouette will emit visible fragments.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.enabled
            && self.validate_schema().is_ok()
            && self.color.a > 0.0
            && (self.color.r > 0.0 || self.color.g > 0.0 || self.color.b > 0.0)
    }

    pub fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        for (name, value) in [
            ("color.r", self.color.r),
            ("color.g", self.color.g),
            ("color.b", self.color.b),
            ("color.a", self.color.a),
        ] {
            if !(0.0..=1.0).contains(&value) {
                return Err(ComponentCodecError::invalid_field(
                    name,
                    "a finite color component in 0.0..=1.0",
                ));
            }
        }
        if !(0.5..=16.0).contains(&self.rim_power) {
            return Err(ComponentCodecError::invalid_field(
                "rim_power",
                "a finite exponent in 0.5..=16.0",
            ));
        }
        if !(0.0..=1.0).contains(&self.fill_opacity) {
            return Err(ComponentCodecError::invalid_field(
                "fill_opacity",
                "a finite fill opacity in 0.0..=1.0",
            ));
        }
        Ok(())
    }
}

/// Linear sky and ground colors for a camera, with world `+Y` up.
#[derive(Debug, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.ProceduralSky",
    version = 1,
    group = "Lighting",
    default,
    authoring_initial
)]
pub struct ProceduralSky {
    pub zenith: Color,
    pub horizon: Color,
    pub ground: Color,
}

impl Default for ProceduralSky {
    fn default() -> Self {
        // The schema-only profile has no scene source components.
        Self {
            zenith: Color::rgb(0.2, 0.4, 0.8),
            horizon: Color::rgb(0.6, 0.7, 0.9),
            ground: Color::rgb(0.15, 0.12, 0.1),
        }
    }
}

impl ProceduralSky {
    #[must_use]
    pub const fn black() -> Self {
        Self {
            zenith: Color::BLACK,
            horizon: Color::BLACK,
            ground: Color::BLACK,
        }
    }
}

/// Screen-space occlusion for the 3D camera on this entity.
#[derive(Component, Clone, Copy, Debug, PartialEq, Schema)]
#[schema(
    id = "nara.GtaoSettings",
    version = 1,
    group = "Lighting",
    default,
    authoring_initial
)]
pub struct GtaoSettings {
    /// Evaluate ambient visibility and screen-space bounce on a half-size grid.
    #[schema(default)]
    pub half_resolution: bool,
    pub enabled: bool,
    pub radius: f32,
    pub intensity: f32,
}

impl Default for GtaoSettings {
    fn default() -> Self {
        Self {
            half_resolution: false,
            enabled: true,
            radius: 1.0,
            intensity: 1.0,
        }
    }
}

impl GtaoSettings {
    #[must_use]
    pub fn for_quality_tier(tier: nara_render_data::RenderQualityTier) -> Self {
        Self::default().with_quality_tier(tier)
    }

    /// Sets only the `half_resolution` flag, retaining the authored effect parameters.
    #[must_use]
    pub const fn with_quality_tier(mut self, tier: nara_render_data::RenderQualityTier) -> Self {
        self.half_resolution = tier.gtao_half_resolution();
        self
    }
    render_setters!(
        with_half_resolution(half_resolution: bool),
        with_enabled(enabled: bool),
        with_radius(radius: f32),
        with_intensity(intensity: f32),
    );

    #[must_use]
    pub const fn is_active(self) -> bool {
        self.enabled
            && self.radius.is_finite()
            && self.radius > 0.0
            && self.intensity.is_finite()
            && self.intensity > 0.0
    }
}

/// Per-camera adjustments for the skybox and image-based lighting.
#[derive(Debug, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.EnvironmentSettings3d",
    version = 1,
    group = "Lighting",
    default,
    authoring_initial
)]
pub struct EnvironmentSettings3d {
    pub intensity: f32,
    pub rotation_y: f32,
}

impl Default for EnvironmentSettings3d {
    fn default() -> Self {
        Self {
            intensity: 1.0,
            rotation_y: 0.0,
        }
    }
}

/// One distance band in a [`LodGroup3d`].
#[derive(Debug, Clone, PartialEq, SchemaValue)]
pub struct LodLevel3d {
    /// A finite nonnegative cutoff. `None` leaves the band unbounded.
    pub max_distance: Option<f32>,
    pub mesh: AssetSlot<MeshAsset>,
    /// `None` uses the entity's authored material.
    pub material: Option<AssetSlot<Material3dAsset>>,
}

/// Determines one caster mesh for all shadow views in a submission.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, SchemaValue)]
pub enum ShadowLodPolicy {
    #[default]
    #[schema(discriminant = 0)]
    HighestDetail,
    #[schema(discriminant = 1)]
    Coarsest,
    /// Uses the selection of the first active primary-window view, falling back to another view.
    #[schema(discriminant = 2)]
    PrimaryView,
    /// Uses an index in the authored level list. A missing level uses the authored draw.
    #[schema(discriminant = 3)]
    FixedLevel { index: u8 },
}

/// Selects a mesh and optional material independently for each 3D view.
/// Add [`LodSettings3d`] to configure dithering and shadow caster selection.
#[derive(Debug, Default, Clone, PartialEq, Component, Schema)]
#[schema(
    id = "nara.LodGroup3d",
    version = 1,
    group = "Rendering",
    default,
    authoring_initial,
    validate = Self::validate_schema
)]
#[require(Transform)]
pub struct LodGroup3d {
    /// Uses the nearest applicable cutoff. Equal cutoffs prefer the first entry.
    pub levels: Vec<LodLevel3d>,
    /// Extra travel before crossing a distance boundary, including culling.
    pub hysteresis: f32,
}

impl LodGroup3d {
    fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        crate::validation::nonnegative_field("hysteresis", self.hysteresis)?;
        for (index, level) in self.levels.iter().enumerate() {
            if level
                .max_distance
                .is_some_and(|distance| !distance.is_finite() || distance < 0.0)
            {
                return Err(ComponentCodecError::invalid_field(
                    format!("levels[{index}].max_distance"),
                    "a finite nonnegative distance or None for an unbounded band",
                ));
            }
        }
        Ok(())
    }
}

/// Presentation settings for the [`LodGroup3d`] on the same entity.
#[derive(Debug, Default, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.LodSettings3d",
    version = 1,
    group = "Rendering",
    default,
    authoring_initial,
    validate = Self::validate_schema
)]
pub struct LodSettings3d {
    /// Uses a complementary screen-space dither over this many world units at a cutoff.
    /// Zero selects one draw without dithering.
    #[schema(default)]
    pub transition_width: f32,
    #[schema(default)]
    pub shadow_lod: ShadowLodPolicy,
}

impl LodSettings3d {
    fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        if !self.transition_width.is_finite() || self.transition_width < 0.0 {
            return Err(ComponentCodecError::invalid_field(
                "transition_width",
                "a finite nonnegative distance",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod lod_tests {
    use nara_reflect::{ComponentValue, validate_component_value};

    use super::*;

    #[test]
    fn authored_lod_rejects_negative_distances_and_uses_none_for_unbounded() {
        let group = |max_distance| LodGroup3d {
            levels: vec![LodLevel3d {
                max_distance,
                mesh: nara_asset::AssetProductRef::primary(
                    "d88675b4-cfe8-43fa-86e6-b37035ea5541".parse().unwrap(),
                )
                .into(),
                material: None,
            }],
            ..Default::default()
        };
        let schema = LodGroup3d::type_schema().unwrap();
        let invalid = group(Some(-1.0));
        let value = ComponentValue::map([("levels", invalid.levels.encode().unwrap())]);
        assert!(
            validate_component_value(&schema, &value)
                .unwrap_err()
                .to_string()
                .contains("max_distance")
        );
        assert!(group(Some(f32::INFINITY)).encode_component().is_err());
        for authored in [group(Some(0.0)), group(None)] {
            let encoded = authored.encode_component().unwrap();
            assert_eq!(
                LodGroup3d::decode_component((&encoded).into()).unwrap(),
                authored
            );
        }
    }

    #[test]
    fn procedural_sky_defaults_match_authored_skybox() {
        let sky = ProceduralSky::default();
        let source = nara_scene::components::SkyboxSource::default();
        assert_eq!(
            (sky.zenith, sky.horizon, sky.ground),
            (source.zenith, source.horizon, source.ground)
        );
    }

    #[test]
    fn shadow_policy_and_dither_width_round_trip_through_schema_and_postcard() {
        for shadow_lod in [
            ShadowLodPolicy::HighestDetail,
            ShadowLodPolicy::Coarsest,
            ShadowLodPolicy::PrimaryView,
            ShadowLodPolicy::FixedLevel { index: 7 },
        ] {
            let settings = LodSettings3d {
                shadow_lod,
                transition_width: 3.0,
            };
            let value = settings.encode_component().unwrap();
            assert_eq!(
                LodSettings3d::decode_component((&value).into()).unwrap(),
                settings
            );
            let bytes = settings.encode_postcard().unwrap();
            assert_eq!(LodSettings3d::decode_postcard(&bytes).unwrap(), settings);
        }
        for transition_width in [-1.0, f32::INFINITY, f32::NAN] {
            assert!(
                LodSettings3d {
                    transition_width,
                    ..Default::default()
                }
                .encode_component()
                .is_err()
            );
        }
    }
}
