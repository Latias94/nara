use nara_core::Color;
use nara_ecs::Component;
use nara_reflect::{ComponentCodecError, Schema};

use nara_render_data::HdrSettings;
use nara_render_settings::{AdmissionPolicy, RenderScalePolicy, UpscalerPreference};

/// Camera reconstruction request. TaaSettings independently controls temporal quality.
#[derive(Clone, Copy, Debug, Default, Component, PartialEq, Schema)]
#[schema(
    id = "nara.TemporalUpscaler",
    version = 1,
    group = "Camera",
    default,
    authoring_initial,
    validate = Self::validate
)]
#[require(HdrSettings)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(default)
)]
pub struct TemporalUpscaler {
    pub scale: RenderScalePolicy,
    pub backend: UpscalerPreference,
    pub admission: AdmissionPolicy,
}

impl TemporalUpscaler {
    pub fn validate(&self) -> Result<(), ComponentCodecError> {
        self.scale.validate()
    }
}

#[test]
fn upscaler_schema_round_trips_camera_policy() {
    let settings = TemporalUpscaler {
        scale: RenderScalePolicy::Dynamic {
            min: 0.25,
            max: 0.75,
        },
        backend: UpscalerPreference::External(42),
        admission: AdmissionPolicy::Strict,
    };
    let value = settings.encode_component().unwrap();
    assert_eq!(
        TemporalUpscaler::decode_component((&value).into()).unwrap(),
        settings
    );
    let schema = TemporalUpscaler::type_schema().unwrap();
    assert!(schema.supports_postcard());
    schema.validate().unwrap();
    #[cfg(feature = "cooked")]
    assert_eq!(
        TemporalUpscaler::decode_postcard(&settings.encode_postcard().unwrap()).unwrap(),
        settings
    );
    #[cfg(all(feature = "serde", feature = "authoring"))]
    assert_eq!(
        ron::from_str::<TemporalUpscaler>(&ron::to_string(&settings).unwrap()).unwrap(),
        settings
    );
    let invalid = TemporalUpscaler {
        scale: RenderScalePolicy::Fixed(0.1),
        ..settings
    };
    assert!(invalid.validate().is_err());
}

/// Enables temporal antialiasing on a 3D camera with resolved depth and motion vectors.
///
/// Builders store values unchanged. The renderer clamps history weight to `0..=0.99`,
/// variance gamma to `0..=4` and sharpening to `0..=1`. Non-finite values become zero.
/// Zero history weight and zero sharpening together skip the pass.
#[derive(Clone, Copy, Debug, Component, PartialEq, Schema)]
#[schema(
    id = "nara.TaaSettings",
    version = 1,
    group = "Camera",
    default,
    authoring_initial
)]
#[require(HdrSettings, TemporalJitter3d = TemporalJitter3d::for_taa())]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(default)
)]
pub struct TaaSettings {
    pub enabled: bool,
    /// History weight before luminance and motion rejection, in `0..=0.99`.
    pub blend_factor: f32,
    /// Standard deviations retained by the YCoCg neighborhood clip, in `0..=4`.
    pub variance_gamma: f32,
    /// RCAS strength in `0..=1`. Zero disables sharpening.
    pub sharpen_strength: f32,
}

impl Default for TaaSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            blend_factor: 0.90,
            variance_gamma: 1.25,
            sharpen_strength: 0.25,
        }
    }
}

/// Enables depth-aware motion blur on a 3D camera.
///
/// Builders store values unchanged. The renderer clamps shutter scale to `0..=4`, blur
/// and velocity threshold to `0..=64` pixels, and samples to `2..=32`. Non-finite values
/// become zero. Zero shutter or a blur radius below half a pixel skips the pass.
#[derive(Clone, Copy, Debug, Component, PartialEq, Schema)]
#[schema(
    id = "nara.MotionBlurSettings",
    version = 1,
    group = "Camera",
    default,
    authoring_initial
)]
#[require(HdrSettings)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(default)
)]
pub struct MotionBlurSettings {
    pub enabled: bool,
    /// Shutter duration as a multiple of the time between rendered frames.
    pub shutter_scale: f32,
    /// Maximum tail length in physical pixels, capped at 64.
    pub max_blur_px: f32,
    /// Maximum samples along the motion vector, clamped to `2..=32`.
    pub sample_count: u32,
    /// Minimum shutter-scaled displacement in physical pixels.
    pub velocity_threshold: f32,
}

