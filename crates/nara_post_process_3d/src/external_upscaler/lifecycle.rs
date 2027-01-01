use super::*;
use ExternalUpscalerError as Error;
use ExternalUpscalerOutcome as Outcome;
use nara_render_core::gpu::{
    HistoryHook, HistoryTransactionId, ReconstructionBinding, ReconstructionContext,
    ReconstructionHistoryBinding, ReconstructionMode, ReconstructionTexture, SubmissionTicket,
    TemporalViewId,
};
use nara_render_core::{Extent2d, quantize_render_extent};
use std::collections::{HashMap, HashSet};

fn within(n: Extent2d, min: Extent2d, max: Extent2d) -> bool {
    (min.width..=max.width).contains(&n.width) && (min.height..=max.height).contains(&n.height)
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct BackendKey {
    view: TemporalViewId,
    backend: u64,
    generation: u64,
}
type Failures = RefCell<HashMap<BackendKey, Error>>;

/// A batch shares failure decisions through all replans until its last prepared view is released.
#[derive(Default)]
pub struct ExternalRetryBatch(Rc<Failures>);

// The dispatcher and the transaction hook share a device-thread object. Never clone
// a graph texture or retain the encoder across calls.
#[derive(Clone)]
pub(super) struct Adapter(pub(super) Rc<RefCell<Box<dyn ExternalUpscalerBackend>>>);
impl ExternalUpscalerBackend for Adapter {
    fn id(&self) -> u64 {
        self.0.borrow().id()
    }
    fn probe(&self, r: &ExternalUpscalerRequest) -> Result<ExternalUpscalerSupport, Error> {
        self.0.borrow().probe(r)
    }
    fn prepare(
        &mut self,
        d: &wgpu::Device,
        p: &ExternalUpscalerPlan,
    ) -> Result<ExternalUpscalerInstance, Error> {
        self.0.borrow_mut().prepare(d, p)
    }
    fn encode(
        &mut self,
        i: ExternalUpscalerInstance,
        e: &mut wgpu::CommandEncoder,
        f: ExternalUpscalerFrame<'_>,
    ) -> Result<ExternalUpscalerAttempt, Error> {
        self.0.borrow_mut().encode(i, e, f)
    }
    fn settle(&mut self, a: ExternalUpscalerAttempt, o: Outcome) {
        self.0.borrow_mut().settle(a, o);
    }
    fn retire_view(&mut self, i: ExternalUpscalerInstance) {
        self.0.borrow_mut().retire_view(i);
    }
    fn reset_device(&mut self, e: GpuEpoch) {
        self.0.borrow_mut().reset_device(e);
    }
}
struct View {
    backend: u64,
    instance: ExternalUpscalerInstance,
    plan: ExternalUpscalerPlan,
    batch: Rc<Failures>,
    delta_seconds: f32,
}
struct Pending {
    view: TemporalViewId,
    // None holds a submitted, logically aborted serial lease until physical retirement.
    attempt: Option<ExternalUpscalerAttempt>,
    ticket: Option<SubmissionTicket>,
}
struct State {
    adapters: BTreeMap<u64, Adapter>,
    views: HashMap<TemporalViewId, View>,
    pending: HashMap<HistoryTransactionId, Pending>,
    reset: HashSet<TemporalViewId>,
}
impl State {
    fn discard(&mut self, view: TemporalViewId) {
        if let Some(v) = self.views.remove(&view) {
            self.adapters
                .get_mut(&v.backend)
                .unwrap()
                .retire_view(v.instance);
        }
    }
    fn settle(&mut self, id: HistoryTransactionId, commit: bool) {
        let Some(p) = self.pending.get_mut(&id) else {
            return;
        };
        let Some(attempt) = p.attempt.take() else {
            return;
        };
        let view = p.view;
        let v = &self.views[&view];
        let outcome = match (commit, p.ticket) {
            (true, Some(t)) => Outcome::Committed(t),
            _ => Outcome::Aborted(p.ticket),
        };
        self.adapters
            .get_mut(&v.backend)
            .unwrap()
            .settle(attempt, outcome);
        if matches!(outcome, Outcome::Committed(_)) {
            self.reset.remove(&view);
        } else if v.plan.recovery == UpscalerRecovery::SerialReset {
            self.reset.insert(view);
            if p.ticket.is_some() {
                return;
            }
            self.discard(view);
        }
        self.pending.remove(&id);
    }
    fn retire(&mut self, id: HistoryTransactionId) {
        self.settle(id, false);
        if let Some(lease) = self.pending.remove(&id) {
            self.discard(lease.view);
        }
    }
    fn clear(&mut self, epoch: Option<GpuEpoch>) {
        for id in self
            .pending
            .keys()
            .copied()
            .filter(|id| epoch.is_none_or(|e| id.epoch == e))
            .collect::<Vec<_>>()
        {
            self.retire(id);
        }
        for view in self
            .views
            .keys()
            .copied()
            .filter(|v| epoch.is_none_or(|e| v.epoch == e))
            .collect::<Vec<_>>()
        {
            self.discard(view);
        }
        self.reset.retain(|v| epoch.is_some_and(|e| v.epoch != e));
    }
}
impl Drop for State {
    fn drop(&mut self) {
        self.clear(None);
    }
}
/// The host admits private memory before prepare and supplies the actual submission
/// ticket before settlement. HistoryTransactionId serials are not submission serials.
#[derive(Clone)]
pub struct ExternalSession(Rc<RefCell<State>>);
impl ExternalUpscalerRegistry {
    /// Install the dispatcher and its transaction-aware reconstruction pass together.
    pub fn install_managed(
        mut self,
        passes: &mut RenderPassRegistry,
    ) -> Result<ExternalSession, WgpuRenderError> {
        if passes.native_reconstruction_mut().is_some() {
            return Err(WgpuRenderError::InvalidTarget(
                "duplicate native dispatcher",
            ));
        }
        let session = ExternalSession(Rc::new(RefCell::new(State {
            adapters: self.backends.clone(),
            views: HashMap::new(),
            pending: HashMap::new(),
            reset: HashSet::new(),
        })));
        self.session = Some(session.clone());
        crate::BuiltinReconstruction::install_external(passes, session.clone())?;
        self.install(passes)?;
        Ok(session)
    }
}
impl ExternalSession {
    /// Return an explicit replan reason. Busy chains wait for settlement, never silently downgrade.
    pub fn prepare(
        &self,
        device: &wgpu::Device,
        backend: u64,
        plan: &ExternalUpscalerPlan,
        delta_seconds: f32,
        batch: &ExternalRetryBatch,
    ) -> Result<(ReconstructionMode, Option<Error>), WgpuRenderError> {
        let mut s = self.0.borrow_mut();
        let fallback = |reason| Ok((ReconstructionMode::BuiltinTier0, Some(reason)));
        let view = plan.view;
        let key = BackendKey {
            view,
            backend,
            generation: plan.backend_generation,
        };
        if let Some(&reason) = batch.0.borrow().get(&key) {
            return fallback(reason);
        }
        let Some(mut adapter) = s.adapters.get(&backend).cloned() else {
            return fallback(Error::Unavailable);
        };
        let request = &plan.admitted;
        let probe = match adapter.probe(request) {
            Ok(v) => v,
            Err(Error::DeviceLost) => return Err(WgpuRenderError::DeviceLost),
            Err(e) => return fallback(e),
        };
        let u = probe.required_usage;
        let r = request.resources;
        if request.epoch != view.epoch
            || request.scale.is_empty()
            || !request.scale.start().is_finite()
            || !request.scale.end().is_finite()
            || *request.scale.start() < 0.25
            || *request.scale.end() > 1.
            || r.output.format != wgpu::TextureFormat::Rgba16Float
            || !probe.scale.contains(request.scale.start())
            || !probe.scale.contains(request.scale.end())
            || !within(request.display, probe.min_display, probe.max_display)
            || !within(
                quantize_render_extent(request.display, *request.scale.start()),
                probe.min_render,
                probe.max_render,
            )
            || request.max_render != quantize_render_extent(request.display, *request.scale.end())
            || !within(request.max_render, probe.min_render, probe.max_render)
            || plan.max_in_flight == 0
            || plan.max_in_flight > probe.max_in_flight
            || plan.recovery != probe.recovery
            || !r.color.usage.contains(u.color)
            || !r.motion.usage.contains(u.motion)
            || !r.depth.usage.contains(u.depth)
            || !r.reactive.usage.contains(u.reactive)
            || !r.exposure.usage.contains(u.exposure)
            || !r.output.usage.contains(u.output)
        {
            return fallback(Error::Unsupported);
        }
        if plan.private_bytes < probe.max_private_bytes {
            return fallback(Error::BudgetExceeded);
        }
        if plan.recovery == UpscalerRecovery::SerialReset
            && s.views.iter().any(|(other, v)| {
                *other != view && v.backend == backend && Rc::ptr_eq(&v.batch, &batch.0)
            })
        {
            return fallback(Error::Unavailable);
        }
        let busy = s.pending.values().filter(|p| p.view == view).count();
        if busy >= usize::from(plan.max_in_flight)
            || (plan.recovery == UpscalerRecovery::SerialReset
                && s.pending
                    .values()
                    .any(|p| s.views[&p.view].backend == backend))
        {
            return Err(WgpuRenderError::GpuBoundaryBusy);
        }
        let delta_seconds = if delta_seconds.is_finite() {
            delta_seconds.max(0.)
        } else {
            0.
        };
        if let Some(v) = s.views.get_mut(&view)
            && v.backend == backend
            && v.plan.backend_generation == plan.backend_generation
            && v.plan.quality_mode == plan.quality_mode
            && v.plan.recovery == plan.recovery
            && v.plan.admitted.display == request.display
            && v.plan.admitted.max_render == request.max_render
            && v.plan.admitted.resources == request.resources
            && v.plan.admitted.scale == request.scale
            && v.plan.admitted.hdr == request.hdr
            && v.plan.max_in_flight == plan.max_in_flight
        {
            v.delta_seconds = delta_seconds;
            v.batch = Rc::clone(&batch.0);
            return Ok((ReconstructionMode::External(backend), None));
        }
        if busy != 0 {
            return Err(WgpuRenderError::GpuBoundaryBusy);
        }
        s.discard(view);
        let instance = match adapter.prepare(device, plan) {
            Ok(i) if i.epoch == view.epoch && i.backend_generation == plan.backend_generation => i,
            Ok(i) => {
                adapter.retire_view(i);
                return fallback(Error::PrepareFailed);
            }
            Err(Error::DeviceLost) => return Err(WgpuRenderError::DeviceLost),
            Err(e) => return fallback(e),
        };
        s.views.insert(
            view,
            View {
                backend,
                instance,
                plan: plan.clone(),
                batch: Rc::clone(&batch.0),
                delta_seconds,
            },
        );
        Ok((ReconstructionMode::External(backend), None))
    }
    pub(crate) fn abort_frame(&self) {
        let mut s = self.0.borrow_mut();
        let ids: Vec<_> = s
            .pending
            .iter()
            .filter_map(|(&id, p)| p.ticket.is_none().then_some(id))
            .collect();
        for id in ids {
            s.settle(id, false);
        }
    }
    pub fn submitted(&self, id: HistoryTransactionId, ticket: SubmissionTicket) -> bool {
        let mut s = self.0.borrow_mut();
        if let Some(p) = s.pending.get_mut(&id)
            && id.epoch == ticket.epoch
            && p.attempt.is_some()
            && p.ticket.is_none()
        {
            p.ticket = Some(ticket);
            true
        } else {
            false
        }
    }
    pub fn retire_view(&self, view: TemporalViewId) -> Result<(), WgpuRenderError> {
        let mut s = self.0.borrow_mut();
        if s.pending.values().any(|p| p.view == view) {
            return Err(WgpuRenderError::GpuBoundaryBusy);
        }
        s.discard(view);
        Ok(())
    }
    pub(super) fn reset(&self, epoch: GpuEpoch) {
        self.0.borrow_mut().clear(Some(epoch));
    }
    pub(crate) fn requirements(
        &self,
        view: TemporalViewId,
        backend: u64,
    ) -> Result<nara_render_core::gpu::ReconstructionRequirements, WgpuRenderError> {
        let state = self.0.borrow();
        let output = state
            .views
            .get(&view)
            .filter(|v| v.backend == backend)
            .ok_or(WgpuRenderError::StaleSubmission)?
            .plan
            .admitted
            .resources
            .output;
        Ok(nara_render_core::gpu::ReconstructionRequirements {
            output: output.format,
            usage: output.usage,
            history: None,
        })
    }
    pub(crate) fn record(
        &self,
        ctx: ReconstructionContext<'_>,
        b: ReconstructionBinding<'_>,
        backend: u64,
    ) -> Result<(), WgpuRenderError> {
        let id = b
            .plan
            .transaction
            .filter(|t| t.view() == b.view)
            .ok_or(WgpuRenderError::StaleSubmission)?
            .id();
        let mut s = self.0.borrow_mut();
        let view = s
            .views
            .get(&b.view)
            .filter(|v| v.backend == backend)
            .ok_or(WgpuRenderError::StaleSubmission)?;
        let batch = Rc::clone(&view.batch);
        let serial = view.plan.recovery == UpscalerRecovery::SerialReset;
        if s.pending.contains_key(&id)
            || s.pending.values().filter(|p| p.view == b.view).count()
                >= usize::from(view.plan.max_in_flight)
            || (serial
                && s.pending
                    .values()
                    .any(|p| s.views[&p.view].backend == backend))
        {
            return Err(WgpuRenderError::GpuBoundaryBusy);
        }
        let t = b
            .temporal
            .filter(|t| matches!(t.history, ReconstructionHistoryBinding::External))
            .ok_or(WgpuRenderError::InvalidTarget("external history ownership"))?
            .inputs;
        let request = &view.plan.admitted;
        let resources = request.resources;
        let matches = |v: ReconstructionTexture<'_>, spec: UpscalerTextureSpec| {
            v.target.format == spec.format && v.target.view.texture().usage().contains(spec.usage)
        };
        if b.output.region.active.extent() != request.display
            || b.color.region.allocation != request.max_render
            || !within(
                b.color.region.active.extent(),
                quantize_render_extent(request.display, *request.scale.start()),
                request.max_render,
            )
            || b.color.region.active != b.plan.resolution.render_rect
            || [t.depth, t.motion, t.reactive]
                .iter()
                .any(|input| input.region != b.color.region)
            || !matches(b.color, resources.color)
            || !matches(b.output, resources.output)
            || !matches(t.depth, resources.depth)
            || !matches(t.motion, resources.motion)
            || !matches(t.reactive, resources.reactive)
            || t.exposure
                .display_exposure
                .is_some_and(|v| !matches(v, resources.exposure))
        {
            return Err(WgpuRenderError::InvalidTarget(
                "external resources differ from admission",
            ));
        }
        let mut reset = b.plan.reset;
        reset.upscaler |= s.reset.contains(&b.view);
        let frame = ExternalUpscalerFrame {
            view_id: b.view.view_id,
            sampling: b.plan.sampling,
            reset,
            color: input(b.color),
            depth: input(t.depth),
            motion: input(t.motion),
            reactive: input(t.reactive),
            exposure: t.exposure.display_exposure.map(input),
            output: input(b.output),
            scene_pre_exposure: t.exposure.scene_pre_exposure,
            previous_pre_exposure: t.exposure.previous_pre_exposure,
            delta_seconds: view.delta_seconds,
        };
        let adapter = ctx
            .native
            .and_then(|n| n.backend(backend))
            .ok_or(WgpuRenderError::DeviceUnavailable)?;
        let result = adapter.encode(view.instance, ctx.encoder, frame);
        match result {
            Ok(attempt) if attempt.instance == view.instance => {
                s.pending.insert(
                    id,
                    Pending {
                        view: b.view,
                        attempt: Some(attempt),
                        ticket: None,
                    },
                );
                Ok(())
            }
            failed => {
                let error = match failed {
                    Ok(a) => {
                        adapter.settle(a, Outcome::Aborted(None));
                        Error::EncodeFailed
                    }
                    Err(e) => e,
                };
                // The caller must abandon all candidates and replan the entire batch.
                *ctx.encoder = ctx
                    .device
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                        label: Some("nara.external.replan"),
                    });
                if error != Error::DeviceLost {
                    let key = BackendKey {
                        view: b.view,
                        backend,
                        generation: view.plan.backend_generation,
                    };
                    batch.borrow_mut().insert(key, error);
                }
                if serial {
                    s.reset.insert(b.view);
                    s.discard(b.view);
                }
                if error == Error::DeviceLost {
                    return Err(WgpuRenderError::DeviceLost);
                }
                Err(WgpuRenderError::Pass(std::sync::Arc::new(error)))
            }
        }
    }
}
fn input(t: ReconstructionTexture<'_>) -> UpscalerTexture<'_> {
    UpscalerTexture {
        view: t.target.view,
        format: t.target.format,
        region: t.region,
    }
}
impl HistoryHook for ExternalSession {
    fn submitted(&mut self, id: HistoryTransactionId, ticket: SubmissionTicket) {
        ExternalSession::submitted(self, id, ticket);
    }

    fn commit(&mut self, id: HistoryTransactionId) {
        self.0.borrow_mut().settle(id, true);
    }
    fn abort(&mut self, id: HistoryTransactionId) {
        self.0.borrow_mut().settle(id, false);
    }
    fn retire(&mut self, id: HistoryTransactionId) {
        self.0.borrow_mut().retire(id);
    }
}
