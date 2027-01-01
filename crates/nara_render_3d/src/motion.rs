//! Opt-in temporal sampling and screen-space motion for 3D views.

use std::sync::{Arc, Mutex};

use nara_core::Vec2;
use nara_ecs::prelude::Resource;
use nara_render_core::{ExtractedView, RenderFramePacket, RenderViewId, gpu::WgpuRenderError};

use crate::{TemporalJitter3d, ViewTemporalContext};

pub use nara_render_data_3d::view_geometry::{ViewJitter3d, halton_2_3};
/// Per-view jitter lookup shared with post-process passes. [`crate::Render3dCorePlugin`] installs
/// this resource. A custom render host can clone the handle from [`crate::Gpu3dPass::view_jitters`].
///
/// Look up the rasterized view during post-process recording to read the jitter for that submission.
/// Between submissions, the lookup exposes the last submitted samples. A temporal reset reports
/// the current sample as both current and previous.
#[derive(Clone, Default, Resource)]
pub struct ViewJitters3d(Arc<Mutex<crate::gpu::history::Producer<JitterSample>>>);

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

    pub(crate) fn lock(
        &self,
    ) -> std::sync::MutexGuard<'_, crate::gpu::history::Producer<JitterSample>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn stage_plan(
        &self,
        frame: &RenderFramePacket,
        view: &ExtractedView,
        temporal: ViewTemporalContext,
        plan: &nara_render_core::gpu::ResolvedViewPlan,
    ) -> Result<(), WgpuRenderError> {
        let jitter = planned_jitter(plan.sampling, temporal.reset_geometry);
        let mut history = self.lock();
        if let Some(handle) = plan.transaction {
            return history.stage_version(
                handle,
                JitterSample {
                    jitter,
                    disabled: false,
                },
            );
        }
        history.use_native(view.id);
        history.stage(
            frame,
            view,
            temporal,
            JitterSample {
                jitter,
                disabled: false,
            },
        );
        Ok(())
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
        history.use_native(view.id);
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

pub(crate) fn planned_jitter(
    sampling: nara_render_core::TemporalSampling,
    reset: bool,
) -> ViewJitter3d {
    let current = sampling.current;
    let previous = sampling.previous.filter(|_| !reset).unwrap_or(current);
    let ndc = |sample: nara_render_core::SamplingPoint| {
        sample.jitter_pixels * Vec2::new(2.0, -2.0)
            / sample.resolution.render_rect.extent().as_vec2()
    };
    ViewJitter3d {
        current_pixels: current.jitter_pixels,
        previous_pixels: previous.jitter_pixels,
        current_ndc: ndc(current),
        previous_ndc: ndc(previous),
        sample_index: current.phase_index,
    }
}

#[cfg(test)]
#[path = "../tests/unit/motion.rs"]
mod tests;