impl Default for MotionBlurSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            shutter_scale: 0.5,
            max_blur_px: 24.0,
            sample_count: 12,
            velocity_threshold: 0.5,
        }
    }
}

/// Enables signed thin-lens depth of field on a 3D camera, using one world unit as a meter.
///
/// Builders store values unchanged. The renderer clamps focal length to `1..=1000` mm,
/// focus distance to at least 1 mm beyond that length and at most `1e8` meters, f-stop
/// to `0.5..=128` and blur to `0..=48` pixels. Non-finite values use the lower bound.
/// A blur radius below half a pixel skips the pass.
#[derive(Clone, Copy, Debug, Component, PartialEq, Schema)]
#[schema(
    id = "nara.DepthOfFieldSettings",
    version = 1,
    group = "Camera",
    default,
    authoring_initial
)]
#[require(HdrSettings)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(default)
)]
pub struct DepthOfFieldSettings {
    pub enabled: bool,
    /// Distance to the focal plane along the camera axis, in meters.
    pub focus_distance: f32,
    pub aperture_f_stop: f32,
    /// Lens focal length in millimeters. Sensor width is 36 mm.
    pub focal_length_mm: f32,
    /// Maximum circle-of-confusion radius in physical pixels, capped at 48.
    pub max_blur_px: f32,
    /// Tilt-shift focal plane pitch angle in radians (`-1.2..=1.2`). Zero keeps a flat plane.
    #[schema(default)]
    pub tilt_angle_radians: f32,
    /// Normalized screen-vertical sharp band height (`0..=1`). Zero uses pure thin-lens depth.
    #[schema(default)]
    pub focus_band_height: f32,
    /// Normalized screen-vertical center (`0` top, `1` bottom) of the sharp band.
    #[schema(default = 0.5)]
    pub focus_band_center_y: f32,
    /// Independent multiplier on near-field blur radius (`0..=4`).
    #[schema(default = 1.0)]
    pub near_blur_scale: f32,
    /// Independent multiplier on far-field blur radius (`0..=4`).
    #[schema(default = 1.0)]
    pub far_blur_scale: f32,
}

impl Default for DepthOfFieldSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            focus_distance: 5.0,
            aperture_f_stop: 2.8,
            focal_length_mm: 50.0,
            max_blur_px: 16.0,
            tilt_angle_radians: 0.0,
            focus_band_height: 0.0,
            focus_band_center_y: 0.5,
            near_blur_scale: 1.0,
            far_blur_scale: 1.0,
        }
    }
}

/// Enables screen-space reflections on visible opaque and masked PBR surfaces.
///
/// Builders store values unchanged. [`Self::is_active`] requires enabled reflections and
/// finite positive intensity, distance and cutoff. The renderer caps these at 8, `1e5`
/// and 1 respectively. Steps clamp to `1..=128`. Thickness clamps to `0.0001` through
/// `max(0.0001, max_distance)` and non-finite thickness uses the lower bound.
#[derive(Clone, Copy, Debug, Component, PartialEq, Schema)]
#[schema(
    id = "nara.SsrSettings",
    version = 1,
    group = "Camera",
    default,
    authoring_initial
)]
#[require(HdrSettings)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(default)
)]
pub struct SsrSettings {
    pub enabled: bool,
    /// Ray steps before binary refinement, clamped to `1..=128`.
    pub max_steps: u32,
    /// Maximum view-axis separation accepted at a hit, in world units.
    pub thickness: f32,
    /// Ray length in world units.
    pub max_distance: f32,
    /// Surface roughness above which SSR contributes no light.
    pub roughness_cutoff: f32,
    /// Multiplier on reflected HDR radiance.
    pub intensity: f32,
}

impl SsrSettings {
    render_setters!(
        with_enabled(enabled: bool),
        with_max_steps(max_steps: u32),
        with_thickness(thickness: f32),
        with_max_distance(max_distance: f32),
        with_roughness_cutoff(roughness_cutoff: f32),
        with_intensity(intensity: f32),
    );

    /// Whether this camera can contribute a screen-space reflection.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.enabled
            && [self.intensity, self.max_distance, self.roughness_cutoff]
                .into_iter()
                .all(|value| value.is_finite() && value > 0.0)
    }
}

