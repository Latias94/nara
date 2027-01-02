//! GPU-free camera components shared by scene authoring and fullscreen rendering.

use nara_asset_formats::{
    AssetSlot,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFlags, ImageFormat},
};

mod degradation;
mod dynamic_resolution;
mod metrics;
mod volumes;
pub use volumes::*;
mod shadow;
mod temporal;
mod upscaling;
pub use degradation::{
    EffectDegradationConfig, EffectDegradationController, EffectDegradationStep,
    ResolvedEffectLadder,
};
pub use dynamic_resolution::{
    DynamicResolutionConfig, DynamicResolutionController, FramePacingConfig,
    HostDynamicResolutionPolicy, ResolutionTimingSource,
};
pub use metrics::{OffscreenDurationSummary, WgpuNativeWorkStats};
pub use shadow::{ShadowBias3d, ShadowConfig3d};
pub use temporal::{ViewTemporalCamera, ViewTemporalCuts};
pub use upscaling::{
    AdmissionPolicy, CameraOriginExempt, RenderScalePolicy, TemporalCameraRequest,
    UpscalerPreference, UpscalerRequest,
};
mod profile;
pub use profile::*;
mod quality;
mod renderer;
mod residency;
mod scissor;
pub use renderer::*;
pub use residency::{GpuAllocation, GpuAllocationId, ResidencyCache, SubmissionSequence};
pub use scissor::projected_scissor;
pub mod scene_effects;
pub use quality::{ParseRenderQualityError, RenderQualityTier};

use nara_core::{Color, Vec2, Vec3};
use nara_ecs::Component;
use nara_reflect::{Schema, SchemaValue};

/// Selects the scene-to-display mapping, independent of bloom.
///
/// Automatic mapping uses AgX for 3D views and linear output for 2D views.
/// Attach [`Self::linear`] to a camera to preserve its linear radiance.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Component, Schema)]
#[schema(
    id = "nara.HdrSettings",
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
pub struct HdrSettings {
    pub tone_mapping: ToneMapping,
}

impl HdrSettings {
    #[must_use]
    pub const fn linear() -> Self {
        Self {
            tone_mapping: ToneMapping::None,
        }
    }

    #[must_use]
    pub const fn agx() -> Self {
        Self {
            tone_mapping: ToneMapping::AgX,
        }
    }

    #[must_use]
    pub const fn aces() -> Self {
        Self {
            tone_mapping: ToneMapping::Aces,
        }
    }

    #[must_use]
    pub const fn pbr_neutral() -> Self {
        Self {
            tone_mapping: ToneMapping::PbrNeutral,
        }
    }
}

/// Maps straight, scene-linear RGB to display-linear RGB before restoring alpha coverage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, SchemaValue)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[repr(u32)]
pub enum ToneMapping {
    /// Preserves the scene's linear values up to the output range.
    #[schema(discriminant = 0)]
    None = 0,
    /// ACES fitted reference rendering and output transforms.
    #[schema(discriminant = 1)]
    Aces = 1,
    /// AgX base look with an analytical contrast fit.
    #[schema(discriminant = 2)]
    AgX = 2,
    /// Uses the view dimension to choose a mapping.
    #[default]
    #[schema(discriminant = 3)]
    Auto = 3,
    /// Khronos PBR Neutral tone mapper preserving base-color hue and saturation.
    #[schema(discriminant = 4)]
    PbrNeutral = 4,
}

/// Selects the scratch attachments and blur filter for an enabled [`BloomSettings`] effect.
#[derive(Hash, Clone, Copy, Debug, Default, PartialEq, Eq, SchemaValue)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum BloomMode {
    /// The stock 2D separable blur at half resolution.
    #[schema(discriminant = 0)]
    Classic,
    /// A multiscale blur using the mip levels of one half-resolution texture.
    #[default]
    #[schema(discriminant = 1)]
    MipChain,
}

