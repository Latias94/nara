//! Adapter selection, device installation and recovery across GPU epochs.

use super::*;

impl DesktopPresentationDriver {
    /// Overrides the default desktop GPU pipeline cache configuration used when opening a device.
    #[cfg(not(target_family = "wasm"))]
    #[must_use]
    pub fn with_pipeline_cache(mut self, config: PipelineCacheConfig) -> Self {
        self.pipeline_cache = Some(config);
        self
    }
    #[cfg(not(target_family = "wasm"))]
    pub(super) fn resolve_device_requirements(&self, world: &mut World) -> GpuDeviceRequirements {
        let mut requirements = world
            .get_resource::<GpuDeviceRequirements>()
            .cloned()
            .unwrap_or_default();
        if requirements.pipeline_cache.is_none() {
            requirements.pipeline_cache = Some(
                self.pipeline_cache
                    .clone()
                    .unwrap_or_else(|| desktop_pipeline_cache_config(world)),
            );
        }
        if let Some(passes) = self
            .transition
            .passes()
            .or_else(|| world.get_non_send::<RenderPassRegistry>())
            && let Some(config) = &mut requirements.pipeline_cache
        {
            crate::include_pass_shaders(config, passes);
        }
        requirements
    }

    pub(super) fn ensure_renderer(
        &mut self,
        world: &mut World,
        instance: wgpu::Instance,
        compatible_window: Option<WindowId>,
    ) -> Result<bool, AppRunError> {
        if self.renderer.is_some() {
            return Ok(true);
        }
        let gpu = world.resource::<Lifecycle>().gpu();
        if !matches!(gpu.phase, Phase::Requesting | Phase::Invalidated) {
            return Ok(false);
        }
        let ticket = gpu.in_flight;
        #[cfg(not(target_family = "wasm"))]
        let requirements = self.resolve_device_requirements(world);
        #[cfg(target_family = "wasm")]
        let requirements = world
            .get_resource::<GpuDeviceRequirements>()
            .cloned()
            .unwrap_or_default();
        let requirements = match self.transition.history.requirements(requirements) {
            Ok(req) => req,
            Err(fault) => {
                self.transition
                    .history
                    .fail_request(world, ticket)
                    .map_err(desktop_error)?;
                return Err(desktop_error(fault));
            }
        };
        if let Some(startup) = world.get_resource::<StartupTimeline>() {
            self.startup = startup.clone();
        }
        self.startup.enter(StartupPhase::AdapterRequest);
        let epoch = self.device.begin_request().map_err(desktop_error)?;
        let wake = self
            .wake
            .clone()
            .map(|wake| -> Arc<dyn Fn() + Send + Sync> {
                Arc::new(move || {
                    #[cfg(not(target_arch = "wasm32"))]
                    let _ = wake.notify();
                    #[cfg(target_arch = "wasm32")]
                    {
                        let wake = wake.clone();
                        wasm_bindgen_futures::spawn_local(async move {
                            let _ = wake.notify();
                        });
                    }
                })
            });
        #[cfg(target_arch = "wasm32")]
        {
            let _ = compatible_window;
            self.web.request_device(
                (epoch, ticket),
                instance,
                requirements,
                wake,
                self.wake.clone(),
                self.startup.clone(),
            );
            Ok(false)
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let surface = compatible_window
                .and_then(|id| self.surfaces.get(&id)?.surface.as_ref())
                .map(DesktopSurface::compatible_surface);
            let context = pollster::block_on(GpuContext::request_for_epoch(
                epoch,
                instance,
                surface,
                requirements,
                wake,
                Some(&|| self.startup.enter(StartupPhase::DeviceRequest)),
            ));
            self.finish_device_request(world, context, ticket)
        }
    }

    pub(super) fn finish_device_request(
        &mut self,
        world: &mut World,
        result: Result<GpuContext, WgpuRenderError>,
        ticket: Option<RecoveryTicket>,
    ) -> Result<bool, AppRunError> {
        let machine = world.resource::<Lifecycle>();
        let error = match result {
            Ok(context) if !context.is_lost() => {
                let epoch = context.epoch().nonzero();
                let event = ticket.map_or(Event::DeviceAvailable { epoch }, |ticket| {
                    Event::RecoveryFinished {
                        ticket,
                        result: RecoveryResult::Recovered(epoch),
                    }
                });
                if matches!(
                    machine.record(event).map_err(desktop_error)?,
                    TransitionOutcome::Applied | TransitionOutcome::Recovered
                ) {
                    return self.install_renderer(world, context);
                }
                self.device.cancel_request(context.epoch());
                context.retire().map_err(desktop_error)?;
                drop(context);
                if let Some(ticket) = ticket {
                    machine
                        .record(Event::RecoveryFinished {
                            ticket,
                            result: RecoveryResult::Retired,
                        })
                        .map_err(desktop_error)?;
                }
                return Ok(false);
            }
            Ok(_) => WgpuRenderError::DeviceLost,
            Err(error) => error,
        };
        record_wgpu_error(world, &error);
        if let Some(epoch) = self.device.pending_request() {
            self.device.cancel_request(epoch);
        }
        let history = &mut self.transition.history;
        if history.stats.breaker == crate::GpuBreakerState::Degraded
            && matches!(error, WgpuRenderError::DeviceRequirements(_))
        {
            history.incompatible();
        }
        history.fail_request(world, ticket).map_err(desktop_error)?;
        // A subsequent adapter request creates a fresh instance. Never carry its
        // predecessor's native surfaces into that request.
        for (&id, slot) in &mut self.surfaces {
            if let Some(surface) = slot.surface.take() {
                release_surface(world, id, surface)?;
            }
        }
        if let Some(fault) = history.stats.fault {
            return Err(desktop_error(fault));
        }
        Ok(false)
    }

