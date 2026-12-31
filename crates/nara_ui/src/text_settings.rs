/// Strongest blocker reported by a surface's glyph atlas this frame.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum UiGlyphAtlasPressure {
    #[default]
    None,
    WorkQuota,
    AwaitingSubmit,
    PinnedByPeer,
    BudgetExhausted,
}

#[cfg(feature = "wgpu")]
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WorldTextDensity {
    /// Physical raster pixels per logical pixel, clamped to 1 through 4.
    Fixed(f32),
    /// Maximum projected density across visible views, rounded to half steps.
    /// Hysteresis extends each switching threshold by up to 0.25 pixels per logical pixel.
    Quantized { min: f32, max: f32, hysteresis: f32 },
}

#[cfg(feature = "wgpu")]
impl Default for WorldTextDensity {
    fn default() -> Self {
        Self::Fixed(1.0)
    }
}

#[cfg(feature = "wgpu")]
pub use gpu::*;

#[cfg(feature = "wgpu")]
mod gpu {
    use super::{UiGlyphAtlasPressure, WorldTextDensity};
    use crate::{Ui, UiId};
    pub use fret_render::ColorTransfer;
    use fret_wgpu::GlyphAtlasPressure;
    pub use fret_wgpu::{DistanceFieldMode, GammaParams, atlas::GlyphAtlasBudget};
    use std::num::NonZeroU32;

    impl From<GlyphAtlasPressure> for UiGlyphAtlasPressure {
        fn from(pressure: GlyphAtlasPressure) -> Self {
            match pressure {
                GlyphAtlasPressure::None => Self::None,
                GlyphAtlasPressure::WorkQuota => Self::WorkQuota,
                GlyphAtlasPressure::AwaitingSubmit => Self::AwaitingSubmit,
                GlyphAtlasPressure::PinnedByPeer => Self::PinnedByPeer,
                // Only the known transient states can request an automatic retry.
                _ => Self::BudgetExhausted,
            }
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    pub struct UiGlyphCoveragePolicy {
        /// Invalid or absent calibration uses the platform default.
        pub gamma: Option<GammaParams>,
        pub hdr_white_scale: f32,
        pub screen_display_transfer: ColorTransfer,
        pub world_display_transfer: ColorTransfer,
    }
    impl Default for UiGlyphCoveragePolicy {
        fn default() -> Self {
            Self {
                gamma: None,
                hdr_white_scale: 1.0,
                screen_display_transfer: ColorTransfer::Srgb,
                world_display_transfer: ColorTransfer::Linear,
            }
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    pub struct UiTextRenderSettings {
        pub distance_field: DistanceFieldMode,
        pub atlas_budget: GlyphAtlasBudget,
        pub max_new_glyphs_per_prepare: NonZeroU32,
        pub world_density: WorldTextDensity,
        pub coverage: UiGlyphCoveragePolicy,
    }
    impl Default for UiTextRenderSettings {
        fn default() -> Self {
            Self {
                distance_field: DistanceFieldMode::Sdf,
                atlas_budget: GlyphAtlasBudget::default(),
                max_new_glyphs_per_prepare: NonZeroU32::new(384).unwrap(),
                world_density: WorldTextDensity::default(),
                coverage: UiGlyphCoveragePolicy::default(),
            }
        }
    }

    impl UiTextRenderSettings {
        /// Returns finite settings with a nonempty range of supported density steps.
        #[must_use]
        pub fn sanitized(mut self) -> Self {
            let finite = |v: f32, fallback| if v.is_finite() { v } else { fallback };
            self.world_density = match self.world_density {
                WorldTextDensity::Fixed(scale) => {
                    WorldTextDensity::Fixed(finite(scale, 1.).clamp(1., 4.))
                }
                WorldTextDensity::Quantized {
                    min,
                    max,
                    hysteresis,
                } => {
                    let min = (finite(min, 1.).clamp(1., 4.) * 2.).ceil() * 0.5;
                    let max = (finite(max, 4.).clamp(min, 4.) * 2.).floor() * 0.5;
                    WorldTextDensity::Quantized {
                        min,
                        max,
                        hysteresis: finite(hysteresis, 0.).clamp(0., 0.25),
                    }
                }
            };
            let white = self.coverage.hdr_white_scale;
            if !white.is_finite() || white <= 0. {
                self.coverage.hdr_white_scale = 1.;
            }
            self.coverage.gamma = self.coverage.gamma.filter(|g| g.is_valid());
            self
        }
    }

    impl Ui {
        /// Last planned glyph cap. Compare with the requested text settings to detect clamping.
        pub fn effective_glyph_atlas_budget(&self, id: UiId) -> Option<GlyphAtlasBudget> {
            self.surfaces
                .borrow()
                .get(&id)
                .map(|s| s.effective_atlas_budget)
        }

        /// Sets the initial settings for subsequent mounts.
        pub fn set_default_text_render_settings(&mut self, settings: UiTextRenderSettings) {
            self.default_text_settings = settings.sanitized();
        }
        pub fn default_text_render_settings(&self) -> UiTextRenderSettings {
            self.default_text_settings
        }
        pub fn set_text_render_settings(
            &mut self,
            id: UiId,
            settings: UiTextRenderSettings,
        ) -> bool {
            self.surfaces
                .borrow_mut()
                .get_mut(&id)
                .is_some_and(|surface| {
                    surface.text_settings = settings.sanitized();
                    true
                })
        }
        pub fn text_render_settings(&self, id: UiId) -> Option<UiTextRenderSettings> {
            self.surfaces
                .borrow()
                .get(&id)
                .map(|surface| surface.text_settings)
        }
        /// Releases unused pages before the next visible preparation.
        pub fn request_glyph_atlas_reclaim(&mut self, id: UiId) -> bool {
            self.surfaces
                .borrow_mut()
                .get_mut(&id)
                .is_some_and(|surface| {
                    surface.reclaim_glyph_atlas = true;
                    true
                })
        }
        /// Snapshots eligible public text on the next draw, independently of the prepare quota.
        /// Fret does not report prewarm uploads in the normal preparation statistics.
        /// Each batch visits at most the requested number of glyphs. Placement is best effort
        /// under atlas pressure. Normal preparation retries deferred visible glyphs.
        pub fn queue_glyph_prewarm(&mut self, id: UiId, max_glyphs_per_frame: NonZeroU32) -> bool {
            self.surfaces
                .borrow_mut()
                .get_mut(&id)
                .is_some_and(|surface| {
                    surface.prewarm_batch = Some(max_glyphs_per_frame);
                    true
                })
        }
    }
}
