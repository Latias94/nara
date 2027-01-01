use nara_app::RuntimeInstance;
use nara_ecs::Resource;
use nara_render_core::{
    RenderFrameTarget, RenderPresentationStamp, WorldInputMapping2d,
    gpu::{GpuWorkStatus, RenderFrameOutput, Renderer, WgpuRenderError},
    world_pointer::{clear_presented_window_frame, publish_presented_world_frame},
};
use nara_window::{
    LifecycleEvent as Event, LifecycleStateMachine as Lifecycle, PrimaryWindow, TransitionOutcome,
    Window,
    backend::{WindowPresentationStamp, WindowSurfaceStamp},
};

use super::{OffscreenRunner, OffscreenRunnerError};
use nara_window::{RecoveryPhase as Phase, RecoveryResult};
use std::num::NonZeroU64;

impl OffscreenRunner {
    pub fn gpu_recovery(&self) -> crate::GpuRecoveryStats {
        self.transition.history.stats
    }
    pub(super) fn maintain_recovery(
        &mut self,
        now: std::time::Instant,
    ) -> Result<(), OffscreenRunnerError> {
        let machine = self.runtime.world().get_resource::<Lifecycle>();
        if let Some(machine) = machine {
            machine.advance_clock(now);
        }
        let before = self.gpu_recovery();
        let active = machine.is_none_or(|m| {
            m.gpu().phase == Phase::Available
                && m.application() == nara_window::ApplicationPhase::Active
        });
        self.transition.history.tick(now, active);
        if before != self.gpu_recovery() {
            let outcome = self.runtime.with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    world.insert_resource(self.transition.history.stats);
                    if before.breaker != self.transition.history.stats.breaker {
                        crate::install_render_config(world, self.renderer.context());
                    }
                })
            })?;
            if let Some(fault) = outcome.post_operation_fault {
                return Err(nara_app::RuntimeScopeError::Faulted { fault }.into());
            }
        }
        #[cfg(any(
            feature = "render-diagnostics",
            all(
                feature = "dev-runtime",
                any(windows, target_os = "linux", target_os = "macos")
            )
        ))]
        if before != self.gpu_recovery() {
            self.sync_health()?;
        }
        if self
            .runtime
            .world()
            .get_resource::<Lifecycle>()
            .is_some_and(|m| m.gpu().phase == Phase::WaitingForRetirement)
        {
            self.record_device_loss(now)?;
        }
        Ok(())
    }

    /// Run only at submission boundaries, after the previous frame has been
    /// committed or discarded. No device is replaced under a pending frame.
    pub(super) fn recover_window(&mut self) -> Result<(), OffscreenRunnerError> {
        self.recover_window_at(std::time::Instant::now, |requirements, passes| {
            Self::request_gpu_for_passes(None, Some(requirements), passes)
        })
    }
    fn recover_window_at(
        &mut self,
        mut clock: impl FnMut() -> std::time::Instant,
        request: impl FnOnce(
            super::GpuDeviceRequirements,
            &super::RenderPassRegistry,
        ) -> Result<super::GpuContext, WgpuRenderError>,
    ) -> Result<(), OffscreenRunnerError> {
        let now = clock();
        self.maintain_recovery(now)?;
        let Some(window) = self
            .window
            .as_ref()
            .and_then(|b| b.window.as_ref())
            .map(|w| w.id)
        else {
            return Ok(());
        };
        let machine = self.runtime.world().resource::<Lifecycle>();
        let Some(state) = machine.window(window) else {
            return Err(OffscreenRunnerError::WindowSuspended);
        };
        if state.closing
            || self.runtime.simulation_availability() == nara_app::SimulationAvailability::Closing
        {
            return Err(OffscreenRunnerError::WindowSuspended);
        }
        if machine.gpu().phase == Phase::WaitingForRetirement
            || state.recovery.phase == Phase::WaitingForRetirement
        {
            let device = machine.gpu().phase == Phase::WaitingForRetirement;

            let outcome = self.runtime.with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    self.renderer.on_surface_invalidated(world, window);
                    if device {
                        self.transition.retire(world, &mut self.renderer)?;
                    }
                    clear_presented_window_frame(world, window);
                    world.remove_resource::<OffscreenWindowPresentation>();
                    Ok::<(), WgpuRenderError>(())
                })
            })?;
            outcome.output?;
            if let Some(fault) = outcome.post_operation_fault {
                return Err(nara_app::RuntimeScopeError::Faulted { fault }.into());
            }
            let machine = self.runtime.world().resource::<Lifecycle>();
            if device {
                machine.graphics_retired([window])?;
            } else if let Some(ticket) = state.recovery.scheduled {
                machine.record(Event::RecoveryFinished {
                    ticket,
                    result: RecoveryResult::Retired,
                })?;
            }
        }
        let machine = self.runtime.world().resource::<Lifecycle>();
        if let Some(fault) = self.transition.history.stats.fault {
            return Err(fault.into());
        }
        if let Some(ticket) = machine.dispatch_due(machine.gpu().scheduled)? {
            let requirements = self
                .runtime
                .world()
                .get_resource::<super::GpuDeviceRequirements>()
                .cloned()
                .unwrap_or_default();
            let gpu = match self.transition.history.requirements(requirements) {
                Ok(req) => match request(
                    req,
                    self.transition.passes().unwrap_or(self.renderer.passes()),
                ) {
                    Ok(gpu) if !gpu.is_lost() => Some(gpu),
                    Err(WgpuRenderError::DeviceRequirements(_))
                        if self.gpu_recovery().breaker == crate::GpuBreakerState::Degraded =>
                    {
                        self.transition.history.incompatible();
                        None
                    }
                    _ => None,
                },
                Err(_) => None,
            };
            let Some(gpu) = gpu else {
                let outcome = self.runtime.with_driver_scope(|scope| {
                    scope.with_world_mut(|world| {
                        self.transition.history.fail_request(world, Some(ticket))
                    })
                })?;
                outcome.output?;
                if let Some(fault) = outcome.post_operation_fault {
                    return Err(nara_app::RuntimeScopeError::Faulted { fault }.into());
                }
                return Err(self
                    .gpu_recovery()
                    .fault
                    .map_or(OffscreenRunnerError::WindowSuspended, Into::into));
            };
            let epoch = gpu.epoch().nonzero();
            if machine.record(Event::RecoveryFinished {
                ticket,
                result: RecoveryResult::Recovered(epoch),
            })? != TransitionOutcome::Recovered
            {
                gpu.retire()?;
                drop(gpu);
                machine.record(Event::RecoveryFinished {
                    ticket,
                    result: RecoveryResult::Retired,
                })?;
                return Err(OffscreenRunnerError::WindowSuspended);
            }

            self.transition.history.install(epoch.get(), clock());
            self.readback = Default::default();

            let outcome = self.runtime.with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    world.insert_resource(self.transition.history.stats);
                    self.renderer = self.transition.install(world, gpu);
                })
            })?;
            if let Some(fault) = outcome.post_operation_fault {
                return Err(nara_app::RuntimeScopeError::Faulted { fault }.into());
            }
            self.sync_pressure();
            #[cfg(any(
                feature = "render-diagnostics",
                all(
                    feature = "dev-runtime",
                    any(windows, target_os = "linux", target_os = "macos")
                )
            ))]
            {
                self.pressure_epoch = Some(epoch.get());
                self.sync_health()?;
            }
        }
        let machine = self.runtime.world().resource::<Lifecycle>();
        if let Some(ticket) =
            machine.dispatch_due(machine.window(window).and_then(|w| w.recovery.scheduled))?
        {
            let binding = ticket
                .source_binding
                .unwrap_or_default()
                .checked_add(1)
                .and_then(NonZeroU64::new)
                .ok_or(nara_window::LifecycleError::SerialExhausted)?;
            machine.record(Event::RecoveryFinished {
                ticket,
                result: RecoveryResult::Recovered(binding),
            })?;
        }
        if machine.gpu().phase == Phase::Exhausted {
            return Err(WgpuRenderError::DeviceLost.into());
        }
        if !machine.can_acquire(window) {
            return Err(OffscreenRunnerError::WindowSuspended);
        }
        Ok(())
    }
}