    pub(super) fn install_renderer(
        &mut self,
        world: &mut World,
        context: GpuContext,
    ) -> Result<bool, AppRunError> {
        if !self.device.install(context.epoch()) {
            return Ok(false);
        }

        #[cfg(all(feature = "timestamp-support", not(target_family = "wasm")))]
        if render_stats_enabled() {
            let info = context.adapter().get_info();
            eprintln!(
                "[nara] GPU: {} ({:?}, {:?})",
                info.name, info.backend, info.device_type
            );
            world.init_resource::<GpuProfilerConfig>();
            world.resource_mut::<GpuProfilerConfig>().pass_profiling = true;
            self.stats = Some(PresentationStats {
                start: Instant::now(),
                presents: 0,
                pacing: PresentPacing::default(),
            });
        }
        self.startup.enter(StartupPhase::ResourceUpload);
        self.transition
            .history
            .install(context.epoch().nonzero().get(), Instant::now());
        world.insert_resource(self.transition.history.stats);
        let mut renderer = self.transition.install(world, context);
        renderer.sync_memory_pressure(world, false);
        // The driver receives the world only after RuntimeInstance::start runs Startup.
        renderer.adopt_passes(world).map_err(desktop_error)?;
        self.renderer = Some(renderer);
        Ok(true)
    }

    pub(super) fn adopt_late_passes(&mut self, world: &mut World) {
        if let Some(renderer) = &mut self.renderer
            && let Err(error) = renderer.adopt_passes(world)
        {
            // Reject the pending batch as a unit. The active registry can still render the frame.
            world.remove_non_send::<RenderPassRegistry>();
            let message = error.to_string();
            let kind = classify_wgpu_error(&error);
            record_error(world, &message, kind);
            self.pending_registration_error = Some((message, kind));
        }
    }

    pub(super) fn recover_device(
        &mut self,
        world: &mut World,
        handles: &BackendWindowHandles,
    ) -> Result<(), AppRunError> {
        self.publication.revoke();
        self.sync_health(world, false);
        let Some(context) = self
            .renderer
            .as_ref()
            .map(|renderer| renderer.context().clone())
        else {
            return Ok(());
        };
        let epoch = context.epoch();
        if self.first_frame.starting() {
            self.first_frame = FirstFrame::Awaiting;
        }
        let lost = world.resource::<Lifecycle>().record(Event::DeviceLost {
            epoch: epoch.nonzero(),
        });
        self.feedback = Default::default();
        feedback::Resolution::retire(world);
        self.device.lose(epoch);
        self.transition
            .history
            .lose(epoch.nonzero().get(), Instant::now());
        self.sync_health(world, false);
        lost.map_err(desktop_error)?;

        record_wgpu_error(world, &WgpuRenderError::DeviceLost);
        let windows: Vec<_> = self.surfaces.keys().copied().collect();
        for window in windows {
            self.clear_display(world, handles, window);
        }
        self.image_retries.clear();
        if let Some(renderer) = &mut self.renderer {
            self.transition
                .retire(world, renderer)
                .map_err(desktop_error)?;
        }
        self.device.retire(epoch);
        self.renderer = None;
        #[cfg(any(target_os = "windows", target_os = "linux"))]
        {
            let surfaces: Vec<_> = self
                .surfaces
                .values_mut()
                .filter_map(|slot| {
                    slot.retry = None;
                    slot.surface.take()
                })
                .collect();
            // Device-only loss needs the same barrier as a surface cohort.
            let (finished, receiver) = std::sync::mpsc::channel();
            self.surface_retirement = SurfaceRetirementBarrier(Some(receiver));
            let completion = SurfaceRetirement {
                finished,
                wake: self.wake.clone(),
            };
            retire_on_worker_with(move || {
                drop(surfaces);
                drop(context);
                drop(completion);
            });
        }
        #[cfg(not(any(target_os = "windows", target_os = "linux")))]
        {
            for slot in self.surfaces.values_mut() {
                slot.surface = None;
                slot.retry = None;
            }
            drop(context);
        }
        self.prune_closed_surfaces(world, handles);
        self.device.restart(epoch);
        #[cfg(not(any(target_os = "windows", target_os = "linux")))]
        world
            .resource::<Lifecycle>()
            .graphics_retired(self.surfaces.keys().copied())
            .map_err(desktop_error)?;
        self.last_frame = None;
        self.sync_health(world, false);
        Ok(())
    }
}

#[cfg(not(target_family = "wasm"))]
pub(super) fn desktop_pipeline_cache_config(world: &mut World) -> PipelineCacheConfig {
    let primary = world
        .get_resource::<PrimaryWindowId>()
        .map(|primary| primary.0);
    let mut fallback = None;
    let mut title = None;
    for window in world.query::<&Window>().iter(world) {
        let candidate = window.title.trim();
        if candidate.is_empty() {
            continue;
        }
        if primary == Some(window.id) {
            title = Some(candidate.to_owned());
            break;
        }
        if fallback.is_none() {
            fallback = Some(candidate.to_owned());
        }
    }
    crate::default_pipeline_cache_config(title.or(fallback).as_deref(), "desktop")
}

pub(super) fn new_instance() -> wgpu::Instance {
    #[cfg(target_arch = "wasm32")]
    let descriptor = wgpu::InstanceDescriptor {
        backends: wgpu::Backends::BROWSER_WEBGPU,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    };
    #[cfg(not(target_arch = "wasm32"))]
    let descriptor = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
    wgpu::Instance::new(descriptor)
}
