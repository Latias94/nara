use super::RenderPassRegistry;
use crate::gpu::{
    HistoryTransactionId as Id, HistoryTransactionState as State, ReconstructionBinding,
    ReconstructionTexture, TemporalViewId, WgpuRenderError, external_upscaler::*,
};
use std::collections::HashMap;

struct Instance {
    _resident: crate::gpu::ResidentBytes,
    backend: u64,
    plan: ExternalUpscalerPlan,
    handle: ExternalUpscalerInstance,
    retired: bool,
}
impl Instance {
    fn matches(&self, plan: &ExternalUpscalerPlan) -> bool {
        let old = &self.plan;
        !self.retired
            && old.view == plan.view
            && self.backend == plan.backend_generation
            && old.admitted.display == plan.admitted.display
            && old.admitted.max_render == plan.admitted.max_render
            && old.admitted.scale == plan.admitted.scale
            && old.admitted.resources == plan.admitted.resources
            && old.max_in_flight == plan.max_in_flight
    }
}
struct Pending {
    handle: ExternalUpscalerInstance,
    token: Option<ExternalUpscalerAttempt>,
}
#[derive(Default)]
pub(super) struct Adapters {
    instances: Vec<Instance>,
    pending: HashMap<Id, Pending>,
    failed: HashMap<TemporalViewId, (u64, Id)>,
    pub(super) reset_pending: Option<crate::gpu::GpuEpoch>,
}
impl Adapters {
    pub(super) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }
}
impl RenderPassRegistry {
    pub(in crate::gpu) fn serial_pending(&self, backend: u64) -> bool {
        self.adapters
            .pending
            .values()
            .any(|p| p.handle.backend_generation == backend)
    }
    pub(in crate::gpu) fn has_native(&self, plan: &ExternalUpscalerPlan) -> bool {
        self.adapters.instances.iter().any(|s| s.matches(plan))
    }
    pub(in crate::gpu) fn native_failed(&self, view: TemporalViewId, backend: u64) -> bool {
        self.adapters
            .failed
            .get(&view)
            .is_some_and(|(key, _)| *key == backend)
    }
    pub(in crate::gpu) fn prepare_native(
        &mut self,
        gpu: &crate::gpu::GpuContext,
        backend: u64,
        plan: &ExternalUpscalerPlan,
    ) -> Result<bool, ExternalUpscalerError> {
        if self.adapters.reset_pending.is_some() {
            return Err(ExternalUpscalerError::Unavailable);
        }
        self.adapters
            .failed
            .retain(|v, _| v.view_id != plan.view.view_id || v.target != plan.view.target);
        let mut reuse = false;
        for slot in &mut self.adapters.instances {
            let old = &slot.plan;
            if old.view.view_id != plan.view.view_id
                || old.view.target != plan.view.target
                || slot.retired
            {
                continue;
            }
            if slot.matches(plan) {
                reuse = true;
            } else {
                slot.retired = true;
            }
        }
        self.collect_native();
        if reuse {
            return Ok(false);
        }
        let adapter = self
            .native_reconstruction_mut()
            .and_then(|d| d.backend(backend))
            .ok_or(ExternalUpscalerError::Unavailable)?;
        let handle = adapter.prepare(gpu.device(), plan)?;
        if handle.epoch != plan.view.epoch || handle.backend_generation != plan.backend_generation {
            adapter.retire_view(handle);
            return Err(ExternalUpscalerError::PrepareFailed);
        }
        self.adapters.instances.push(Instance {
            _resident: gpu.callbacks().track_residency(plan.private_bytes),
            backend,
            plan: plan.clone(),
            handle,
            retired: false,
        });
        Ok(true)
    }
    pub(in crate::gpu) fn retire_native(&mut self, filter: impl Fn(TemporalViewId) -> bool) {
        self.adapters.failed.retain(|view, _| !filter(*view));
        for s in &mut self.adapters.instances {
            s.retired |= filter(s.plan.view);
        }
        self.collect_native();
    }
    fn collect_native(&mut self) {
        let Some(dispatcher) = self.native_reconstruction.as_deref_mut() else {
            return;
        };
        self.adapters.instances.retain(|s| {
            if !s.retired || self.adapters.pending.values().any(|p| p.handle == s.handle) {
                return true;
            }
            if let Some(adapter) = dispatcher.backend(s.backend) {
                adapter.retire_view(s.handle);
            }
            false
        });
    }
    pub(in crate::gpu) fn encode_native(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        b: ReconstructionBinding<'_>,
        delta_seconds: f32,
    ) -> Result<(), WgpuRenderError> {
        fn texture(t: ReconstructionTexture<'_>) -> UpscalerTexture<'_> {
            UpscalerTexture {
                view: t.target.view,
                region: t.region,
                format: t.target.format,
            }
        }
        let id = b
            .plan
            .transaction
            .ok_or(WgpuRenderError::InvalidTarget(
                "missing adapter transaction",
            ))?
            .id();
        let src = b
            .temporal
            .ok_or(WgpuRenderError::InvalidTarget("missing adapter inputs"))?
            .inputs;
        let slot = self
            .adapters
            .instances
            .iter_mut()
            .find(|s| !s.retired && s.plan.view == b.view)
            .ok_or(ExternalUpscalerError::Unavailable)?;
        let adapter = self
            .native_reconstruction
            .as_deref_mut()
            .and_then(|d| d.backend(slot.backend))
            .ok_or(ExternalUpscalerError::Unavailable)?;
        let expected = slot.plan.admitted.resources;
        let matches = |t: ReconstructionTexture<'_>, spec: UpscalerTextureSpec| {
            let texture = t.target.view.texture();
            t.target.format == spec.format
                && texture.usage().contains(spec.usage)
                && t.region.allocation == t.target.extent
        };
        if !matches(b.color, expected.color)
            || !matches(src.depth, expected.depth)
            || !matches(src.motion, expected.motion)
            || !matches(src.reactive, expected.reactive)
            || !src
                .exposure
                .display_exposure
                .is_some_and(|e| matches(e, expected.exposure))
            || !matches(b.output, expected.output)
        {
            self.adapters.failed.insert(b.view, (slot.backend, id));
            slot.retired = true;
            return Err(ExternalUpscalerError::Unsupported.into());
        }
        let handle = slot.handle;
        let frame = ExternalUpscalerFrame {
            view_id: b.view.view_id,
            sampling: b.plan.sampling,
            reset: b.plan.reset,
            color: texture(b.color),
            depth: texture(src.depth),
            motion: texture(src.motion),
            reactive: texture(src.reactive),
            exposure: src.exposure.display_exposure.map(texture),
            output: texture(b.output),
            scene_pre_exposure: src.exposure.scene_pre_exposure,
            previous_pre_exposure: src.exposure.previous_pre_exposure,
            delta_seconds,
        };
        let token = match adapter.encode(handle, encoder, frame) {
            Ok(t) if t.instance == handle => t,
            Ok(t) => {
                adapter.settle(t, ExternalUpscalerOutcome::Aborted(None));
                slot.retired = true;
                self.adapters.failed.insert(b.view, (slot.backend, id));
                return Err(ExternalUpscalerError::EncodeFailed.into());
            }
            Err(e) => {
                slot.retired = true;
                if e != ExternalUpscalerError::DeviceLost {
                    self.adapters.failed.insert(b.view, (slot.backend, id));
                }
                return Err(e.into());
            }
        };
        self.adapters.pending.insert(
            id,
            Pending {
                handle,
                token: Some(token),
            },
        );
        Ok(())
    }
    pub(in crate::gpu) fn settle_native(&mut self, id: Id, state: State, physical: bool) {
        let outcome = match state {
            State::Committed(t) => ExternalUpscalerOutcome::Committed(t),
            State::Aborted(t) => ExternalUpscalerOutcome::Aborted(t),
            _ => return,
        };
        let Some(p) = self.adapters.pending.get_mut(&id) else {
            return;
        };
        if let Some(token) = p.token.take()
            && let Some(s) = self
                .adapters
                .instances
                .iter_mut()
                .find(|s| s.handle == token.instance)
        {
            s.retired |= matches!(state, State::Aborted(_))
                && s.plan.recovery == UpscalerRecovery::SerialReset;
            if let Some(adapter) = self
                .native_reconstruction
                .as_deref_mut()
                .and_then(|d| d.backend(s.backend))
            {
                adapter.settle(token, outcome);
            }
        }
        if physical {
            self.adapters.pending.remove(&id);
            self.collect_native();
            if !self.adapters.has_pending()
                && let Some(epoch) = self.adapters.reset_pending.take()
                && let Some(dispatcher) = self.native_reconstruction_mut()
            {
                dispatcher.reset_device(epoch);
                self.adapters = Default::default();
            }
        }
    }
}
