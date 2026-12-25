use std::collections::HashMap;

use nara_ecs::Entity;

use crate::{
    ExtractedView, RenderFramePacket, RenderPresentationStamp, RenderTarget, RenderViewId,
};

use super::ViewTemporalContext;

struct ViewSample<T> {
    target: RenderTarget,
    camera: Entity,
    stamp: RenderPresentationStamp,
    sequence: u64,
    data: T,
}

/// CPU history advances at submission, alongside the core camera history. The queue preserves
/// that order even while more than one submission owns upload buffers or transient textures.
pub struct ViewHistory<T> {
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
    pub fn staged(&self, view: RenderViewId) -> Option<&T> {
        self.pending.get(&view).map(|sample| &sample.data)
    }

    pub fn submitted(&self, view: RenderViewId) -> Option<&T> {
        self.submitted.get(&view).map(|sample| &sample.data)
    }

    pub fn previous(
        &self,
        frame: &RenderFramePacket,
        view: &ExtractedView,
        temporal: ViewTemporalContext,
    ) -> Option<&T> {
        let previous = self.submitted.get(&view.id)?;
        (!temporal.reset_geometry
            && previous.camera == view.camera_entity
            && previous.target == temporal.target
            && previous.stamp.source_generation == frame.source_generation()
            && previous.sequence.checked_add(1) == Some(temporal.target_sequence))
        .then_some(&previous.data)
    }

    pub fn stage(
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
                sequence: temporal.target_sequence,
                data,
            },
        );
    }

    pub fn finish(&mut self, frame: &RenderFramePacket, submitted: bool) {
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

    pub fn take_recycled(&mut self, view: RenderViewId) -> Option<T> {
        self.recycled.remove(&view)
    }

    pub fn stage_retirements(
        &mut self,
        camera_exists: impl Fn(Entity) -> bool,
        frames: &[&RenderFramePacket],
        complete: bool,
    ) {
        self.stage_retirements_retaining(camera_exists, frames, complete, |_| false);
    }

    pub fn stage_retirements_retaining(
        &mut self,
        camera_exists: impl Fn(Entity) -> bool,
        frames: &[&RenderFramePacket],
        complete: bool,
        mut retained_target: impl FnMut(RenderTarget) -> bool,
    ) {
        let mut active = std::collections::HashSet::new();
        if complete && !self.submitted.is_empty() {
            active.extend(frames.iter().flat_map(|frame| {
                frame
                    .views()
                    .iter()
                    .map(|view| (frame.temporal_target(), view.id))
            }));
        }
        self.retired.clear();
        self.retired
            .extend(self.submitted.iter().filter_map(|(&id, sample)| {
                let missing = !camera_exists(sample.camera)
                    || (complete
                        && !retained_target(sample.target)
                        && !active.contains(&(sample.target, id)));
                missing.then_some(id)
            }));
    }

    pub fn finish_retirements(&mut self, submitted: bool) {
        if submitted {
            for view in &self.retired {
                self.submitted.remove(view);
                self.recycled.remove(view);
            }
        }
        self.retired.clear();
    }

    pub fn retire_windows(&mut self) {
        self.submitted
            .retain(|_, sample| sample.target.window_id(None).is_none());
        self.pending
            .retain(|_, sample| sample.target.window_id(None).is_none());
        self.recycled
            .retain(|id, _| self.submitted.contains_key(id));
    }

    pub fn retire_target(&mut self, target: RenderTarget, stamp: Option<RenderPresentationStamp>) {
        let keep = |_: &RenderViewId, sample: &mut ViewSample<T>| {
            sample.target != target || stamp.is_some_and(|stamp| sample.stamp != stamp)
        };
        self.submitted.retain(keep);
        self.pending.retain(keep);
        self.recycled
            .retain(|id, _| self.submitted.contains_key(id));
    }

    pub fn retire_matching(&mut self, mut is_retired: impl FnMut(RenderTarget) -> bool) {
        self.submitted
            .retain(|_, sample| !is_retired(sample.target));
        self.pending.retain(|_, sample| !is_retired(sample.target));
        self.recycled
            .retain(|id, _| self.submitted.contains_key(id));
    }

    pub fn abort(&mut self) {
        self.finish_retirements(false);
        for (id, sample) in self.pending.drain() {
            if self.submitted.contains_key(&id) {
                self.recycled.insert(id, sample.data);
            }
        }
    }
}