impl Default for SsrSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            max_steps: 64,
            thickness: 0.18,
            max_distance: 25.0,
            roughness_cutoff: 0.65,
            intensity: 1.0,
        }
    }
}

/// Adds Halton subpixel camera jitter when attached to a 3D camera.
///
/// When automatic temporal reconstruction (TAA or an upscaler) is enabled on the camera,
/// the temporal sampling phase count is determined automatically from the render/display
/// resolution ratio, overriding `sample_count` and `scale`.
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.TemporalJitter3d",
    version = 1,
    group = "Camera",
    default,
    authoring_initial
)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(default)
)]
pub struct TemporalJitter3d {
    pub enabled: bool,
    /// Number of samples in the cycle. Zero selects a single sample.
    ///
    /// Overridden by the automatic render/display resolution ratio phase count when
    /// temporal reconstruction (TAA or an upscaler) is enabled.
    pub sample_count: u32,
    /// Multiplier in pixels. Non-finite values are treated as zero.
    ///
    /// Overridden when automatic temporal reconstruction (TAA or an upscaler) is enabled.
    pub scale: f32,
    /// Enables this jitter only while the camera's TAA pass is active.
    pub taa_only: bool,
}

impl Default for TemporalJitter3d {
    fn default() -> Self {
        Self {
            enabled: true,
            sample_count: 8,
            scale: 1.0,
            taa_only: false,
        }
    }
}

/// Overrides velocity rendering for a 3D camera. Without this component the renderer
/// produces velocity on demand for registered temporal effects.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Component, Schema)]
#[schema(
    id = "nara.MotionVectors3d",
    version = 1,
    group = "Camera",
    default,
    authoring_initial
)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(default)
)]
pub struct MotionVectors3d {
    pub enabled: bool,
}

impl Default for MotionVectors3d {
    fn default() -> Self {
        Self { enabled: true }
    }
}

impl TemporalJitter3d {
    pub fn effective(self, taa: bool) -> Option<Self> {
        (self.enabled && (!self.taa_only || taa)).then_some(self)
    }

    pub fn for_camera(world: &nara_ecs::World, camera: nara_ecs::Entity) -> Option<Self> {
        let taa = world
            .get::<TaaSettings>(camera)
            .and_then(TaaSettings::temporal_request)
            == Some(true)
            && world
                .get::<MotionVectors3d>(camera)
                .is_none_or(|motion| motion.enabled);
        world.get::<Self>(camera)?.effective(taa)
    }

    fn for_taa() -> Self {
        Self {
            taa_only: true,
            ..Self::default()
        }
    }

    #[must_use]
    pub fn finite_scale(self) -> f32 {
        if self.scale.is_finite() {
            self.scale
        } else {
            0.0
        }
    }
}

/// Stylizes stable linear HDR color with a depth- and normal-aware brush filter.
///
/// Builders store values unchanged. Call [`Self::validate`] after chaining. Schema
/// decoding rejects invalid settings and the renderer skips invalid components.
#[derive(Clone, Copy, Debug, Component, PartialEq, Schema)]
#[schema(id = "nara.PainterlySettings3d", version = 1, group = "Camera", default, authoring_initial, validate = Self::validate)]
#[require(HdrSettings)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(default)
)]
pub struct PainterlySettings3d {
    pub enabled: bool,
    pub strength: f32,
    /// Radius in physical pixels before directional stretching.
    pub brush_radius: f32,
    pub anisotropy: f32,
    pub sharpness: f32,
    pub highlight_protection: f32,
    /// Linear HDR luminance at which highlight protection begins.
    pub highlight_threshold: f32,
    /// Positive view-axis distance in world units.
    pub distance_fade_start: f32,
    pub distance_fade_end: f32,
}

impl Default for PainterlySettings3d {
    fn default() -> Self {
        Self {
            enabled: true,
            strength: 0.72,
            brush_radius: 3.5,
            anisotropy: 0.75,
            sharpness: 8.0,
            highlight_protection: 0.85,
            highlight_threshold: 1.25,
            distance_fade_start: 24.0,
            distance_fade_end: 95.0,
        }
    }
}

impl PainterlySettings3d {
    render_setters!(
        with_enabled(enabled: bool),
        with_strength(strength: f32),
        with_brush_radius(brush_radius: f32),
        with_anisotropy(anisotropy: f32),
        with_sharpness(sharpness: f32),
        with_highlight_protection(highlight_protection: f32),
        with_highlight_threshold(highlight_threshold: f32),
    );