/// The most recent completed frame of a logical window backed by an offscreen image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Resource)]
pub struct OffscreenWindowPresentation {
    pub window: WindowPresentationStamp,
    pub render: RenderPresentationStamp,
}

#[derive(Default)]
pub(super) struct WindowBacking {
    pub(super) window: Option<Window>,
    revision: Option<u64>,
    entity: Option<nara_ecs::Entity>,
    active: bool,
    resume: u64,
}

impl WindowBacking {
    pub(super) fn refresh(
        &mut self,
        runtime: &mut RuntimeInstance,
        renderer: &mut Renderer,
    ) -> Result<(), OffscreenRunnerError> {
        if let Some(id) = self.observe(runtime)? {
            runtime.with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    renderer.on_surface_invalidated(world, id);
                    clear_presented_window_frame(world, id);
                    world.remove_resource::<OffscreenWindowPresentation>();
                })
            })?;
        }
        Ok(())
    }
    // Revisions survive intervening viewport updates even if extent A returns
    // before the GPU completes the original submission.
    fn observe(
        &mut self,
        runtime: &RuntimeInstance,
    ) -> Result<Option<nara_window::WindowId>, OffscreenRunnerError> {
        let mut invalidated = None;
        let mut windows = runtime
            .world()
            .iter_entities()
            .filter(|e| e.contains::<PrimaryWindow>() && e.contains::<Window>());
        let current = windows.next().filter(|_| windows.next().is_none());
        let entity = current.as_ref().map(|e| e.id());
        let window = current.and_then(|e| e.get::<Window>().cloned());
        let revision = window
            .as_ref()
            .and_then(|w| {
                runtime
                    .world()
                    .get_resource::<nara_window::WindowViewportRegistry>()?
                    .get(w.id)
            })
            .map(|m| m.geometry_revision);
        let active = !matches!(
            runtime.simulation_availability(),
            nara_app::SimulationAvailability::Suspended | nara_app::SimulationAvailability::Closing
        );
        let resume = runtime.resume_simulation_report().resume_serial;
        let replaced = self.entity != entity
            || self.window.as_ref().map(|w| w.id) != window.as_ref().map(|w| w.id);
        let machine = runtime.world().resource::<Lifecycle>();
        if machine.application() == nara_window::ApplicationPhase::Starting {
            machine.record(Event::ApplicationResumed)?;
        }
        if replaced
            && let Some(old) = &self.window
            && let Some(state) = machine.window(old.id).filter(|w| !w.closing)
        {
            machine.record(Event::WindowCloseCommitted {
                window: old.id,
                generation: state.generation,
            })?;
        }
        if self.resume != resume || self.active && !active {
            // A full suspend/resume can occur between submission and completion.
            if machine.application() == nara_window::ApplicationPhase::Active {
                machine.record(Event::ApplicationSuspended)?;
            }
            if active {
                machine.record(Event::ApplicationResumed)?;
            }
        } else if active
            && !self.active
            && self.entity.is_some()
            && machine.application() == nara_window::ApplicationPhase::Suspended
        {
            machine.record(Event::ApplicationResumed)?;
        }
        if let Some(current) = &window {
            let window = current.id;
            if machine.window(window).is_none_or(|w| w.closing && replaced) {
                machine.record(Event::WindowCreated {
                    window,
                    generation: nara_window::WindowGeneration::allocate()?,
                })?;
            }
            if let Some(state) = machine.window(window).filter(|w| !w.closing) {
                let metrics = runtime
                    .world()
                    .get_resource::<nara_window::WindowViewportRegistry>()
                    .and_then(|r| r.get(window))
                    .copied()
                    .filter(|m| m.resolution == current.resolution)
                    .or_else(|| {
                        nara_window::WindowViewportMetrics::from_resolution(
                            current.resolution,
                            state.geometry_revision,
                        )
                        .ok()
                    })
                    .ok_or(OffscreenRunnerError::WindowSuspended)?;
                if machine.viewport(window) != Some(metrics) {
                    machine.record(Event::ViewportChanged {
                        window,
                        generation: state.generation,
                        metrics,
                    })?;
                }
                if state.focused != current.focused {
                    machine.record(Event::FocusChanged {
                        window,
                        focused: current.focused,
                    })?;
                }
                if state.surface_generation.is_none() {
                    machine.record(Event::SurfaceBound {
                        stamp: WindowSurfaceStamp::offscreen(
                            window,
                            runtime.generation().get(),
                            metrics.geometry_revision,
                        ),
                    })?;
                }
            }
        }
        self.entity = entity;
        if replaced
            || self.revision != revision
            || self.resume != resume
            || self.active != active
            || self.window.as_ref().map(|w| w.resolution) != window.as_ref().map(|w| w.resolution)
        {
            self.active = active;
            self.resume = resume;
            self.revision = revision;
            invalidated = self.window.as_ref().map(|w| w.id);
        }
        self.window = window;
        Ok(invalidated)
    }
    pub(super) fn acquire(
        &self,
        runtime: &RuntimeInstance,
        epoch: std::num::NonZeroU64,
    ) -> Result<nara_window::PresentationPermit, OffscreenRunnerError> {
        let machine = runtime.world().resource::<Lifecycle>();
        if machine.snapshot(None).gpu_epoch.is_none() {
            machine.record(Event::DeviceAvailable { epoch })?;
        }
        let window = self
            .window
            .as_ref()
            .ok_or(OffscreenRunnerError::WindowSuspended)?;
        let id = window.id;
        // A component can change before First publishes its new revision.
        if !self.active
            || machine.snapshot(None).gpu_epoch != Some(epoch)
            || machine
                .viewport(id)
                .is_none_or(|m| m.resolution != window.resolution)
        {
            return Err(OffscreenRunnerError::WindowSuspended);
        }
        machine
            .acquire(id)
            .map_err(|_| OffscreenRunnerError::WindowSuspended)
    }
    pub(super) fn discard(
        &self,
        runtime: &RuntimeInstance,
        permit: nara_window::PresentationPermit,
    ) {
        runtime.world().resource::<Lifecycle>().discard(permit);
    }
    fn confirm(
        &self,
        runtime: &RuntimeInstance,
        permit: nara_window::PresentationPermit,
        epoch: std::num::NonZeroU64,
        stamp: WindowPresentationStamp,
    ) -> bool {
        self.active
            && stamp.gpu_epoch == epoch
            && runtime
                .world()
                .resource::<Lifecycle>()
                .record(Event::PresentationConfirmed { permit, stamp })
                == Ok(TransitionOutcome::Applied)
    }

    pub(super) fn commit(
        &mut self,
        runtime: &mut RuntimeInstance,
        renderer: &mut Renderer,
        frame: &super::OffscreenFrame,
        output: &mut RenderFrameOutput,
        valid: bool,
    ) -> Result<bool, OffscreenRunnerError> {
        self.refresh(runtime, renderer)?;
        let Some(packet) = frame
            .0
            .packets()
            .iter()
            .find(|packet| packet.presentation_window().is_some())
        else {
            return Ok(false);
        };
        let window = packet
            .presentation_window()
            .expect("window packet has geometry");
        let Some(permit) = frame.1 else {
            return Ok(false);
        };
        let Some(presented) = output.report.presented_packet(packet.target()) else {
            self.discard(runtime, permit);
            return Ok(false);
        };
        let RenderFrameTarget::Image(_) = presented.target() else {
            unreachable!("offscreen packet has an image backing")
        };
        let render = presented.presentation_stamp();
        let stamp = WindowPresentationStamp {
            surface: permit.surface(),
            gpu_epoch: output.report.ticket.ticket().epoch.nonzero(),
            frame_index: render.frame_index,
            presentation_sequence: permit.acquisition_serial().get(),
            external_texture_revision: None,
        };
        let context = renderer.context().clone();
        let confirmed = (|| {
            if !valid
                || output.report.ticket.status() != GpuWorkStatus::Complete
                || window.id != stamp.surface.window
            {
                return Ok(false);
            }
            let boundary = context.owner()?;
            context.check_device_health(&boundary)?;
            Ok::<_, WgpuRenderError>(self.confirm(
                runtime,
                permit,
                context.epoch().nonzero(),
                stamp,
            ))
        })();
        if !matches!(confirmed, Ok(true)) {
            self.discard(runtime, permit);
            renderer
                .passes_mut()
                .discard_window_submission(window.id, render);
            confirmed?;
            return Ok(false);
        }
        let outcome = runtime.with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                renderer
                    .present_window(world, &mut output.report, packet.target())
                    .inspect_err(|_| {
                        world.resource::<Lifecycle>().withdraw_presentation(stamp);
                        clear_presented_window_frame(world, window.id);
                        world.remove_resource::<OffscreenWindowPresentation>();
                    })?;
                let presented = output
                    .report
                    .presented_packet(packet.target())
                    .expect("committed window");
                publish_presented_world_frame(
                    world,
                    presented,
                    Some(WorldInputMapping2d::identity()),
                );
                world.insert_resource(OffscreenWindowPresentation {
                    window: stamp,
                    render,
                });
                Ok::<(), WgpuRenderError>(())
            })
        })?;
        outcome.output?;
        if let Some(fault) = outcome.post_operation_fault {
            return Err(nara_app::RuntimeScopeError::Faulted { fault }.into());
        }
        Ok(true)
    }
}

