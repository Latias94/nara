use super::upscale::{bound, texture};
use ExternalUpscalerError as Error;
use nara_post_process_3d::external_upscaler::*;
use nara_render_core::{gpu::*, *};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
use wgpu::{TextureFormat as F, TextureUsages as U};

#[derive(Default)]
struct Trace {
    rollback: Cell<bool>,
    failure: Cell<Option<Error>>,
    lost_at: Cell<Option<Stage>>,
    resets: RefCell<Vec<TemporalReset>>,
    minimum: Cell<Option<Extent2d>>,
    events: RefCell<Vec<&'static str>>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Probe,
    Prepare,
    Encode,
}
impl Trace {
    fn check(&self, stage: Stage) -> Result<(), Error> {
        if self.lost_at.get() == Some(stage) {
            Err(Error::DeviceLost)
        } else {
            Ok(())
        }
    }
    fn count(&self, event: &str) -> usize {
        self.events.borrow().iter().filter(|&&e| e == event).count()
    }
}
struct Fake(Rc<Trace>, u64);
impl ExternalUpscalerBackend for Fake {
    fn id(&self) -> u64 {
        self.1
    }
    fn probe(&self, r: &ExternalUpscalerRequest) -> Result<ExternalUpscalerSupport, Error> {
        self.0.events.borrow_mut().push("probe");
        self.0.check(Stage::Probe)?;
        if let Some(e @ (Error::Unavailable | Error::Unsupported)) = self.0.failure.get() {
            return Err(e);
        }
        let input = U::TEXTURE_BINDING;
        Ok(ExternalUpscalerSupport {
            min_display: r.display,
            max_display: r.display,
            min_render: self.0.minimum.get().unwrap_or(Extent2d::new(2, 2).unwrap()),
            max_render: r.max_render,
            scale: r.scale.clone(),
            required_usage: UpscalerResources {
                color: input,
                depth: input,
                motion: input,
                reactive: input,
                exposure: None,
                output: U::RENDER_ATTACHMENT,
            },
            max_private_bytes: 32,
            max_in_flight: 2,
            recovery: if self.0.rollback.get() {
                UpscalerRecovery::Rollback
            } else {
                UpscalerRecovery::SerialReset
            },
        })
    }
    fn prepare(
        &mut self,
        _: &wgpu::Device,
        p: &ExternalUpscalerPlan,
    ) -> Result<ExternalUpscalerInstance, Error> {
        self.0.events.borrow_mut().push("prepare");
        self.0.check(Stage::Prepare)?;
        if self.0.failure.get() == Some(Error::PrepareFailed) {
            return Err(Error::PrepareFailed);
        }
        Ok(ExternalUpscalerInstance {
            epoch: p.view.epoch,
            backend_generation: p.backend_generation,
            id: 1,
        })
    }
    fn encode(
        &mut self,
        instance: ExternalUpscalerInstance,
        encoder: &mut wgpu::CommandEncoder,
        frame: ExternalUpscalerFrame<'_>,
    ) -> Result<ExternalUpscalerAttempt, Error> {
        self.0.events.borrow_mut().push("encode");
        assert_eq!(frame.motion.format, F::Rgba16Float);
        encoder.insert_debug_marker("external fake");
        self.0.resets.borrow_mut().push(frame.reset);
        self.0.check(Stage::Encode)?;
        if self.0.failure.get() == Some(Error::EncodeFailed) {
            return Err(Error::EncodeFailed);
        }
        Ok(ExternalUpscalerAttempt { instance, id: 2 })
    }
    fn settle(&mut self, _: ExternalUpscalerAttempt, o: ExternalUpscalerOutcome) {
        self.0.events.borrow_mut().push(match o {
            ExternalUpscalerOutcome::Committed(_) => "commit",
            _ => "abort",
        });
    }
    fn retire_view(&mut self, _: ExternalUpscalerInstance) {
        self.0.events.borrow_mut().push("retire");
    }
    fn reset_device(&mut self, _: GpuEpoch) {
        self.0.events.borrow_mut().push("reset");
    }
}
fn noop() -> GpuContext {
    let mut d = wgpu::InstanceDescriptor::new_without_display_handle();
    d.backends = wgpu::Backends::NOOP;
    d.backend_options.noop = wgpu::NoopBackendOptions::enabled();
    GpuContext::request(wgpu::Instance::new(d), None).unwrap()
}
fn plan_for(gpu: &GpuContext) -> ExternalUpscalerPlan {
    let epoch = gpu.epoch();
    let view = TemporalViewId {
        epoch,
        source: RenderFrameSourceGeneration::try_acquire().unwrap(),
        target: RenderTarget::PrimaryWindow,
        registration_generation: 1,
        view_id: RenderViewId::try_acquire().unwrap(),
    };
    let extent = Extent2d::new(4, 4).unwrap();
    let spec = |format| UpscalerTextureSpec {
        format,
        usage: U::TEXTURE_BINDING | U::RENDER_ATTACHMENT,
    };
    let hdr = spec(F::Rgba16Float);
    let request = ExternalUpscalerRequest {
        adapter: gpu.adapter_facts(),
        epoch,
        display: extent,
        max_render: extent,
        scale: 0.5..=1.,
        resources: UpscalerResources {
            color: hdr,
            motion: hdr,
            depth: spec(F::Depth32Float),
            reactive: spec(F::R8Unorm),
            exposure: None,
            output: hdr,
        },
        motion: MotionVectorConvention::CurrentMinusPreviousUv,
        hdr: UpscalerHdrDomain::SceneLinearPremultiplied,
    };
    ExternalUpscalerPlan {
        view,
        backend_generation: 1,
        quality_mode: 0,
        admitted: request,
        private_bytes: 32,
        max_in_flight: 2,
        recovery: UpscalerRecovery::SerialReset,
    }
}
struct Fixture {
    gpu: GpuContext,
    plan: ExternalUpscalerPlan,
    trace: Rc<Trace>,
    passes: RenderPassRegistry,
    session: ExternalSession,
    tx: HistoryTransactions,
    batch: ExternalRetryBatch,
}
impl Fixture {
    fn new() -> Self {
        let gpu = noop();
        let trace = Rc::new(Trace::default());
        let mut registry = ExternalUpscalerRegistry::new();
        registry.register(Box::new(Fake(trace.clone(), 7))).unwrap();
        registry
            .register(Box::new(Fake(Rc::new(Trace::default()), 8)))
            .unwrap();
        let mut passes = RenderPassRegistry::default();
        let session = registry.install_managed(&mut passes).unwrap();
        Self {
            plan: plan_for(&gpu),
            tx: HistoryTransactions::new(gpu.epoch()),
            gpu,
            trace,
            passes,
            session,
            batch: ExternalRetryBatch::default(),
        }
    }
    fn prepare(&self) -> Result<(ReconstructionMode, Option<Error>), WgpuRenderError> {
        self.session
            .prepare(self.gpu.device(), 7, &self.plan, 0.016, &self.batch)
    }
    fn admit(&self) {
        assert_eq!(
            self.prepare().unwrap(),
            (ReconstructionMode::External(7), None)
        );
    }
    fn encode(
        &mut self,
        size: u32,
        reset: TemporalReset,
    ) -> Result<HistoryTransactionId, WgpuRenderError> {
        let view = self.plan.view;
        let extent = self.plan.admitted.display;
        let display = ImageRegion::full(extent).unwrap();
        let region =
            ImageRegion::new(ViewportRect::new(0, 0, size, size).unwrap(), extent).unwrap();
        let tex = |fmt| texture(&self.gpu, fmt, 4, 4, &[]);
        let [color, out, velocity] = std::array::from_fn(|_| tex(F::Rgba16Float));
        let depth = tex(F::Depth32Float);
        let mask = tex(F::R8Unorm);
        let mut resolved = ResolvedViewPlan::native(ViewResolution::new(display, region).unwrap());
        resolved.reset = reset;
        resolved.reconstruction = ReconstructionMode::External(7);
        let id = self
            .tx
            .reserve(view, HistoryVersionPoolConfig { max_in_flight: 2 }, vec![])
            .unwrap();
        resolved.transaction = self.tx.handle(id);
        let requirements = self
            .passes
            .reconstruction()
            .unwrap()
            .requirements(&resolved)
            .unwrap();
        assert!(requirements.history.is_none());
        assert_eq!(requirements.output, F::Rgba16Float);
        let binding = Reconstruct {
            view,
            plan: resolved,
            color: bound(&color, region),
            output: bound(&out, display),
            temporal: Some(TemporalBinding {
                history: ReconstructionHistoryBinding::External,
                inputs: TemporalInputs {
                    depth: bound(&depth, region),
                    motion: bound(&velocity, region),
                    reactive: bound(&mask, region),
                    exposure: TemporalExposure {
                        scene_pre_exposure: 1.,
                        previous_pre_exposure: 1.,
                        display_exposure: None,
                    },
                },
            }),
        };

        let mut encoder = self.gpu.create_command_encoder("external fixture");
        if let Err(e) = self
            .passes
            .record_reconstruction(self.gpu.device(), &mut encoder, binding)
        {
            assert!(self.tx.abort(id, &mut self.passes));
            assert!(self.tx.retire(id, &mut self.passes));
            return Err(e);
        }
        assert!(self.tx.record(id));
        Ok(id)
    }
    fn submit(&mut self, id: HistoryTransactionId) {
        let ticket = SubmissionTicket {
            epoch: id.epoch,
            serial: id.serial + 100,
        };
        assert!(self.tx.submit(id, ticket));
        self.passes.submitted(id, ticket);
        assert!(!self.session.submitted(id, ticket));
    }
}

