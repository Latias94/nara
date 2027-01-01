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
}
impl<T> Default for Versions<T> {
    fn default() -> Self {
        Self {
            chains: HashMap::new(),
            pending: HashMap::new(),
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
        }
    }
}

pub(super) struct Producer<T> {
    native: ViewHistory<T>,
    versions: Versions<T>,
    recording: HashMap<RenderViewId, Handle>,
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
            self.versions.stage(handle, value)?;
            self.recording.insert(view.id, handle);
        } else {
            self.recording.remove(&view.id);
            self.native.stage(context.frame, view, temporal, value);
        }
        Ok(())
    }
    pub fn staged(&self, view: RenderViewId) -> Option<&T> {
        if let Some(handle) = self.recording.get(&view) {
            self.versions
                .chains
                .get(&handle.view())?
                .candidate(handle.id())
        } else {
            self.native.staged(view)
        }
    }
    pub fn submitted(&self, view: RenderViewId) -> Option<&T> {
        if let Some(handle) = self.recording.get(&view) {
            self.versions.chains.get(&handle.view())?.committed()
        } else {
            self.native.submitted(view)
        }
    }
}
impl<T> HistoryHook for Producer<T> {
    fn commit(&mut self, id: Id) {
        self.versions.commit(id);
    }
    fn abort(&mut self, id: Id) {
        self.versions.abort(id);
    }
    fn retire(&mut self, id: Id) {
        self.versions.retire(id);
    }
}
impl super::Gpu3dPass {
    fn histories(&mut self, mut visit: impl FnMut(&mut dyn HistoryHook)) {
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