#[test]
fn offscreen_submission_rejects_unobserved_a_b_a_and_resume() {
    use nara_window::{WindowPlugin, WindowResolution, WindowViewportMetrics, set_window_viewport};
    let mut app = nara_app::App::new();
    app.add_plugin(WindowPlugin::default()).unwrap();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    let mut backing = WindowBacking::default();
    backing.observe(&runtime).unwrap();
    let epoch = std::num::NonZeroU64::MIN;
    let window = backing.window.clone().unwrap();
    let res = window.resolution;
    let stamp = |p: nara_window::PresentationPermit| WindowPresentationStamp {
        surface: p.surface(),
        gpu_epoch: epoch,
        frame_index: 1,
        presentation_sequence: p.acquisition_serial().get(),
        external_texture_revision: None,
    };
    for direct_event in [false, true] {
        let p = backing.acquire(&runtime, epoch).unwrap();
        runtime
            .with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    for resolution in [
                        WindowResolution::new(res.physical_width + 1, res.physical_height),
                        res,
                    ] {
                        if direct_event {
                            nara_window::apply_window_event(
                                world,
                                &nara_window::WindowEvent::Resized {
                                    window_id: window.id,
                                    resolution,
                                },
                            );
                        } else {
                            assert!(
                                set_window_viewport(
                                    world,
                                    window.id,
                                    WindowViewportMetrics::from_resolution(resolution, 0).unwrap()
                                )
                                .unwrap()
                            );
                        }
                    }
                })
            })
            .unwrap();
        assert_eq!(backing.observe(&runtime).unwrap(), Some(window.id));
        assert_eq!(backing.window.as_ref().unwrap().resolution, res);
        assert!(!backing.confirm(&runtime, p, epoch, stamp(p)));
    }
    let p = backing.acquire(&runtime, epoch).unwrap();
    runtime.suspend_simulation().unwrap();
    runtime
        .resume_simulation(std::time::Duration::from_secs(30))
        .unwrap();
    backing.observe(&runtime).unwrap();
    assert!(!backing.confirm(&runtime, p, epoch, stamp(p)));
    let fresh = backing.acquire(&runtime, epoch).unwrap();
    assert!(backing.confirm(&runtime, fresh, epoch, stamp(fresh)));
    assert!(!backing.confirm(&runtime, fresh, epoch, stamp(fresh)));
}