/// Contrast-adaptive sharpening before tone mapping.
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.SharpenSettings",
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
pub struct SharpenSettings {
    pub enabled: bool,
    /// Sharpening strength in `0..=1`.
    /// Zero leaves the scene unchanged.
    pub sharpen_strength: f32,
}

impl Default for SharpenSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            sharpen_strength: 0.0,
        }
    }
}

impl SharpenSettings {
    #[must_use]
    pub const fn mild() -> Self {
        Self {
            enabled: true,
            sharpen_strength: 0.25,
        }
    }

    #[must_use]
    pub const fn strong() -> Self {
        Self {
            enabled: true,
            sharpen_strength: 0.75,
        }
    }
}

/// Blurs the bright parts of the world and adds the light back within the scene's coverage.
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.BloomSettings",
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
pub struct BloomSettings {
    pub enabled: bool,
    /// The blur filter. Defaults to multiscale HDR bloom.
    pub mode: BloomMode,
    /// Extraction threshold on the largest premultiplied linear RGB channel.
    pub threshold: f32,
    /// Half-width of the quadratic transition around the threshold. Zero uses a hard cutoff.
    pub soft_knee: f32,
    /// Nonnegative multiplier for the extracted light. Zero disables bloom.
    pub intensity: f32,
    /// Blur radius in world raster pixels. Downsampling still applies at zero radius.
    pub radius: f32,
}

impl Default for BloomSettings {
    fn default() -> Self {
        Self::hdr()
    }
}

impl BloomSettings {
    /// Multiscale bloom for highlights above scene-linear white.
    #[must_use]
    pub const fn hdr() -> Self {
        Self {
            enabled: true,
            mode: BloomMode::MipChain,
            threshold: 1.0,
            soft_knee: 0.3,
            intensity: 0.08,
            radius: 4.0,
        }
    }

    /// Bloom for bright sprites in the ordinary scene-linear `0..=1` range.
    #[must_use]
    pub const fn soft_2d() -> Self {
        Self {
            threshold: 0.65,
            soft_knee: 0.20,
            intensity: 0.45,
            radius: 8.0,
            ..Self::hdr()
        }
    }
}

/// Darkens the edges of the world while preserving its alpha.
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.VignetteSettings",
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
pub struct VignetteSettings {
    pub enabled: bool,
    /// Edge darkening from zero to one. Zero disables the vignette.
    pub intensity: f32,
    /// Width of the transition toward the center, from zero to one.
    pub smoothness: f32,
    /// Zero fits the raster; one makes the vignette circular in raster pixels.
    pub roundness: f32,
}

impl Default for VignetteSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            intensity: 0.25,
            smoothness: 0.5,
            roundness: 0.0,
        }
    }
}

/// Blends a solid display-linear color over the world after compositing and tone mapping.
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.ScreenFadeSettings",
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
pub struct ScreenFadeSettings {
    pub enabled: bool,
    /// Straight linear RGBA in the range zero to one.
    pub color: Color,
    /// Opacity multiplier from zero to one. The effective opacity also includes `color.a`.
    pub alpha: f32,
}

impl Default for ScreenFadeSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            color: Color::BLACK,
            alpha: 0.0,
        }
    }
}

/// Enables the renderer's stock FXAA pass after tone mapping.
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.FxaaSettings",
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
pub struct FxaaSettings {
    pub enabled: bool,
    pub edge_threshold: f32,
    pub edge_threshold_min: f32,
    pub max_span_px: f32,
}

impl Default for FxaaSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            edge_threshold: 0.125,
            edge_threshold_min: 0.0312,
            max_span_px: 8.0,
        }
    }
}

/// Transfer function of the LUT coordinates and texel values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, SchemaValue)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum LutDomain {
    /// Interpolates sRGB-encoded texels in sRGB, then decodes the result to linear light.
    #[default]
    #[schema(discriminant = 0)]
    Srgb,
    /// Interpolates linear texels in linear light.
    #[schema(discriminant = 1)]
    Linear,
}

