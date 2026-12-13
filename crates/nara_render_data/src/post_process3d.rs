use nara_ecs::Component;
use nara_reflect::Schema;

use crate::HdrSettings;

/// Enables temporal antialiasing on a 3D camera with resolved depth and motion vectors.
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
}

impl Default for DepthOfFieldSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            focus_distance: 5.0,
            aperture_f_stop: 2.8,
            focal_length_mm: 50.0,
            max_blur_px: 16.0,
        }
    }
}

/// Enables screen-space reflections on visible opaque and masked PBR surfaces.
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
    /// Number of samples in the cycle. Sampling clamps this value to `1..=16`.
    pub sample_count: u32,
    /// Multiplier in pixels. Non-finite values are treated as zero.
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
