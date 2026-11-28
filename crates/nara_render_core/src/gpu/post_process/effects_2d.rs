use nara_ecs::Resource;

use crate::Color;

/// Optional world effects captured from the ECS world for each render destination.
///
/// Effects run before the HUD and editor overlay. With a `WorldCanvas`, they affect the world
/// raster inside the fitted area.
#[derive(Clone, Copy, Debug, Default, PartialEq, Resource)]
pub struct PostProcess2d {
    pub bloom: Option<Bloom2d>,
    pub vignette: Option<Vignette2d>,
    pub screen_fade: Option<ScreenFade2d>,
}

impl PostProcess2d {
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
pub struct Bloom2d {
    /// Extraction threshold on the largest premultiplied linear RGB channel.
    pub threshold: f32,
    /// Nonnegative multiplier for the extracted light. Zero disables bloom.
    pub intensity: f32,
    /// Blur radius in world raster pixels. Downsampling still applies at zero radius.
    pub radius: f32,
}

/// Darkens the edges of the world while preserving its alpha.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Vignette2d {
    /// Edge darkening from zero to one. Zero disables the vignette.
    pub intensity: f32,
    /// Width of the transition toward the center, from zero to one.
    pub smoothness: f32,
}

/// Blends a solid display-linear color over the world after compositing and tone mapping.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScreenFade2d {
    /// Straight linear RGBA in the range zero to one.
    pub color: Color,
    /// Opacity multiplier from zero to one. The effective opacity also includes `color.a`.
    pub alpha: f32,
}

impl ScreenFade2d {
    pub(super) fn opacity(self) -> f32 {
        unit(self.alpha) * unit(self.color.a)
    }
}

pub(super) fn unit(value: f32) -> f32 {
    nonnegative(value).min(1.0)
}

pub(super) fn nonnegative(value: f32) -> f32 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    }
}