/// 3D color lookup table with red varying fastest, then green, then blue.
#[derive(Clone, Debug, PartialEq, Eq, SchemaValue)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ColorGradingLut {
    size: u32,
    image: AssetSlot<ImageAsset>,
    pub domain: LutDomain,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("color grading LUT must contain an RGBA8 cube with side length at least two")]
pub struct ColorGradingLutError;

impl ColorGradingLut {
    pub const fn size(&self) -> u32 {
        self.size
    }

    pub fn image(&self) -> &AssetSlot<ImageAsset> {
        &self.image
    }

    /// Uses an image strip with width `size` and height `size * size`. Blue slices run top to bottom.
    pub fn try_from_image(
        size: u32,
        image: impl Into<AssetSlot<ImageAsset>>,
    ) -> Result<Self, ColorGradingLutError> {
        if size < 2 || size.checked_pow(2).is_none() {
            return Err(ColorGradingLutError);
        }
        let lut = Self {
            size,
            image: image.into(),
            domain: LutDomain::Srgb,
        };
        if lut
            .image
            .inline_asset()
            .is_some_and(|image| !lut.accepts(image))
        {
            return Err(ColorGradingLutError);
        }
        Ok(lut)
    }

    /// Packs cube texels as an inline image. Red varies fastest, followed by green and blue.
    pub fn try_new(size: u32, texels: impl AsRef<[[u8; 4]]>) -> Result<Self, ColorGradingLutError> {
        let texels = texels.as_ref();
        let height = size.checked_pow(2).ok_or(ColorGradingLutError)?;
        if size < 2 || (size as usize).checked_pow(3) != Some(texels.len()) {
            return Err(ColorGradingLutError);
        }
        let image = ImageAsset::new(
            ImageExtent::new(size, height),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            texels.iter().flatten().copied().collect(),
        )
        .map_err(|_| ColorGradingLutError)?;
        Self::try_from_image(size, image)
    }

    pub fn accepts(&self, image: &ImageAsset) -> bool {
        let extent = image.extent();
        self.size >= 2
            && extent.width == self.size
            && self.size.checked_pow(2) == Some(extent.height)
            && image.format() == ImageFormat::Rgba8
            && !image.flags().contains(ImageFlags::NORMAL_MAP)
            && image.try_resident_base_pixels().is_some()
    }
}

/// Optional display-linear grading after tone mapping. Neutral values leave the color unchanged.
#[derive(Clone, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.ColorGradingSettings",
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
pub struct ColorGradingSettings {
    pub enabled: bool,
    /// Exposure offset in stops.
    pub exposure: f32,
    pub contrast: f32,
    pub saturation: f32,
    /// Warmth in `-1..=1`, from cool to warm.
    pub temperature: f32,
    /// Tint in `-1..=1`, from green to magenta.
    pub tint: f32,
    /// Hue rotation in degrees (`-180..=180`).
    #[schema(default)]
    pub hue_shift: f32,
    /// Shadow lift RGB offset (additive, neutral `Vec3::ZERO`).
    #[schema(default)]
    pub lift: Vec3,
    /// Midtone gamma RGB power (neutral `Vec3::ONE`).
    #[schema(default = Vec3::ONE)]
    pub gamma: Vec3,
    /// Highlight gain RGB multiplier (neutral `Vec3::ONE`).
    #[schema(default = Vec3::ONE)]
    pub gain: Vec3,
    #[schema(default)]
    pub lut: Option<ColorGradingLut>,
    /// Second lookup table, prepared even at a blend of zero.
    #[schema(default)]
    pub secondary_lut: Option<ColorGradingLut>,
    /// Display-linear interpolation weight for the secondary LUT, clamped to `0..=1`.
    #[schema(default)]
    pub lut_blend: f32,
    /// Runtime blend from the graded input to the primary LUT using lut_blend.
    #[schema(skip)]
    #[cfg_attr(feature = "serde", serde(skip))]
    pub lut_identity_mix: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sharpening_presets_are_enabled_with_increasing_strength() {
        let mild = SharpenSettings::mild();
        let strong = SharpenSettings::strong();
        assert!(mild.enabled && strong.enabled);
        assert!(0.0 < mild.sharpen_strength);
        assert!(mild.sharpen_strength < strong.sharpen_strength);
        assert!(strong.sharpen_strength <= 1.0);
    }