#[cfg(test)]
fn noop() -> super::GpuContext {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = wgpu::Backends::NOOP;
    descriptor.backend_options.noop = wgpu::NoopBackendOptions::enabled();
    descriptor.backend_options.noop.features = Some(wgpu::Features::empty());
    super::GpuContext::request(wgpu::Instance::new(descriptor), None).unwrap()
}

#[test]
fn image_only_records_loss_without_window_or_lifecycle() {
    let mut app = nara_app::App::new();
    app.add_plugins(nara_render_core::RenderPlugin::default())
        .unwrap();
    use std::sync::{Arc, OnceLock, Weak};
    #[derive(Default)]
    struct Loss(OnceLock<Weak<dyn Fn() + Send + Sync>>);
    impl nara_render_core::gpu::GpuDeviceErrors for Loss {
        fn observe_error(&self, _: &mut u64) -> Option<String> {
            None
        }
        fn on_device_lost(&self, observer: &Arc<dyn Fn() + Send + Sync>) {
            self.0.set(Arc::downgrade(observer)).unwrap();
        }
    }
    let loss = Arc::new(Loss::default());
    let owner = noop();
    let gpu = super::GpuContext::from_shared(
        owner.instance().clone(),
        owner.adapter().clone(),
        owner.device().clone(),
        owner.queue().clone(),
        loss.clone(),
    );
    let mut runner = OffscreenRunner::new(gpu, app, None, Default::default()).unwrap();
    assert!(runner.window.is_none());
    runner
        .runtime
        .drive(std::time::Duration::from_millis(16))
        .unwrap();
    let (index, frame) = runner.capture_frame().unwrap();
    let (frame, output) = runner.submit_captured(index, frame).unwrap();
    let notify = loss.0.get().unwrap().upgrade().unwrap();
    notify();
    assert!(
        runner
            .complete(
                frame,
                output,
                std::time::Duration::ZERO,
                Err(WgpuRenderError::DeviceLost),
                false,
            )
            .is_err()
    );
    #[cfg(feature = "render-diagnostics")]
    {
        let h = runner
            .runtime
            .world()
            .resource::<nara_render_core::gpu::RenderDiagnostics>()
            .health()
            .unwrap();
        assert_eq!(h.device_losses.value(), Some(&1));
        assert_eq!(h.gpu_pressure, Default::default());
    }
    runner.refresh_window().unwrap();
    runner.refresh_window().unwrap();
    assert_eq!(runner.gpu_recovery().device_losses, 1);
    assert_eq!(runner.gpu_recovery().recent_device_losses, 1);
    assert_eq!(
        *runner.runtime.world().resource::<crate::GpuRecoveryStats>(),
        runner.gpu_recovery()
    );
}