#[test]
fn rollback_abort_keeps_submission_lease_until_physical_retirement() {
    let mut f = Fixture::new();
    f.trace.rollback.set(true);
    f.plan.recovery = UpscalerRecovery::Rollback;
    f.admit();
    let id = f.encode(4, TemporalReset::NONE).unwrap();
    f.submit(id);
    assert!(f.tx.abort(id, &mut f.passes));
    assert_eq!(f.trace.count("abort"), 1);
    assert!(matches!(
        f.session.retire_view(f.plan.view),
        Err(WgpuRenderError::GpuBoundaryBusy)
    ));
    assert!(f.tx.retire(id, &mut f.passes));
    assert_eq!(f.trace.count("retire"), 0);
    f.session.retire_view(f.plan.view).unwrap();
    assert_eq!(f.trace.count("retire"), 1);
}

#[test]
fn e22_external_replans_serializes_and_retires() {
    let mut f = Fixture::new();
    for error in [Error::Unavailable, Error::Unsupported, Error::PrepareFailed] {
        f.trace.failure.set(Some(error));
        assert_eq!(
            f.prepare().unwrap(),
            (ReconstructionMode::BuiltinTier0, Some(error))
        );
    }
    f.trace.failure.set(Some(Error::EncodeFailed));
    f.admit();
    assert!(matches!(
        f.encode(4, TemporalReset::NONE),
        Err(WgpuRenderError::Pass(_))
    ));
    assert_eq!(f.trace.count("retire"), 1);
    f.trace.failure.set(None);
    for _ in 0..2 {
        assert_eq!(
            f.prepare().unwrap(),
            (ReconstructionMode::BuiltinTier0, Some(Error::EncodeFailed))
        );
    }
    f.batch = ExternalRetryBatch::default();
    f.admit();
    let id = f.encode(4, TemporalReset::NONE).unwrap();
    assert!(matches!(f.prepare(), Err(WgpuRenderError::GpuBoundaryBusy)));
    f.submit(id);
    assert!(f.tx.abort(id, &mut f.passes));
    assert_eq!(f.trace.count("abort"), 1);
    assert_eq!(f.trace.count("retire"), 1);
    assert!(matches!(f.prepare(), Err(WgpuRenderError::GpuBoundaryBusy)));
    assert!(matches!(
        f.session.retire_view(f.plan.view),
        Err(WgpuRenderError::GpuBoundaryBusy)
    ));
    f.passes.abort(id);
    assert!(f.tx.retire(id, &mut f.passes));
    f.passes.retire(id);
    assert_eq!(f.trace.count("retire"), 2);
    assert_eq!(f.trace.count("abort"), 1);

    // Submission failure before a ticket exists can release the instance immediately.
    f.admit();
    let lighting = TemporalReset {
        lighting: true,
        ..TemporalReset::NONE
    };
    let id = f.encode(4, lighting).unwrap();
    assert!(f.tx.abort(id, &mut f.passes));
    assert_eq!(f.trace.count("retire"), 3);
    assert!(f.tx.retire(id, &mut f.passes));
    f.admit();
    let id = f.encode(4, TemporalReset::NONE).unwrap();
    f.submit(id);
    assert!(f.tx.commit(id, &mut f.passes));
    assert!(f.tx.retire(id, &mut f.passes));
    assert_eq!(f.trace.count("commit"), 1);
    f.admit();
    let id = f.encode(4, TemporalReset::NONE).unwrap();
    assert_eq!(
        *f.trace.resets.borrow(),
        [
            TemporalReset::NONE,
            TemporalReset::UPSCALER_ONLY,
            TemporalReset::LIGHTING_AND_UPSCALER,
            TemporalReset::UPSCALER_ONLY,
            TemporalReset::NONE
        ]
    );
    f.submit(id);
    f.passes.clear_caches(id.epoch);
    assert!(f.tx.abort(id, &mut f.passes));
    assert!(f.tx.retire(id, &mut f.passes));
    assert_eq!(f.trace.count("retire"), 4);
    assert_eq!(f.trace.count("abort"), 3);
    assert_eq!(f.trace.count("reset"), 1);
}