    /// Sets the start and end distances for attenuation in world units.
    /// Validation requires finite distances with `0 <= start < end`.
    #[must_use]
    pub const fn with_distance_fade(mut self, start: f32, end: f32) -> Self {
        self.distance_fade_start = start;
        self.distance_fade_end = end;
        self
    }

    pub fn validate(&self) -> Result<(), ComponentCodecError> {
        validate_ranges([
            ("strength", self.strength, 0.0..=1.0),
            ("brush_radius", self.brush_radius, 1.0..=8.0),
            ("anisotropy", self.anisotropy, 0.0..=1.0),
            ("sharpness", self.sharpness, 1.0..=16.0),
            ("highlight_protection", self.highlight_protection, 0.0..=1.0),
            (
                "highlight_threshold",
                self.highlight_threshold,
                f32::MIN_POSITIVE..=f32::MAX,
            ),
        ])?;
        validate_distance_fade(self.distance_fade_start, self.distance_fade_end)
    }
}

/// Composites ink along visible silhouettes and view-space normal creases.
///
/// Builders store values unchanged. Call [`Self::validate`] after chaining. Schema
/// decoding rejects invalid settings and the renderer skips invalid components.
#[derive(Clone, Copy, Debug, Component, PartialEq, Schema)]
#[schema(id = "nara.InkCreaseSettings3d", version = 1, group = "Camera", default, authoring_initial, validate = Self::validate)]
#[require(HdrSettings)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(default)
)]
pub struct InkCreaseSettings3d {
    pub enabled: bool,
    pub ink_color: Color,
    pub opacity: f32,
    /// Edge sampling width in physical pixels.
    pub thickness: f32,
    /// Relative difference between linearized depth samples.
    pub depth_threshold: f32,
    /// Difference from a unit normal dot product of one.
    pub normal_threshold: f32,
    pub depth_weight: f32,
    pub crease_weight: f32,
    pub distance_fade_start: f32,
    pub distance_fade_end: f32,
    /// Residual opacity multiplier at and beyond [`Self::distance_fade_end`] (`0.0..=1.0`).
    #[schema(default)]
    pub far_opacity_scale: f32,
    /// Stroke width multiplier at and beyond [`Self::distance_fade_end`] (`0.0..=1.0`).
    #[schema(default = 0.35)]
    pub far_width_scale: f32,
    /// Suppresses high-frequency bilateral depth/normal chatter on thin foliage (`0.0..=1.0`).
    #[schema(default = 0.55)]
    pub foliage_chatter_suppression: f32,
}

impl Default for InkCreaseSettings3d {
    fn default() -> Self {
        Self {
            enabled: true,
            ink_color: Color::rgb(0.08, 0.06, 0.05),
            opacity: 0.65,
            thickness: 1.0,
            depth_threshold: 0.015,
            normal_threshold: 0.38,
            depth_weight: 1.0,
            crease_weight: 0.7,
            distance_fade_start: 24.0,
            distance_fade_end: 95.0,
            far_opacity_scale: 0.0,
            far_width_scale: 0.35,
            foliage_chatter_suppression: 0.55,
        }
    }
}

impl InkCreaseSettings3d {
    render_setters!(
        with_enabled(enabled: bool),
        with_ink_color(ink_color: Color),
        with_opacity(opacity: f32),
        with_thickness(thickness: f32),
        with_depth_threshold(depth_threshold: f32),
        with_normal_threshold(normal_threshold: f32),
        with_depth_weight(depth_weight: f32),
        with_crease_weight(crease_weight: f32),
        with_far_opacity_scale(far_opacity_scale: f32),
        with_far_width_scale(far_width_scale: f32),
        with_foliage_chatter_suppression(foliage_chatter_suppression: f32),
    );

    /// Sets the start and end distances for attenuation in world units.
    /// Validation requires finite distances with `0 <= start < end`.
    #[must_use]
    pub const fn with_distance_fade(mut self, start: f32, end: f32) -> Self {
        self.distance_fade_start = start;
        self.distance_fade_end = end;
        self
    }