    #[cfg(feature = "serde")]
    #[test]
    fn color_grading_preserves_the_product_lut_in_serde() {
        use nara_core::source::AssetProductRef;

        let product =
            AssetProductRef::primary("0193a100-1111-7000-8000-000000000001".parse().unwrap());
        let mut lut = ColorGradingLut::try_from_image(16, product).unwrap();
        lut.domain = LutDomain::Linear;
        let settings = ColorGradingSettings {
            lut: Some(lut),
            exposure: 0.5,
            ..Default::default()
        };
        let encoded = serde_json::to_string(&settings).unwrap();
        assert_eq!(
            serde_json::from_str::<ColorGradingSettings>(&encoded).unwrap(),
            settings
        );
    }
}

impl Default for ColorGradingSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            exposure: 0.0,
            contrast: 1.0,
            saturation: 1.0,
            temperature: 0.0,
            tint: 0.0,
            hue_shift: 0.0,
            lift: Vec3::ZERO,
            gamma: Vec3::ONE,
            gain: Vec3::ONE,
            lut: None,
            secondary_lut: None,
            lut_blend: 0.0,
            lut_identity_mix: false,
        }
    }
}

impl ColorGradingSettings {
    /// Whether this camera applies any non-neutral color grading or LUT lookup.
    #[must_use]
    pub fn is_active(&self) -> bool {
        use scene_effects::finite_or;
        let vec3_active = |v: Vec3, neutral: f32, min: f32, max: f32| {
            finite_or(v.x, neutral).clamp(min, max) != neutral
                || finite_or(v.y, neutral).clamp(min, max) != neutral
                || finite_or(v.z, neutral).clamp(min, max) != neutral
        };
        self.enabled
            && (self.lut.is_some()
                || self.secondary_lut.is_some()
                || finite_or(self.exposure, 0.0) != 0.0
                || finite_or(self.contrast, 1.0) != 1.0
                || finite_or(self.saturation, 1.0) != 1.0
                || finite_or(self.temperature, 0.0) != 0.0
                || finite_or(self.tint, 0.0) != 0.0
                || finite_or(self.hue_shift, 0.0).clamp(-180.0, 180.0) != 0.0
                || vec3_active(self.lift, 0.0, -1.0, 1.0)
                || vec3_active(self.gamma, 1.0, 0.05, 4.0)
                || vec3_active(self.gain, 1.0, 0.0, 4.0))
    }

    /// Creates neutral grading with a pair of LUTs and a blend weight.
    #[must_use]
    pub fn with_lut_blend(
        primary: ColorGradingLut,
        secondary: ColorGradingLut,
        blend: f32,
    ) -> Self {
        let mut settings = Self {
            lut: Some(primary),
            secondary_lut: Some(secondary),
            lut_blend: blend,
            ..Self::default()
        };
        settings.lut_blend = settings.lut_blend_weight();
        settings
    }

    /// Returns the weight used by the renderer, including for directly edited settings.
    #[must_use]
    pub fn lut_blend_weight(&self) -> f32 {
        if self.lut_blend.is_nan() {
            0.0
        } else {
            self.lut_blend.clamp(0.0, 1.0)
        }
    }