#[test]
fn e22_serial_backend_reserves_one_view_before_encoding() {
    let mut f = Fixture::new();
    f.admit();
    let first = f.plan.view;
    f.plan.view.view_id = nara_render_core::RenderViewId::try_acquire().unwrap();
    assert_eq!(
        f.prepare().unwrap(),
        (ReconstructionMode::BuiltinTier0, Some(Error::Unavailable))
    );
    f.plan.view = first;
    f.admit();
    f.batch = ExternalRetryBatch::default();
    let id = f.encode(4, TemporalReset::NONE).unwrap();
    assert!(f.tx.abort(id, &mut f.passes));
    assert!(f.tx.retire(id, &mut f.passes));
}

#[test]
fn e22_retry_is_specific_to_batch_backend_and_generation() {
    let mut f = Fixture::new();
    f.admit();
    f.trace.failure.set(Some(Error::EncodeFailed));
    assert!(f.encode(4, TemporalReset::NONE).is_err());
    f.trace.failure.set(None);
    assert_eq!(
        f.session
            .prepare(f.gpu.device(), 8, &f.plan, 0.016, &f.batch)
            .unwrap(),
        (ReconstructionMode::External(8), None)
    );
    f.plan.backend_generation += 1;
    f.admit();
    f.plan.backend_generation -= 1;
    assert_eq!(
        f.prepare().unwrap(),
        (ReconstructionMode::BuiltinTier0, Some(Error::EncodeFailed))
    );
    f.batch = ExternalRetryBatch::default();
    f.admit();
    f.session.retire_view(f.plan.view).unwrap();
    assert_eq!(f.trace.count("retire"), 3);
}