#[test]
fn g13_offscreen_retires_three_epochs_and_stops_requesting() {
    use crate::{GpuBreakerState, GpuRecoveryFault, GpuRecoveryStats};
    let mut app = nara_app::App::new();
    app.add_plugin(nara_window::WindowPlugin::default())
        .unwrap();
    app.add_plugins(nara_render_core::RenderPlugin::default())
        .unwrap();
    let mut runner = OffscreenRunner::new_window(noop(), app, Default::default()).unwrap();
    let mut now = std::time::Instant::now();
    for loss in 1..=3 {
        let epoch = runner.renderer.context().epoch().nonzero();
        runner
            .runtime
            .world()
            .resource::<Lifecycle>()
            .record(Event::DeviceLost { epoch })
            .unwrap();
        let result = runner.recover_window_at(|| now, |_, _| panic!("request before retirement"));
        let stats = runner.gpu_recovery();
        assert_eq!(stats.device_losses, loss);
        assert_eq!(stats.device_recoveries, loss - 1);
        assert_eq!(
            *runner.runtime.world().resource::<GpuRecoveryStats>(),
            stats
        );
        assert!(runner.transition.passes().is_some());
        now += std::time::Duration::from_secs(1);
        if loss == 3 {
            assert_eq!(stats.breaker, GpuBreakerState::Open);
            assert!(
                matches!(result, Err(OffscreenRunnerError::Recovery(GpuRecoveryFault::RepeatedDeviceLoss { last_epoch, .. })) if last_epoch == epoch.get())
            );
            assert!(
                runner
                    .recover_window_at(|| now, |_, _| panic!("request after breaker opened"))
                    .is_err()
            );
        } else {
            assert!(matches!(result, Err(OffscreenRunnerError::WindowSuspended)));
            runner
                .recover_window_at(
                    || now,
                    |req, _| {
                        if loss == 2 {
                            assert!(req.optional_features.is_empty());
                            assert!(!req.experimental_ray_query);
                        }
                        Ok(noop())
                    },
                )
                .unwrap();
            assert_ne!(runner.renderer.context().epoch().nonzero(), epoch);
            #[cfg(feature = "render-diagnostics")]
            {
                let h = runner
                    .runtime
                    .world()
                    .resource::<nara_render_core::gpu::RenderDiagnostics>()
                    .health()
                    .unwrap();
                assert_eq!(h.device_recoveries.value(), Some(&loss));
                assert!(h.gpu_pressure.value().is_some());
            }
        }
    }
}

