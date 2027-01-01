//! Producer versions remain live through physical retirement.
use nara_render_core::{
    ExtractedView, RenderViewId,
    gpu::{
        HistoryCandidates, HistoryHook, HistoryTransactionHandle as Handle,
        HistoryTransactionId as Id, RenderPassContext, TemporalViewId, ViewHistory,
        ViewTemporalContext, WgpuRenderError,
    },
};
use std::collections::HashMap;

/// Per-view CPU history paired with the graph transaction and its speculative parent.
pub struct Versions<T> {
    chains: HashMap<TemporalViewId, HistoryCandidates<T>>,
    pending: HashMap<Id, TemporalViewId>,
    retiring: std::collections::HashSet<TemporalViewId>,
}
impl<T> Default for Versions<T> {
    fn default() -> Self {
        Self {
            chains: HashMap::new(),
            pending: HashMap::new(),
            retiring: Default::default(),
        }
    }
}
impl<T> Versions<T> {
    pub fn previous(&self, handle: Handle) -> Option<&T> {
        let chain = self.chains.get(&handle.view())?;
        match handle.speculative_parent() {
            Some(id) => chain.candidate(id),
            None => chain.committed(),
        }
    }
    pub fn stage(&mut self, handle: Handle, value: T) -> Result<(), WgpuRenderError> {
        let key = handle.view();
        self.retiring.remove(&key);
        self.chains.retain(|v, _| {
            *v == key
                || (v.epoch == key.epoch && (v.target != key.target || v.view_id != key.view_id))
                || self.pending.values().any(|pending| pending == v)
        });
        self.chains
            .entry(key)
            .or_default()
            .stage(handle.id(), value)?;
        self.pending.insert(handle.id(), handle.view());
        Ok(())
    }
}
impl<T> HistoryHook for Versions<T> {
    fn retire_views(&mut self, matches: &dyn Fn(TemporalViewId) -> bool) {
        self.chains.retain(|view, _| {
            if !matches(*view) {
                return true;
            }
            if self.pending.values().any(|v| v == view) {
                self.retiring.insert(*view);
                return true;
            }
            false
        });
    }
    fn commit(&mut self, id: Id) {
        if let Some(view) = self.pending.get(&id) {
            self.chains.get_mut(view).unwrap().commit(id);
        }
    }
    fn abort(&mut self, id: Id) {
        if let Some(view) = self.pending.get(&id) {
            self.chains.get_mut(view).unwrap().abort(id);
        }
    }
    fn retire(&mut self, id: Id) {
        if let Some(view) = self.pending.remove(&id) {
            self.chains.get_mut(&view).unwrap().retire(id);
            if !self.pending.values().any(|v| *v == view) && self.retiring.remove(&view) {
                self.chains.remove(&view);
            }
        }
    }
}

pub(crate) struct Producer<T> {
    native: ViewHistory<T>,
    versions: Versions<T>,
    recording: HashMap<RenderViewId, (Handle, bool)>,
}
impl<T> Default for Producer<T> {
    fn default() -> Self {
        Self {
            native: ViewHistory::default(),
            versions: Versions::default(),
            recording: HashMap::new(),
        }
    }
}
impl<T> std::ops::Deref for Producer<T> {
    type Target = ViewHistory<T>;
    fn deref(&self) -> &Self::Target {
        &self.native
    }
}
impl<T> std::ops::DerefMut for Producer<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.native
    }
}
impl<T> Producer<T> {
    pub(crate) fn stage_version(&mut self, handle: Handle, value: T) -> super::GpuResult {
        self.versions.stage(handle, value)?;
        self.recording.insert(handle.view().view_id, (handle, true));
        Ok(())
    }
    pub(crate) fn use_native(&mut self, view: RenderViewId) {
        self.recording.remove(&view);
    }
    pub fn parent(&self, handle: Handle) -> Option<&T> {
        self.versions.previous(handle)
    }
    pub fn prior(
        &self,
        context: &RenderPassContext<'_>,
        view: &ExtractedView,
        temporal: ViewTemporalContext,
    ) -> Option<&T> {
        if temporal.reset_geometry {
            return None;
        }
        match context.view_plan(view.id)?.transaction {
            Some(handle) => self.versions.previous(handle),
            None => self.native.previous(context.frame, view, temporal),
        }
    }
    pub fn record(
        &mut self,
        context: &RenderPassContext<'_>,
        view: &ExtractedView,
        temporal: ViewTemporalContext,
        value: T,
    ) -> super::GpuResult {
        if let Some(handle) = context.view_plan(view.id).and_then(|p| p.transaction) {
            self.stage_version(handle, value)?;
        } else {
            self.recording.remove(&view.id);
            self.native.stage(context.frame, view, temporal, value);
        }
        Ok(())
    }
    pub fn staged(&self, view: RenderViewId) -> Option<&T> {
        if let Some((handle, visible)) = self.recording.get(&view) {
            if !visible {
                return None;
            }
            self.versions
                .chains
                .get(&handle.view())?
                .candidate(handle.id())
        } else {
            self.native.staged(view)
        }
    }
    pub fn submitted(&self, view: RenderViewId) -> Option<&T> {
        if let Some((handle, _)) = self.recording.get(&view) {
            self.versions.chains.get(&handle.view())?.committed()
        } else {
            self.native.submitted(view)
        }
    }
}
impl<T> HistoryHook for Producer<T> {
    fn retire_views(&mut self, matches: &dyn Fn(TemporalViewId) -> bool) {
        self.recording.retain(|_, (h, _)| !matches(h.view()));
        self.versions.retire_views(matches);
    }
    fn commit(&mut self, id: Id) {
        self.versions.commit(id);
    }
    fn abort(&mut self, id: Id) {
        // Keep the lease alive until retirement without exposing a failed sample.
        if let Some(view) = self.versions.pending.get(&id)
            && let Some((handle, visible)) = self.recording.get_mut(&view.view_id)
            && handle.id() == id
        {
            *visible = false;
        }
        self.versions.abort(id);
    }
    fn retire(&mut self, id: Id) {
        self.versions.retire(id);
    }
}
impl super::Gpu3dPass {
    fn histories(&mut self, mut visit: impl FnMut(&mut dyn HistoryHook)) {
        visit(&mut *self.view_jitters.lock());
        visit(&mut *self.motion.history);
        visit(&mut self.wind_history);
        visit(&mut self.csm);
        visit(&mut self.exposures);
        for feature in self.submission_features_mut() {
            if let Some(hook) = feature.history_hook() {
                visit(hook);
            }
        }
    }
}
impl HistoryHook for super::Gpu3dPass {
    fn retire_views(&mut self, matches: &dyn Fn(TemporalViewId) -> bool) {
        self.histories(|h| h.retire_views(matches));
    }
    fn commit(&mut self, id: Id) {
        self.histories(|h| h.commit(id));
    }
    fn abort(&mut self, id: Id) {
        self.histories(|h| h.abort(id));
    }
    fn retire(&mut self, id: Id) {
        self.histories(|h| h.retire(id));
    }
}