#[test]
fn e22_quantized_minimum_is_checked_before_prepare_and_encode() {
    let mut f = Fixture::new();
    // 4 * 0.75 rounds to 3, then quantizes to 2.
    f.plan.admitted.scale = 0.75..=1.;
    f.trace.minimum.set(Extent2d::new(3, 3));
    assert_eq!(
        f.prepare().unwrap(),
        (ReconstructionMode::BuiltinTier0, Some(Error::Unsupported))
    );
    assert_eq!(f.trace.count("prepare"), 0);
    f.trace.minimum.set(None);
    f.admit();
    assert!(matches!(
        f.encode(1, TemporalReset::NONE),
        Err(WgpuRenderError::InvalidTarget(_))
    ));
    assert_eq!(f.trace.count("encode"), 0);
    let id = f.encode(2, TemporalReset::NONE).unwrap();
    assert!(f.tx.abort(id, &mut f.passes));
    assert!(f.tx.retire(id, &mut f.passes));
}

#[test]
fn e22_device_lost_propagates_and_stale_callbacks_cannot_settle_a_new_epoch() {
    for stage in [Stage::Probe, Stage::Prepare, Stage::Encode] {
        let mut f = Fixture::new();
        f.admit();
        let old = f.gpu.epoch();
        f.trace.lost_at.set(Some(stage));
        if stage == Stage::Encode {
            assert!(matches!(
                f.encode(4, TemporalReset::NONE),
                Err(WgpuRenderError::DeviceLost)
            ));
        } else {
            if stage == Stage::Prepare {
                f.plan.backend_generation += 1;
            }
            assert!(matches!(f.prepare(), Err(WgpuRenderError::DeviceLost)));
        }
        f.passes.clear_caches(old);
        assert_eq!(f.trace.count("reset"), 1);
        assert_eq!(f.trace.count("retire"), 1);
        assert_eq!(f.trace.events.borrow().last(), Some(&"reset"));
        f.trace.lost_at.set(None);
        f.gpu = noop();
        f.plan.view.epoch = f.gpu.epoch();
        f.plan.admitted.epoch = f.gpu.epoch();
        f.plan.admitted.adapter = f.gpu.adapter_facts();
        f.tx = HistoryTransactions::new(f.gpu.epoch());
        f.admit();
        let id = f.encode(4, TemporalReset::NONE).unwrap();
        let stale = HistoryTransactionId { epoch: old, ..id };
        assert_ne!(id, stale);
        assert!(!f.session.submitted(
            stale,
            SubmissionTicket {
                epoch: old,
                serial: 100
            }
        ));
        f.submit(id);
        f.passes.abort(stale);
        f.passes.retire(stale);
        f.passes.commit(stale);
        assert_eq!(f.trace.count("abort"), 0);
        assert_eq!(f.trace.count("commit"), 0);
        assert!(f.tx.commit(id, &mut f.passes));
        assert!(f.tx.retire(id, &mut f.passes));
        f.session.retire_view(f.plan.view).unwrap();
        assert_eq!(f.trace.count("commit"), 1);
        assert_eq!(f.trace.count("retire"), 2);
    }
}