#[test]
fn degraded_request_settles_failures_and_starts_health_at_install() {
    use std::time::{Duration, Instant};
    for case in 0..3 {
        let mut app = nara_app::App::new();
        app.add_plugin(nara_window::WindowPlugin::default())
            .unwrap();
        app.add_plugins(nara_render_core::RenderPlugin::default())
            .unwrap();
        if case == 0 {
            app.world_mut()
                .unwrap()
                .insert_resource(super::GpuDeviceRequirements {
                    required_features: wgpu::Features::EXPERIMENTAL_RAY_QUERY,
                    ..Default::default()
                });
        }
        let mut runner = OffscreenRunner::new_window(noop(), app, Default::default()).unwrap();
        let start = Instant::now();
        let epoch = runner.renderer.context().epoch().nonzero();
        runner
            .runtime
            .world()
            .resource::<Lifecycle>()
            .record(Event::DeviceLost { epoch })
            .unwrap();
        assert!(matches!(
            runner.recover_window_at(|| start, |_, _| unreachable!()),
            Err(OffscreenRunnerError::WindowSuspended)
        ));
        runner.transition.history.stats.breaker = crate::GpuBreakerState::Degraded;
        let request = start + Duration::from_secs(1);
        let installed = request + Duration::from_secs(45);
        let mut times = [request, installed].into_iter();
        let result = runner.recover_window_at(
            || times.next().unwrap(),
            |_, _| match case {
                0 => panic!("mandatory query must fail before request"),
                1 => Err(WgpuRenderError::DeviceRequirements("limits".into())),
                _ => Ok(noop()),
            },
        );
        let world = runner.runtime.world();
        assert!(world.resource::<Lifecycle>().gpu().in_flight.is_none());
        assert_eq!(
            *world.resource::<crate::GpuRecoveryStats>(),
            runner.gpu_recovery()
        );
        if case < 2 {
            assert!(matches!(
                result,
                Err(OffscreenRunnerError::Recovery(
                    crate::GpuRecoveryFault::IncompatibleRequirements
                ))
            ));
            assert_eq!(
                runner.gpu_recovery().fault,
                Some(crate::GpuRecoveryFault::IncompatibleRequirements)
            );
        } else {
            result.unwrap();
            runner
                .transition
                .history
                .tick(request + Duration::from_secs(60), true);
            assert_eq!(
                runner.gpu_recovery().breaker,
                crate::GpuBreakerState::Degraded
            );
            runner
                .transition
                .history
                .tick(installed + Duration::from_secs(60), true);
            assert_eq!(
                runner.gpu_recovery().breaker,
                crate::GpuBreakerState::Healthy
            );
        }
    }
}