    /// Configures distance-attenuated calligraphy stroke opacity and width taper.
    #[must_use]
    pub const fn with_calligraphy_fade(
        mut self,
        start: f32,
        end: f32,
        far_opacity_scale: f32,
        far_width_scale: f32,
    ) -> Self {
        self.distance_fade_start = start;
        self.distance_fade_end = end;
        self.far_opacity_scale = far_opacity_scale;
        self.far_width_scale = far_width_scale;
        self
    }

    pub fn validate(&self) -> Result<(), ComponentCodecError> {
        validate_ranges([
            ("opacity", self.opacity, 0.0..=1.0),
            ("thickness", self.thickness, 0.5..=3.0),
            (
                "depth_threshold",
                self.depth_threshold,
                f32::MIN_POSITIVE..=1.0,
            ),
            (
                "normal_threshold",
                self.normal_threshold,
                f32::MIN_POSITIVE..=2.0,
            ),
            ("depth_weight", self.depth_weight, 0.0..=1.0),
            ("crease_weight", self.crease_weight, 0.0..=1.0),
            ("ink_color.r", self.ink_color.r, 0.0..=1.0),
            ("ink_color.g", self.ink_color.g, 0.0..=1.0),
            ("ink_color.b", self.ink_color.b, 0.0..=1.0),
            ("ink_color.a", self.ink_color.a, 0.0..=1.0),
            ("far_opacity_scale", self.far_opacity_scale, 0.0..=1.0),
            ("far_width_scale", self.far_width_scale, 0.0..=1.0),
            (
                "foliage_chatter_suppression",
                self.foliage_chatter_suppression,
                0.0..=1.0,
            ),
        ])?;
        validate_distance_fade(self.distance_fade_start, self.distance_fade_end)
    }
}

fn validate_ranges<const N: usize>(
    fields: [(&'static str, f32, std::ops::RangeInclusive<f32>); N],
) -> Result<(), ComponentCodecError> {
    for (name, value, range) in fields {
        if !range.contains(&value) {
            return Err(ComponentCodecError::invalid_field(
                name,
                format!(
                    "expected a finite value in {}..={}",
                    range.start(),
                    range.end()
                ),
            ));
        }
    }
    Ok(())
}

fn validate_distance_fade(start: f32, end: f32) -> Result<(), ComponentCodecError> {
    if start >= 0.0 && end.is_finite() && end > start {
        Ok(())
    } else {
        Err(ComponentCodecError::invalid_field(
            "distance_fade_end",
            "expected finite distances with 0 <= start < end",
        ))
    }
}

#[test]
fn zero_quality_defers_to_explicit_upscaling_only() {
    let mut taa = TaaSettings {
        enabled: true,
        blend_factor: 0.,
        sharpen_strength: 0.,
        ..Default::default()
    };
    assert_eq!(taa.temporal_request(), None);
    taa.blend_factor = 0.8;
    assert_eq!(taa.temporal_request(), Some(true));
    taa.enabled = false;
    assert_eq!(taa.temporal_request(), Some(false));
}
impl TaaSettings {
    /// Preserve an explicit veto while letting an idle quality override defer to the upscaler.
    pub fn temporal_request(&self) -> Option<bool> {
        (!self.enabled || self.blend_factor > 0. || self.sharpen_strength > 0.)
            .then_some(self.enabled)
    }

    render_setters!(
        with_enabled(enabled: bool),
        with_blend_factor(blend_factor: f32),
        with_variance_gamma(variance_gamma: f32),
        with_sharpen_strength(sharpen_strength: f32),
    );
}

impl DepthOfFieldSettings {
    render_setters!(
        with_enabled(enabled: bool),
        with_focus_distance(focus_distance: f32),
        with_aperture_f_stop(aperture_f_stop: f32),
        with_focal_length_mm(focal_length_mm: f32),
        with_max_blur_px(max_blur_px: f32),
        with_tilt_angle_radians(tilt_angle_radians: f32),
        with_focus_band_height(focus_band_height: f32),
        with_focus_band_center_y(focus_band_center_y: f32),
        with_near_blur_scale(near_blur_scale: f32),
        with_far_blur_scale(far_blur_scale: f32),
    );
}

impl MotionBlurSettings {
    render_setters!(
        with_enabled(enabled: bool),
        with_shutter_scale(shutter_scale: f32),
        with_max_blur_px(max_blur_px: f32),
        with_sample_count(sample_count: u32),
        with_velocity_threshold(velocity_threshold: f32),
    );
}
