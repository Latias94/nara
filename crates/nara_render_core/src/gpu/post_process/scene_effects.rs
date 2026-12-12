use nara_ecs::Resource;

use crate::Color;

use super::BloomMode;

/// Optional world effects captured from the ECS world for each render destination.
///
/// Effects run before the HUD and editor overlay. With a `WorldCanvas`, they affect the world
/// raster inside the fitted area.
#[derive(Clone, Copy, Debug, Default, PartialEq, Resource)]
pub struct PostProcessSettings {
    pub bloom: Option<BloomSettings>,
    pub vignette: Option<VignetteSettings>,
    pub screen_fade: Option<ScreenFadeSettings>,
}

impl PostProcessSettings {
    #[must_use]
    pub const fn with_bloom(mut self, bloom: BloomSettings) -> Self {
        self.bloom = Some(bloom);
        self
    }

    #[must_use]
    pub const fn with_vignette(mut self, vignette: VignetteSettings) -> Self {
        self.vignette = Some(vignette);
        self
    }

    #[must_use]
    pub const fn with_screen_fade(mut self, screen_fade: ScreenFadeSettings) -> Self {
        self.screen_fade = Some(screen_fade);
        self
    }

    /// Returns whether the renderer needs a separate scene attachment for these effects.
    #[must_use]
    pub fn is_active(self) -> bool {
        self.has_bloom()
            || self
                .vignette
                .is_some_and(|vignette| unit(vignette.intensity) > 0.0)
            || self.screen_fade.is_some_and(|fade| fade.opacity() > 0.0)
    }

    #[must_use]
    pub fn has_bloom(self) -> bool {
        self.bloom
            .is_some_and(|bloom| nonnegative(bloom.intensity) > 0.0)
    }
}

/// Blurs the bright parts of the world and adds the light back within the scene's coverage.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BloomSettings {
    /// The blur filter. Defaults to multiscale HDR bloom.
    pub mode: BloomMode,
    /// Extraction threshold on the largest premultiplied linear RGB channel.
    pub threshold: f32,
    /// Nonnegative multiplier for the extracted light. Zero disables bloom.
    pub intensity: f32,
    /// Blur radius in world raster pixels. Downsampling still applies at zero radius.
    pub radius: f32,
}

impl Default for BloomSettings {
    fn default() -> Self {
        Self {
            mode: BloomMode::MipChain,
            threshold: 1.0,
            intensity: 0.15,
            radius: 4.0,
        }
    }
}

/// Darkens the edges of the world while preserving its alpha.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VignetteSettings {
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
            intensity: 0.25,
            smoothness: 0.5,
            roundness: 0.0,
        }
    }
}

/// Blends a solid display-linear color over the world after compositing and tone mapping.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScreenFadeSettings {
    /// Straight linear RGBA in the range zero to one.
    pub color: Color,
    /// Opacity multiplier from zero to one. The effective opacity also includes `color.a`.
    pub alpha: f32,
}

impl Default for ScreenFadeSettings {
    fn default() -> Self {
        Self {
            color: Color::BLACK,
            alpha: 0.0,
        }
    }
}

impl ScreenFadeSettings {
    pub(super) fn opacity(self) -> f32 {
        unit(self.alpha) * unit(self.color.a)
    }
}

pub(super) fn unit(value: f32) -> f32 {
    nonnegative(value).min(1.0)
}

pub(super) fn nonnegative(value: f32) -> f32 {
    finite_or(value, 0.0).max(0.0)
}

pub(super) fn finite_or(value: f32, fallback: f32) -> f32 {
    if value.is_finite() { value } else { fallback }
}
