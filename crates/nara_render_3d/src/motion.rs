//! Opt-in temporal sampling and screen-space motion for 3D views.

use std::sync::{Arc, Mutex};

use nara_core::{Mat4, Vec2};
use nara_ecs::{
    World,
    prelude::{Component, Resource},
};
use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderViewId, ViewportRect, gpu::ViewHistory,
};

use crate::{Camera3d, ViewTemporalContext};

/// Adds Halton subpixel camera jitter when attached to a [`Camera3d`].
#[derive(Clone, Copy, Debug, PartialEq, Component)]
pub struct TemporalJitter3d {
    pub enabled: bool,
    /// Number of samples in the cycle. Sampling clamps this value to `1..=16`.
    pub sample_count: u32,
    /// Multiplier in pixels. Non-finite values are treated as zero.
    pub scale: f32,
}

impl Default for TemporalJitter3d {
    fn default() -> Self {
        Self {
            enabled: true,
            sample_count: 8,
            scale: 1.0,
        }
    }
}

impl TemporalJitter3d {
    /// Returns the jitter used by the renderer, including the default requested by TAA.
    #[must_use]
    pub fn for_view(
        world: &World,
        frame: &RenderFramePacket,
        view: &ExtractedView,
    ) -> Option<Self> {
        world
            .get::<Camera3d>(view.camera_entity)
            .and(world.get::<Self>(view.camera_entity))
            .copied()
            .or_else(|| {
                (frame.post_process_mode() == nara_render_core::PostProcessMode::Inherit
                    && world
                        .get::<crate::TaaSettings>(view.camera_entity)
                        .is_some())
                .then(Self::default)
            })
            .filter(|jitter| jitter.enabled)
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

/// Enables the per-object velocity attachment for a [`Camera3d`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Component)]
pub struct MotionVectors3d {
    pub enabled: bool,
}

impl Default for MotionVectors3d {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// Zero-based Halton(2, 3) sample in `[-0.5, 0.5]` pixels, with +Y pointing down.
/// Each cycle starts at Halton index one and repeats after `sample_count.clamp(1, 16)` samples.
#[must_use]
pub fn halton_2_3(frame_index: u32, sample_count: u32) -> Vec2 {
    fn radical_inverse(mut index: u32, base: u32) -> f32 {
        let mut fraction = 1.0;
        let mut value = 0.0;
        while index != 0 {
            fraction /= base as f32;
            value += (index % base) as f32 * fraction;
            index /= base;
        }
        value
    }

    let index = frame_index % sample_count.clamp(1, 16) + 1;
    Vec2::new(radical_inverse(index, 2), radical_inverse(index, 3)) - 0.5
}

/// The jitter applied to a view's raster projection and its last submitted projection.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ViewJitter3d {
    pub current_ndc: Vec2,
    pub previous_ndc: Vec2,
    pub current_pixels: Vec2,
    pub previous_pixels: Vec2,
    /// Zero-based index within the current Halton cycle.
    pub sample_index: u32,
}

impl ViewJitter3d {
    pub(crate) fn sample(
        settings: Option<TemporalJitter3d>,
        frame_index: u32,
        viewport: ViewportRect,
    ) -> Self {
        let Some(settings) = settings.filter(|settings| settings.enabled) else {
            return Self::default();
        };
        let count = settings.sample_count.clamp(1, 16);
        let scale = settings.finite_scale();
        let current_pixels = halton_2_3(frame_index, count) * scale;
        let current_ndc = current_pixels
            * Vec2::new(
                2.0 / viewport.physical_width as f32,
                -2.0 / viewport.physical_height as f32,
            );
        Self {
            current_ndc,
            current_pixels,
            sample_index: frame_index % count,
            ..Self::default()
        }
    }

    pub(crate) fn raster_clip(self, unjittered: Mat4) -> Mat4 {
        if self.current_ndc == Vec2::ZERO {
            return unjittered;
        }
        Mat4::from_translation(self.current_ndc.extend(0.0)) * unjittered
    }

    pub(crate) fn raster_clip_inverse(self, unjittered_inverse: Mat4) -> Mat4 {
        if self.current_ndc == Vec2::ZERO {
            return unjittered_inverse;
        }
        unjittered_inverse * Mat4::from_translation((-self.current_ndc).extend(0.0))
    }
}

/// Per-view jitter lookup shared with post-process passes. [`crate::Render3dPlugin`] installs
/// this resource. A custom render host can clone the handle from [`crate::Gpu3dPass::view_jitters`].
///
/// Look up the rasterized view during post-process recording to read the jitter for that submission.
/// Between submissions, the lookup exposes the last submitted samples. A temporal reset reports
/// the current sample as both current and previous.
#[derive(Clone, Default, Resource)]
pub struct ViewJitters3d(Arc<Mutex<ViewHistory<JitterSample>>>);

#[derive(Clone, Copy)]
pub(crate) struct JitterSample {
    jitter: ViewJitter3d,
    disabled: bool,
}

impl ViewJitters3d {
    /// Returns the sample for `view`, including the transition to zero when jitter is disabled.
    #[must_use]
    pub fn get(&self, view: RenderViewId) -> Option<ViewJitter3d> {
        let history = self.lock();
        history
            .staged(view)
            .or_else(|| history.submitted(view).filter(|entry| !entry.disabled))
            .map(|entry| entry.jitter)
    }

    pub(crate) fn lock(&self) -> std::sync::MutexGuard<'_, ViewHistory<JitterSample>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn needs_sample(&self, view: RenderViewId, enabled: bool) -> bool {
        let history = self.lock();
        history.staged(view).is_none()
            && (enabled
                || history.submitted(view).is_some_and(|entry| {
                    entry.jitter.current_pixels != Vec2::ZERO
                        || entry.jitter.previous_pixels != Vec2::ZERO
                }))
    }

    pub(crate) fn record(
        &self,
        frame: &RenderFramePacket,
        view: &ExtractedView,
        temporal: ViewTemporalContext,
        settings: Option<TemporalJitter3d>,
    ) {
        let mut history = self.lock();
        let mut jitter = ViewJitter3d::sample(settings, temporal.frame_index, view.viewport);
        let previous = if temporal.reset_geometry {
            jitter
        } else {
            history
                .previous(frame, view, temporal)
                .map(|entry| entry.jitter)
                .unwrap_or_default()
        };
        jitter.previous_ndc = previous.current_ndc;
        jitter.previous_pixels = previous.current_pixels;
        let disabled = !settings.is_some_and(|settings| settings.enabled)
            && jitter.previous_pixels == Vec2::ZERO;
        history.stage(frame, view, temporal, JitterSample { jitter, disabled });
    }
}

#[cfg(test)]
#[path = "../tests/unit/motion.rs"]
mod tests;