#[test]
fn worker_panic_discards_the_permit_and_retires_the_runtime_once() {
    use nara_app::{
        App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId,
        PluginShutdownContext,
    };
    use nara_render_core::gpu::{RenderPass, RenderPassContext, post_process::RenderPassTransfer};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    struct Shutdown(Arc<AtomicUsize>);
    impl Plugin for Shutdown {
        fn declaration() -> &'static PluginDeclaration {
            static DECLARATION: PluginDeclaration =
                PluginDeclaration::new(PluginId::new("test.shutdown"), PluginCategory::Service);
            &DECLARATION
        }
        fn build(&self, _: &mut App) -> Result<(), PluginError> {
            Ok(())
        }
        fn shutdown(&self, _: &mut PluginShutdownContext<'_>) -> Result<(), PluginError> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }
    struct PanickingPass;
    impl RenderPass for PanickingPass {
        fn pipelined_transfer(&self) -> Option<RenderPassTransfer> {
            Some(|pass| {
                let pass: Box<dyn std::any::Any> = pass;
                pass.downcast::<Self>().unwrap()
            })
        }
        fn execute(&mut self, _: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            panic!("worker failed during recording")
        }
    }

    for exit in ["flush", "finish", "drop"] {
        let shutdown = Arc::new(AtomicUsize::default());
        let mut app = App::new();
        app.add_plugins((
            nara_window::WindowPlugin::default(),
            nara_render_core::RenderPlugin::default(),
            Shutdown(shutdown.clone()),
        ))
        .unwrap();
        let mut runner = OffscreenRunner::new_window(noop(), app, Default::default()).unwrap();
        runner
            .set_threading_mode(super::RenderThreadingMode::Pipelined)
            .unwrap();
        let epoch = runner.renderer().context().epoch();
        runner
            .renderer_mut()
            .passes_mut()
            .register_overlay(nara_render_core::graph::PassId("panic"), PanickingPass)
            .unwrap();
        assert!(
            runner
                .step_pipelined(std::time::Duration::ZERO)
                .unwrap()
                .is_none()
        );
        let permit = runner.runtime.pending.as_ref().unwrap().0.1.unwrap();
        match exit {
            "flush" => {
                assert!(matches!(
                    runner.try_renderer(),
                    Err(WgpuRenderError::DeviceUnavailable)
                ));
                assert!(matches!(
                    runner.try_renderer_mut(),
                    Err(WgpuRenderError::DeviceUnavailable)
                ));
                assert_eq!(runner.renderer().context().epoch(), epoch);
                assert_eq!(runner.renderer_mut().context().epoch(), epoch);
                for _ in 0..2 {
                    assert!(matches!(
                        runner.flush_and_sync(),
                        Err(OffscreenRunnerError::Gpu(
                            WgpuRenderError::DeviceUnavailable
                        ))
                    ));
                    assert!(runner.runtime.pending.is_none());
                    assert!(
                        !runner
                            .runtime
                            .world()
                            .resource::<Lifecycle>()
                            .discard(permit)
                    );
                }
                assert!(matches!(
                    runner.into_renderer(),
                    Err(OffscreenRunnerError::Gpu(
                        WgpuRenderError::DeviceUnavailable
                    ))
                ));
            }
            "finish" => assert!(matches!(
                runner.finish(),
                Err(OffscreenRunnerError::Gpu(
                    WgpuRenderError::DeviceUnavailable
                ))
            )),
            _ => drop(runner),
        }
        assert_eq!(shutdown.load(Ordering::Relaxed), 1);
    }
}
