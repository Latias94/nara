use std::collections::HashMap;

use nara_ecs::Entity;

use crate::{
    ExtractedView, RenderFramePacket, RenderPresentationStamp, RenderTarget, RenderViewId,
};

use super::ViewTemporalContext;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    epoch: Option<std::num::NonZeroU64>,
    source: crate::RenderFrameSourceGeneration,
    target: RenderTarget,
    registration: u64,
    view: RenderViewId,
}
impl Key {
    fn new(frame: &RenderFramePacket, view: RenderViewId) -> Self {
        Self {
            epoch: frame.gpu_epoch(),
            source: frame.source_generation(),
            target: frame.temporal_target(),
            registration: frame.image_registration().map_or_else(
                || frame.window_generation().map_or(0, |g| g.0),
                |r| r.generation(),
            ),
            view,
        }
    }
}
struct ViewSample<T> {
    camera: Entity,
    stamp: RenderPresentationStamp,
    sequence: u64,
    data: T,
    settlement: Option<nara_render_frame::ViewSettlement>,
}
impl<T> ViewSample<T> {
    fn outcome(&self) -> Option<bool> {
        self.settlement.as_ref().map_or(Some(true), |s| s.outcome())
    }
}
/// Each instance owns one producer slot. Speculative samples can feed the next
/// recording, while public committed reads skip unconfirmed and aborted writes.
pub struct ViewHistory<T> {
    submitted: HashMap<Key, Vec<ViewSample<T>>>,
    pending: HashMap<Key, ViewSample<T>>,
    retired: Vec<Key>,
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
        self.pending
            .iter()
            .find(|(k, _)| k.view == view)
            .map(|(_, s)| &s.data)
    }
    pub fn submitted(&self, view: RenderViewId) -> Option<&T> {
        self.submitted
            .iter()
            .filter(|(k, _)| k.view == view)
            .flat_map(|(_, samples)| samples)
            .filter(|s| s.outcome() == Some(true))
            .max_by_key(|s| s.stamp.submission_id)
            .map(|s| &s.data)
    }
    pub fn previous(
        &self,
        frame: &RenderFramePacket,
        view: &ExtractedView,
        temporal: ViewTemporalContext,
    ) -> Option<&T> {
        let key = Key::new(frame, view.id);
        let previous = self
            .submitted
            .get(&key)?
            .iter()
            .rev()
            .find(|s| s.outcome() != Some(false))?;
        (!temporal.reset_geometry
            && previous.camera == view.camera_entity
            && key.target == temporal.target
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
            Key::new(frame, view.id),
            ViewSample {
                camera: view.camera_entity,
                stamp: frame.presentation_stamp(),
                sequence: temporal.target_sequence,
                data,
                settlement: frame.view_settlement(view.id).cloned(),
            },
        );
    }
    pub fn finish(&mut self, frame: &RenderFramePacket, submitted: bool) {
        let stamp = frame.presentation_stamp();
        let target = frame.temporal_target();
        if submitted && frame.history_outcome() == Some(true) {
            self.submitted.retain(|key, _| {
                key.target != target || frame.views().iter().any(|v| Key::new(frame, v.id) == *key)
            });
        }
        for view in frame.views() {
            let key = Key::new(frame, view.id);
            if let Some(sample) = self.pending.remove(&key).filter(|s| s.stamp == stamp) {
                if submitted {
                    let samples = self.submitted.entry(key).or_default();
                    samples.push(sample);
                    samples.retain(|s| s.outcome() != Some(false));
                    if let Some(last) = samples.iter().rposition(|s| s.outcome() == Some(true))
                        && last > 0
                        && let Some(old) = samples.drain(..last).next_back()
                    {
                        self.recycled.insert(view.id, old.data);
                    }
                } else if self.submitted.contains_key(&key) {
                    self.recycled.insert(view.id, sample.data);
                }
            } else if submitted && frame.history_outcome() == Some(true) {
                self.submitted.remove(&key);
            }
        }
        self.recycled
            .retain(|id, _| self.submitted.keys().any(|k| k.view == *id));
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
            .extend(self.submitted.iter().filter_map(|(&key, samples)| {
                let missing = samples
                    .last()
                    .is_none_or(|sample| !camera_exists(sample.camera))
                    || (complete
                        && !retained_target(key.target)
                        && !active.contains(&(key.target, key.view)));
                missing.then_some(key)
            }));
    }

    pub fn finish_retirements(&mut self, submitted: bool) {
        if submitted {
            for view in &self.retired {
                self.submitted.remove(view);
                self.recycled.remove(&view.view);
            }
        }
        self.retired.clear();
    }

    pub fn retire_windows(&mut self) {
        self.retire_matching(|t| t.window_id(None).is_some());
    }
    pub fn retire_target(&mut self, target: RenderTarget, stamp: Option<RenderPresentationStamp>) {
        self.submitted.retain(|key, samples| {
            if key.target == target {
                samples.retain(|s| stamp.is_some_and(|stamp| s.stamp != stamp));
            }
            !samples.is_empty()
        });
        self.pending
            .retain(|key, s| key.target != target || stamp.is_some_and(|stamp| s.stamp != stamp));
        self.recycled
            .retain(|id, _| self.submitted.keys().any(|k| k.view == *id));
    }
    pub fn retire_matching(&mut self, mut is_retired: impl FnMut(RenderTarget) -> bool) {
        self.submitted.retain(|k, _| !is_retired(k.target));
        self.pending.retain(|k, _| !is_retired(k.target));
        self.recycled
            .retain(|id, _| self.submitted.keys().any(|k| k.view == *id));
    }
    pub fn abort(&mut self) {
        self.finish_retirements(false);
        for (key, sample) in self.pending.drain() {
            if self.submitted.contains_key(&key) {
                self.recycled.insert(key.view, sample.data);
            }
        }
    }
}
