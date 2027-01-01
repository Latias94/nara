//! Temporal visibility, LOD validity and per-target publication.
use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct HistoryKey {
    pub(super) camera_origin_exempt: bool,
    pub(super) source: RenderFrameSourceGeneration,
    pub(super) camera: Entity,
    pub(super) viewport: ViewportRect,
    pub(super) extent: Extent2d,
    pub(super) multisampled: bool,
}

#[derive(Clone, Copy)]
pub(super) struct History {
    pub(super) key: HistoryKey,
    pub(super) clip: Mat4,
    pub(super) origin: Vec3,
    pub(super) basis: [f64; 3],
}

#[derive(Default)]
pub(super) struct TemporalHistory {
    pub(super) previous: Option<History>,
    pub(super) pending: Option<(RenderPresentationStamp, History)>,
}

impl TemporalHistory {
    pub(super) fn previous_clip(
        &self,
        origin: Vec3,
        key: HistoryKey,
        basis: [f64; 3],
    ) -> Option<Mat4> {
        self.previous
            .filter(|history| history.key == key)
            .map(|history| {
                let mut clip = history.clip;
                if origin != history.origin || basis != history.basis {
                    let mut delta = origin.as_dvec3() - history.origin.as_dvec3();
                    for axis in 0..3 {
                        delta[axis] += basis[axis] - history.basis[axis];
                    }
                    clip.w_axis = (clip.as_dmat4() * delta.extend(1.0)).as_vec4();
                }
                clip
            })
    }

    pub(super) fn publish(&mut self, stamp: RenderPresentationStamp) {
        self.previous = self
            .pending
            .take()
            .filter(|(recorded, _)| *recorded == stamp)
            .map(|(_, history)| history);
    }
}

#[derive(Default)]
pub(super) struct LodHistoryState {
    pub(super) published: Option<(HistoryKey, u64, u64)>,
    pub(super) pending: Option<(RenderPresentationStamp, HistoryKey, u64, u64)>,
}

impl LodHistoryState {
    pub(super) fn is_valid(
        &self,
        key: HistoryKey,
        layout_signature: u64,
        buffer_generation: u64,
    ) -> bool {
        self.published == Some((key, layout_signature, buffer_generation))
    }

    pub(super) fn publish(&mut self, stamp: RenderPresentationStamp) {
        self.published = self
            .pending
            .take()
            .filter(|(recorded, _, _, _)| *recorded == stamp)
            .map(|(_, key, layout, buffer_generation)| (key, layout, buffer_generation));
    }

    pub(super) fn discard(&mut self, stamp: RenderPresentationStamp) {
        if self
            .pending
            .is_some_and(|(pending, _, _, _)| pending == stamp)
        {
            self.pending = None;
        }
        // A submitted-but-unpresented pass may have already mutated the GPU buffer.
        self.published = None;
    }

    pub(super) fn invalidate_buffer(&mut self) {
        self.published = None;
    }

    pub(super) fn abort(&mut self) {
        self.pending = None;
    }

    pub(super) fn reset(&mut self) {
        self.published = None;
        self.pending = None;
    }
}

impl GpuDriven {
    pub(in crate::gpu) fn stage_retirements_retaining(
        &mut self,
        frames: &[&RenderFramePacket],
        complete: bool,
        mut retained_target: impl FnMut(RenderTarget) -> bool,
    ) {
        self.views.begin_retaining(
            ViewTarget::Output,
            frames,
            complete,
            |_| true,
            &mut retained_target,
        );
        self.shadow_views.begin_retaining(
            ViewTarget::Output,
            frames,
            complete,
            |_| true,
            retained_target,
        );
    }

    pub(in crate::gpu) fn finish_retirements(&mut self, submitted: bool) {
        self.views.finish_retirements(submitted);
        self.shadow_views.finish_retirements(submitted);
    }

    pub(in crate::gpu) fn discard(&mut self, frame: &RenderFramePacket) {
        self.views.finish_target(ViewTarget::Output, frame, false);
        self.shadow_views
            .finish_target(ViewTarget::Output, frame, false);
        let stamp = frame.presentation_stamp();
        for view in frame.views() {
            if let Some(entry) = self.views.get_mut(&(frame.target().logical_id(), view.id)) {
                if entry
                    .recorded
                    .is_some_and(|(recorded, _)| recorded == stamp)
                {
                    entry.recorded = None;
                }
                if entry
                    .history
                    .pending
                    .is_some_and(|(pending, _)| pending == stamp)
                {
                    entry.history.pending = None;
                }
                entry.lod_history.discard(stamp);
            }
        }
    }

    pub(in crate::gpu) fn retire_target(
        &mut self,
        target: RenderTarget,
        stamp: Option<RenderPresentationStamp>,
    ) -> bool {
        self.retire_targets(|candidate| candidate == target, stamp)
    }

