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

/// Enables the per-object velocity attachment for a [`Camera3d`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Component)]
pub struct MotionVectors3d {
    pub enabled: bool,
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
        let scale = if settings.scale.is_finite() {
            settings.scale
        } else {
            0.0
        };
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
pub struct ViewJitters3d(Arc<Mutex<ViewHistory<ViewJitter3d>>>);

impl ViewJitters3d {
    /// Returns the sample for `view`, including the transition to zero when jitter is disabled.
    #[must_use]
    pub fn get(&self, view: RenderViewId) -> Option<ViewJitter3d> {
        let history = self.lock();
        history
            .pending
            .get(&view)
            .or_else(|| history.submitted.get(&view))
            .map(|entry| entry.data)
    }

    pub(crate) fn lock(&self) -> std::sync::MutexGuard<'_, ViewHistory<ViewJitter3d>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn needs_sample(&self, view: RenderViewId, enabled: bool) -> bool {
        let history = self.lock();
        !history.pending.contains_key(&view)
            && (enabled
                || history
                    .submitted
                    .get(&view)
                    .is_some_and(|entry| entry.data.current_pixels != Vec2::ZERO))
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
                .copied()
                .unwrap_or_default()
        };
        jitter.previous_ndc = previous.current_ndc;
        jitter.previous_pixels = previous.current_pixels;
        history.stage(frame, view, temporal.frame_index, jitter);
    }
}

struct ViewSample<T> {
    target: RenderTarget,
    camera: Entity,
    stamp: RenderPresentationStamp,
    index: u32,
    data: T,
}

/// CPU history advances at submission, alongside the core camera history. The queue preserves
/// that order even while more than one submission owns upload buffers or transient textures.
pub(crate) struct ViewHistory<T> {
    submitted: HashMap<RenderViewId, ViewSample<T>>,
    pending: HashMap<RenderViewId, ViewSample<T>>,
}

impl<T> Default for ViewHistory<T> {
    fn default() -> Self {
        Self {
            submitted: HashMap::new(),
            pending: HashMap::new(),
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
            && previous.target == frame.target().logical_id()
            && previous.stamp.source_generation == frame.source_generation()
            && previous.index.saturating_add(1) == temporal.frame_index)
            .then_some(&previous.data)
    }

    pub(crate) fn stage(
        &mut self,
        frame: &RenderFramePacket,
        view: &ExtractedView,
        index: u32,
        data: T,
    ) {
        self.pending.insert(
            view.id,
            ViewSample {
                target: frame.target().logical_id(),
                camera: view.camera_entity,
                stamp: frame.presentation_stamp(),
                index,
                data,
            },
        );
    }

    pub(crate) fn finish(&mut self, frame: &RenderFramePacket, submitted: bool) {
        let stamp = frame.presentation_stamp();
        let target = frame.target().logical_id();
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
            if submitted {
                if let Some(sample) = pending {
                    self.submitted.insert(view.id, sample);
                } else if self
                    .submitted
                    .get(&view.id)
                    .is_some_and(|sample| sample.target == target)
                {
                    self.submitted.remove(&view.id);
                }
            }
        }
    }

    pub(crate) fn retain_views(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        complete: bool,
    ) {
        self.submitted.retain(|id, sample| {
            world.get::<Camera3d>(sample.camera).is_some()
                && (!complete
                    || frames.iter().any(|frame| {
                        frame.target().logical_id() == sample.target
                            && frame.views().iter().any(|view| view.id == *id)
                    }))
        });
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
    }

    pub(crate) fn abort(&mut self) {
        self.pending.clear();
    }
}
