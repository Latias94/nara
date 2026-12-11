//! Opt-in temporal sampling and screen-space motion for 3D views.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use nara_core::{Mat4, Vec2};
use nara_ecs::{
    Entity, World,
    prelude::{Component, Resource},
};
use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderPresentationStamp, RenderTarget, RenderViewId,
    ViewportRect,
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
            .pending
            .get(&view)
            .or_else(|| {
                history
                    .submitted
                    .get(&view)
                    .filter(|entry| !entry.data.disabled)
            })
            .map(|entry| entry.data.jitter)
    }

    pub(crate) fn lock(&self) -> std::sync::MutexGuard<'_, ViewHistory<JitterSample>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn needs_sample(&self, view: RenderViewId, enabled: bool) -> bool {
        let history = self.lock();
        !history.pending.contains_key(&view)
            && (enabled
                || history.submitted.get(&view).is_some_and(|entry| {
                    entry.data.jitter.current_pixels != Vec2::ZERO
                        || entry.data.jitter.previous_pixels != Vec2::ZERO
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
        let previous = if temporal.history_reset {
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

struct ViewSample<T> {
    target: RenderTarget,
    camera: Entity,
    stamp: RenderPresentationStamp,
    sequence: u64,
    data: T,
}

/// CPU history advances at submission, alongside the core camera history. The queue preserves
/// that order even while more than one submission owns upload buffers or transient textures.
pub(crate) struct ViewHistory<T> {
    submitted: HashMap<RenderViewId, ViewSample<T>>,
    pending: HashMap<RenderViewId, ViewSample<T>>,
    retired: Vec<RenderViewId>,
    recycled: HashMap<RenderViewId, T>,
}

impl<T> Default for ViewHistory<T> {
    fn default() -> Self {
        Self {
            submitted: HashMap::new(),
            pending: HashMap::new(),
            retired: Vec::new(),
            recycled: HashMap::new(),
        }
    }
}

impl<T> ViewHistory<T> {
    pub(crate) fn previous(
        &self,
        frame: &RenderFramePacket,
        view: &ExtractedView,
        temporal: ViewTemporalContext,
    ) -> Option<&T> {
        let previous = self.submitted.get(&view.id)?;
        (!temporal.history_reset
            && previous.camera == view.camera_entity
            && previous.target == temporal.target
            && previous.stamp.source_generation == frame.source_generation()
            && previous.sequence.checked_add(1) == Some(temporal.submission_sequence))
        .then_some(&previous.data)
    }

    pub(crate) fn stage(
        &mut self,
        frame: &RenderFramePacket,
        view: &ExtractedView,
        temporal: ViewTemporalContext,
        data: T,
    ) {
        self.pending.insert(
            view.id,
            ViewSample {
                target: temporal.target,
                camera: view.camera_entity,
                stamp: frame.presentation_stamp(),
                sequence: temporal.submission_sequence,
                data,
            },
        );
    }

    pub(crate) fn finish(&mut self, frame: &RenderFramePacket, submitted: bool) {
        let stamp = frame.presentation_stamp();
        let target = frame.temporal_target();
        if submitted {
            self.submitted.retain(|id, sample| {
                sample.target != target || frame.views().iter().any(|view| view.id == *id)
            });
        }
        for view in frame.views() {
            let pending = self
                .pending
                .remove(&view.id)
                .filter(|sample| sample.stamp == stamp && sample.target == target);
            if let Some(sample) = pending {
                if submitted {
                    if let Some(retired) = self.submitted.insert(view.id, sample) {
                        self.recycled.insert(view.id, retired.data);
                    }
                } else if self.submitted.contains_key(&view.id) {
                    self.recycled.insert(view.id, sample.data);
                }
            } else if submitted
                && self
                    .submitted
                    .get(&view.id)
                    .is_some_and(|sample| sample.target == target)
            {
                self.submitted.remove(&view.id);
            }
        }
        self.recycled
            .retain(|id, _| self.submitted.contains_key(id));
    }

    pub(crate) fn take_recycled(&mut self, view: RenderViewId) -> Option<T> {
        self.recycled.remove(&view)
    }

    pub(crate) fn stage_retirements(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        complete: bool,
    ) {
        self.retired.clear();
        self.retired
            .extend(self.submitted.iter().filter_map(|(&id, sample)| {
                let missing = world.get::<Camera3d>(sample.camera).is_none()
                    || (complete
                        && !frames.iter().any(|frame| {
                            frame.temporal_target() == sample.target
                                && frame.views().iter().any(|view| view.id == id)
                        }));
                missing.then_some(id)
            }));
    }

    pub(crate) fn finish_retirements(&mut self, submitted: bool) {
        if submitted {
            for view in &self.retired {
                self.submitted.remove(view);
                self.recycled.remove(view);
            }
        }
        self.retired.clear();
    }

    pub(crate) fn retire_windows(&mut self) {
        self.submitted
            .retain(|_, sample| sample.target.window_id(None).is_none());
        self.pending
            .retain(|_, sample| sample.target.window_id(None).is_none());
        self.recycled
            .retain(|id, _| self.submitted.contains_key(id));
    }

    pub(crate) fn retire_target(
        &mut self,
        target: RenderTarget,
        stamp: Option<RenderPresentationStamp>,
    ) {
        let keep = |_: &RenderViewId, sample: &mut ViewSample<T>| {
            sample.target != target || stamp.is_some_and(|stamp| sample.stamp != stamp)
        };
        self.submitted.retain(keep);
        self.pending.retain(keep);
        self.recycled
            .retain(|id, _| self.submitted.contains_key(id));
    }

    pub(crate) fn abort(&mut self) {
        self.finish_retirements(false);
        for (id, sample) in self.pending.drain() {
            if self.submitted.contains_key(&id) {
                self.recycled.insert(id, sample.data);
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/motion.rs"]
mod tests;