    /// Identity, primary and secondary mass after resolving the available LUTs.
    #[must_use]
    pub fn lut_weights(&self, primary: bool, secondary: bool) -> [f64; 3] {
        let blend = f64::from(self.lut_blend_weight());
        let single = if self.lut_identity_mix { blend } else { 1.0 };
        match (primary, secondary) {
            (true, true) => [0.0, 1.0 - blend, blend],
            (true, false) => [1.0 - single, single, 0.0],
            (false, true) => [1.0 - single, 0.0, single],
            (false, false) => [1.0, 0.0, 0.0],
        }
    }

    /// Returns the authored image products in primary, secondary order.
    pub fn lut_products(&self) -> [Option<nara_core::source::AssetProductRef>; 2] {
        [&self.lut, &self.secondary_lut].map(|lut| lut.as_ref()?.image().product_ref())
    }
}

/// Radial barrel or pincushion lens distortion applied during compositing.
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.LensDistortionSettings",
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
pub struct LensDistortionSettings {
    pub enabled: bool,
    /// Distortion strength in `-1..=1` (negative pincushion, positive barrel).
    pub intensity: f32,
    /// Normalized optical center in viewport UV coordinates (default `(0.5, 0.5)`).
    pub center: Vec2,
    /// Global UV zoom factor in `0.25..=4.0` (default `1.0`).
    pub scale: f32,
}

impl Default for LensDistortionSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            intensity: 0.0,
            center: Vec2::splat(0.5),
            scale: 1.0,
        }
    }
}

impl LensDistortionSettings {
    #[must_use]
    pub fn is_active(&self) -> bool {
        use scene_effects::finite_or;
        self.enabled
            && (finite_or(self.intensity, 0.0).clamp(-1.0, 1.0) != 0.0
                || finite_or(self.scale, 1.0).clamp(0.25, 4.0) != 1.0)
    }
}

/// Radial red/blue chromatic dispersion applied in linear HDR space.
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.ChromaticAberrationSettings",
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
pub struct ChromaticAberrationSettings {
    pub enabled: bool,
    /// Dispersion strength in `0..=1`. Zero disables chromatic aberration.
    pub intensity: f32,
    /// Normalized radial dead-zone radius in `0..=1` before dispersion begins.
    pub start_offset: f32,
}

impl Default for ChromaticAberrationSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            intensity: 0.0,
            start_offset: 0.0,
        }
    }
}

impl ChromaticAberrationSettings {
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.enabled && scene_effects::unit(self.intensity) > 0.0
    }
}

/// Photographic film grain applied after tone mapping and color grading.
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.FilmGrainSettings",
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
pub struct FilmGrainSettings {
    pub enabled: bool,
    /// Grain amplitude in `0..=1`. Zero disables film grain.
    pub intensity: f32,
    /// Luminance rolloff in `0..=1` (higher suppresses grain in bright highlights).
    pub response: f32,
    /// Grain texel size in `0.5..=4.0`.
    pub grain_size: f32,
    /// Whether the grain seed advances per frame (`true`) or stays deterministic (`false`).
    pub animated: bool,
}

impl Default for FilmGrainSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            intensity: 0.0,
            response: 0.8,
            grain_size: 1.0,
            animated: true,
        }
    }
}

impl FilmGrainSettings {
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.enabled && scene_effects::unit(self.intensity) > 0.0
    }
}

/// Default outline color and width on a 3D camera.
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.OutlineSettings3d",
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
pub struct OutlineSettings3d {
    pub enabled: bool,
    pub color: Color,
    /// Edge sampling width in raster pixels, from zero (disabled) to eight.
    pub width_px: f32,
}

impl Default for OutlineSettings3d {
    fn default() -> Self {
        Self {
            enabled: true,
            color: Color::ORANGE,
            width_px: 1.0,
        }
    }
}

impl OutlineSettings3d {
    /// Whether this camera requests the outline mask and composite.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.enabled && self.width_px.is_finite() && self.width_px > 0.0
    }
}