    pub(in crate::gpu) fn retire_targets(
        &mut self,
        retired: impl Fn(RenderTarget) -> bool,
        stamp: Option<RenderPresentationStamp>,
    ) -> bool {
        let before = self.views.len();
        self.views.retain(|&(resident, _), view| {
            !retired(resident)
                || stamp.is_some_and(|stamp| {
                    view.published != Some(stamp)
                        || view.recorded.is_some_and(|(recorded, _)| recorded != stamp)
                })
        });
        self.shadow_views.retain(|&(resident, id), _| {
            !retired(resident) || self.views.contains_key(&(resident, id))
        });
        stamp.is_none() || self.views.len() != before
    }

    pub(in crate::gpu) fn clear_views(&mut self) {
        self.views.clear();
        self.shadow_views.clear();
    }

    pub(in crate::gpu) fn reset_history(&mut self, target: RenderTarget, id: RenderViewId) {
        if let Some(view) = self.views.get_mut(&(target, id)) {
            view.history = TemporalHistory::default();
            view.lod_history.reset();
        }
    }

    pub(in crate::gpu) fn begin_frame(&mut self) {
        for view in self.views.values_mut() {
            view.recorded = None;
            view.history.pending = None;
            view.lod_history.abort();
            if let Some(pyramid) = &mut view.pyramid {
                pyramid.prune_seeds();
            }
        }
    }

    pub(in crate::gpu) fn abort_frame(&mut self) {
        self.views.abort();
        self.shadow_views.abort();
        for view in self.views.values_mut() {
            view.recorded = None;
            view.history.pending = None;
            view.lod_history.abort();
        }
    }

    pub(super) fn empty_stats(&self) -> GpuDrivenStats {
        GpuDrivenStats {
            requested_mode: self.config.mode,
            active_mode: active_mode(self.config.mode, self.limits),
            eligible_indirect_draws: 0,
            cpu_fallback_draws: 0,
            hiz_pass1_active: false,
            hiz_pass2_active: false,
            pool_pages: 0,
            pool_bytes: 0,
        }
    }

    /// Records per-view eligible indirect and CPU fallback draw counts for the pending frame.
    pub(in crate::gpu) fn record_view_counts(
        &mut self,
        frame: &RenderFramePacket,
        counts: impl Fn(RenderViewId) -> Option<(usize, usize)>,
    ) {
        let mut stats = self.empty_stats();
        for view in frame.views() {
            if let Some((eligible, direct)) = counts(view.id) {
                stats.eligible_indirect_draws = eligible;
                stats.cpu_fallback_draws = direct;
                let entry = self.views.prepare(
                    (frame.target().logical_id(), view.id),
                    frame.presentation_stamp(),
                    |_| true,
                    CullView::default,
                );
                entry.recorded = Some((frame.presentation_stamp(), stats));
            }
        }
    }

    pub(in crate::gpu) fn publish(
        &mut self,
        frame: &RenderFramePacket,
        views: &[ExtractedView],
        pool: (usize, u64),
        submission: impl Fn(RenderViewId) -> crate::gpu::MaterialSubmissionStats,
    ) {
        let target = frame.target().logical_id();
        let empty = self.empty_stats();
        let stamp = frame.presentation_stamp();
        for view in views.iter().filter(|view| view.mapping_3d().is_some()) {
            // Empty 3D views still publish zero draw counters for the submitted frame.
            let entry = self
                .views
                .prepare((target, view.id), stamp, |_| true, CullView::default);
            let mut stats = entry
                .recorded
                .take()
                .filter(|(recorded, _)| *recorded == stamp)
                .map_or(empty, |(_, stats)| stats);
            (stats.pool_pages, stats.pool_bytes) = pool;
            entry.published = Some(stamp);
            entry.stats = Some(stats);
            entry.submission = submission(view.id);
            entry.history.publish(stamp);
            entry.lod_history.publish(stamp);
        }
        if self.views.finish_target(ViewTarget::Output, frame, true) {
            // Single-target renders commit a new view set without a complete extraction.
            self.views.retain(|&(resident, id), _| {
                resident != target || views.iter().any(|view| view.id == id)
            });
        }
        if self
            .shadow_views
            .finish_target(ViewTarget::Output, frame, true)
        {
            self.shadow_views.retain(|&(resident, id), _| {
                resident != target || views.iter().any(|view| view.id == id)
            });
        }
    }

    pub(in crate::gpu) fn stats(
        &self,
        target: RenderTarget,
        view: RenderViewId,
    ) -> Option<GpuDrivenStats> {
        self.views.get(&(target, view))?.stats
    }

    pub(in crate::gpu) fn submission_stats(
        &self,
        target: RenderTarget,
        view: RenderViewId,
    ) -> Option<crate::gpu::MaterialSubmissionStats> {
        let entry = self.views.get(&(target, view))?;
        entry.published.map(|_| entry.submission)
    }

    pub(in crate::gpu) fn published_stats(
        &self,
    ) -> impl Iterator<Item = ((RenderTarget, RenderViewId), GpuDrivenStats)> + '_ {
        self.views
            .iter()
            .filter_map(|(&key, view)| Some((key, view.stats?)))
    }
}
