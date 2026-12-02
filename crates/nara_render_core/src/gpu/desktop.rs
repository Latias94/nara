//! Direct WGPU presentation for a Winit session.

use std::{fmt::Display, time::Duration};

use bevy_platform::time::Instant;
use nara_app::{
    App, AppExit, AppRunError, FrameExecutionStart, Plugin, PluginCategory, PluginDeclaration,
    PluginError, PluginId, RuntimeGeneration, RuntimeInstance, RuntimeState,
};
use nara_ecs::{QueryState, Resource, World};
use nara_window::{
    PrimaryWindowId, WINDOW_PLUGIN_ID, Window, WindowId,
    backend::{BackendWindowHandles, WindowPresentationRequirement},
    winit::{WinitPresentationDriver, WinitPresentationProgress, WinitRunner},
};

use crate::{
    Extent2d, ExtractedViews, RENDER_PLUGIN_ID, RenderFrame, RenderFrameBuilder,
    RenderFramePacketError, RenderFrameTarget, WorldInputMapping2d,
    runtime_integration::{
        clear_presented_window_frame, clear_presented_world_frame, publish_presented_world_frame,
    },
};

use super::{
    DesktopSurface, GpuContext, GpuDeviceRequirements, RenderPassRegistry, RenderTargetView,
    Renderer, SurfaceAcquisition, WgpuNativeWorkStats, WgpuRenderError,
};

const GPU_POLL_INTERVAL: Duration = Duration::from_millis(2);
const SURFACE_RETRY_INTERVAL: Duration = Duration::from_millis(16);

#[cfg(target_arch = "wasm32")]
mod web;

/// Facts published after the rendered surface texture is handed to WGPU for presentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DesktopPresentedFrame {
    pub window: WindowId,
    pub frame_index: u64,
    pub surface_generation: u64,
    pub extent: Extent2d,
    pub present_mode: wgpu::PresentMode,
    pub direct_surface: bool,
    /// World instances submitted to this window by the registered view passes.
    pub world_instances: usize,
    pub work: WgpuNativeWorkStats,
}

/// The last completed native presentation. A skipped frame leaves this observation intact.
#[derive(Debug, Default, Resource)]
pub struct DesktopPresentation {
    latest: Option<DesktopPresentedFrame>,
    last_error: Option<String>,
    #[cfg(feature = "gpu-timestamps")]
    gpu_timing: Option<super::GpuFrameTiming>,
}

impl DesktopPresentation {
    pub const fn latest(&self) -> Option<DesktopPresentedFrame> {
        self.latest
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    #[cfg(feature = "gpu-timestamps")]
    pub const fn latest_gpu_timing(&self) -> Option<super::GpuFrameTiming> {
        self.gpu_timing
    }
}

/// Installs the direct WGPU desktop runner and its presentation observation.
#[derive(Debug, Default)]
pub struct DesktopPresentationPlugin;

const ID: PluginId = PluginId::new("nara.winit-runner");
const DECLARATION: PluginDeclaration = PluginDeclaration::new(ID, PluginCategory::Platform)
    .requires_plugins(&[WINDOW_PLUGIN_ID, RENDER_PLUGIN_ID]);

impl Plugin for DesktopPresentationPlugin {
    fn declaration() -> &'static PluginDeclaration {
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        if let Some(owner) = app.world().get_resource::<WindowPresentationRequirement>() {
            return Err(PluginError::SetupFailed {
                plugin: ID,
                message: format!("{} already owns window presentation", owner.backend()),
            });
        }
        app.insert_resource(WindowPresentationRequirement::new("wgpu"))?;
        app.init_resource::<DesktopPresentation>()?;
        app.set_runner(run);
        Ok(())
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn run(app: App) -> Result<AppExit, AppRunError> {
    let runtime = RuntimeInstance::start(app)?;
    let mut session = WinitRunner::default().start_with_presentation_on(
        runtime,
        Box::new(DesktopPresentationDriver::default()),
        Duration::from_secs(5),
        None,
    );
    session.execute();
    session
        .into_retired()
        .map_err(|_| AppRunError::runner("could not finish retiring the desktop window"))?
        .result
}

#[cfg(target_arch = "wasm32")]
fn run(app: App) -> Result<AppExit, AppRunError> {
    let runtime = RuntimeInstance::start(app).inspect_err(|error| {
        nara_window::report_web_error(&error.to_string());
    })?;
    WinitRunner::default()
        .spawn_with_presentation(runtime, Box::new(DesktopPresentationDriver::default()))?;
    Ok(AppExit::Success)
}

/// Owns the GPU context and the surface lease for one Winit session.
#[derive(Default)]
pub struct DesktopPresentationDriver {
    surface: Option<DesktopSurface>,
    renderer: Option<Renderer>,
    windows: Option<QueryState<&'static Window>>,
    last_frame: Option<u64>,
    retry_at: Option<Instant>,
    pending_registration_error: Option<String>,
    retiring: bool,
    device_loss_reported: bool,
    #[cfg(target_arch = "wasm32")]
    web: web::WebPresentation,
}

enum FrameProgress {
    Presented,
    #[cfg(target_arch = "wasm32")]
    Pending,
    Retry,
    Skipped,
}

impl DesktopPresentationDriver {
    fn maintain_frame(
        &mut self,
        world: &mut World,
        handles: &BackendWindowHandles,
        generation: RuntimeGeneration,
        now: Instant,
    ) -> Result<WinitPresentationProgress, AppRunError> {
        #[cfg(target_arch = "wasm32")]
        if self.web.is_device_pending() {
            return Ok(WinitPresentationProgress::default());
        }
        if let Some(index) = world
            .get_resource::<FrameExecutionStart>()
            .map(|start| start.frame())
            && self.last_frame != Some(index)
            && self.retry_at.is_none_or(|deadline| now >= deadline)
        {
            match self.draw_frame(world, handles, generation, index)? {
                FrameProgress::Presented => {
                    self.retry_at = None;
                    self.last_frame = Some(index);
                    return Ok(WinitPresentationProgress {
                        #[cfg(not(target_arch = "wasm32"))]
                        next_wake: now.checked_add(GPU_POLL_INTERVAL),
                        ..Default::default()
                    });
                }
                #[cfg(target_arch = "wasm32")]
                FrameProgress::Pending => return Ok(WinitPresentationProgress::default()),
                FrameProgress::Retry => self.retry_at = now.checked_add(SURFACE_RETRY_INTERVAL),
                FrameProgress::Skipped => {
                    self.retry_at = None;
                    self.pending_registration_error = None;
                    self.last_frame = Some(index);
                }
            }
        }
        let mut next_wake = self.retry_at;
        if let Some(renderer) = &mut self.renderer {
            let polled = renderer.poll_gpu().map_err(desktop_error)?;
            if !cfg!(target_arch = "wasm32")
                && !polled.is_queue_empty()
                && let Some(poll) = now.checked_add(GPU_POLL_INTERVAL)
            {
                next_wake = Some(next_wake.map_or(poll, |retry| retry.min(poll)));
            }
            #[cfg(feature = "gpu-timestamps")]
            if let Some(timing) = renderer.latest_gpu_timing() {
                world
                    .get_resource_or_init::<DesktopPresentation>()
                    .gpu_timing = Some(timing);
            }
            #[cfg(feature = "render-diagnostics")]
            if let Some(mut diagnostics) = world.get_resource_mut::<super::RenderDiagnostics>() {
                diagnostics.collect_timings(renderer);
            }
        }
        Ok(WinitPresentationProgress {
            next_wake,
            ..Default::default()
        })
    }

    fn draw_frame(
        &mut self,
        world: &mut World,
        handles: &BackendWindowHandles,
        generation: RuntimeGeneration,
        index: u64,
    ) -> Result<FrameProgress, AppRunError> {
        self.adopt_late_passes(world);
        let windows = self.windows.get_or_insert_with(|| world.query());
        let window = windows.single(world).map_err(desktop_error)?;
        let id = window.id;
        if !handles.is_surface_target_active(id) {
            self.discard_surface(world)?;
            return Ok(FrameProgress::Skipped);
        }
        if window.resolution.is_zero_sized() {
            self.clear_display(world, id);
            return Ok(FrameProgress::Skipped);
        }
        let requested_mode = window.present_mode;
        let passes = self
            .renderer
            .as_ref()
            .map(Renderer::passes)
            .or_else(|| world.get_non_send::<RenderPassRegistry>());
        let Some(frame) = capture_desktop_frame(world, generation, index, window, passes)
            .map_err(desktop_error)?
        else {
            self.clear_display(world, id);
            return Ok(FrameProgress::Skipped);
        };
        if self
            .surface
            .as_ref()
            .is_some_and(|surface| surface.window != id)
        {
            self.discard_surface(world)?;
        }
        if !self.ensure_presentation(world, handles, id)? {
            #[cfg(target_arch = "wasm32")]
            return Ok(FrameProgress::Pending);
            #[cfg(not(target_arch = "wasm32"))]
            return Ok(FrameProgress::Skipped);
        }

        let packet = frame.packets().iter().find(|packet| {
            matches!(packet.target(), RenderFrameTarget::Window(window) if window.id == id)
        });
        if packet.is_none() {
            self.clear_display(world, id);
        }
        let (Some(surface), Some(renderer)) = (&mut self.surface, &mut self.renderer) else {
            return Err(desktop_error(
                "desktop surface or renderer was not initialized",
            ));
        };
        let Some(packet) = packet else {
            return match renderer.render_frame(world, &frame, &[]) {
                Ok(_) => Ok(FrameProgress::Skipped),
                Err(error) => frame_error(world, error),
            };
        };
        let extent = packet.target().extent();
        match surface.configure(renderer.context(), extent, requested_mode) {
            Ok(true) => renderer.check_errors().map_err(desktop_error)?,
            Ok(false) => {}
            Err(error) => {
                record_error(world, error);
                self.discard_surface(world)?;
                return Ok(FrameProgress::Skipped);
            }
        }
        let surface_generation = surface.generation();
        let acquisition = surface.acquire();
        let acquired = match acquisition {
            Ok(SurfaceAcquisition::Ready(acquired)) => acquired,
            Ok(SurfaceAcquisition::Retry) => return Ok(FrameProgress::Retry),
            Ok(SurfaceAcquisition::Occluded) => return Ok(FrameProgress::Skipped),
            Ok(SurfaceAcquisition::Reconfigure) => {
                self.clear_display(world, id);
                return Ok(FrameProgress::Retry);
            }
            Ok(SurfaceAcquisition::Lost) => {
                self.discard_surface(world)?;
                return Ok(FrameProgress::Retry);
            }
            Err(error) => {
                renderer.check_errors().map_err(desktop_error)?;
                record_error(world, error);
                self.discard_surface(world)?;
                return Ok(FrameProgress::Retry);
            }
        };
        if acquired.extent() != extent {
            drop(acquired);
            surface.invalidate();
            self.clear_display(world, id);
            return Ok(FrameProgress::Retry);
        }
        let format = acquired.format();
        let present_mode = acquired.present_mode();
        let view = acquired.create_view();
        let attachment = RenderTargetView {
            view: &view,
            format,
            extent,
        };
        let report = match renderer.render_frame(world, &frame, &[(id, attachment)]) {
            Ok(output) => output.report,
            Err(error) => return frame_error(world, error),
        };
        drop(view);
        acquired.present(renderer.context().queue());
        renderer.check_errors().map_err(desktop_error)?;

        renderer
            .passes_mut()
            .on_presented(world, packet)
            .map_err(desktop_error)?;
        publish_presented_world_frame(world, packet, Some(WorldInputMapping2d::identity()));
        #[cfg(feature = "render-diagnostics")]
        if let Some(mut diagnostics) = world.get_resource_mut::<super::RenderDiagnostics>() {
            diagnostics.presented(renderer, packet, &report);
        }
        {
            let mut observation = world.get_resource_or_init::<DesktopPresentation>();
            observation.last_error = self.pending_registration_error.take();
            #[cfg(feature = "gpu-timestamps")]
            if let Some(timing) = renderer.latest_gpu_timing() {
                observation.gpu_timing = Some(timing);
            }
            observation.latest = Some(DesktopPresentedFrame {
                window: id,
                frame_index: index,
                surface_generation,
                extent,
                present_mode,
                direct_surface: packet.world_canvas().is_none(),
                world_instances: report.world_instances(packet.target()),
                work: report.work,
            });
        }
        #[cfg(target_arch = "wasm32")]
        self.web.notify_ready();
        Ok(FrameProgress::Presented)
    }

    fn ensure_presentation(
        &mut self,
        world: &mut World,
        handles: &BackendWindowHandles,
        id: WindowId,
    ) -> Result<bool, AppRunError> {
        if self.surface.is_none() {
            let instance = self
                .renderer
                .as_ref()
                .map(|renderer| renderer.context().instance());
            #[cfg(target_arch = "wasm32")]
            let instance = instance.or_else(|| self.web.pending_instance());
            let instance = instance.cloned().unwrap_or_else(new_instance);
            let surface = match DesktopSurface::new(&instance, handles, id) {
                Ok(surface) => surface,
                Err(error) => {
                    #[cfg(target_arch = "wasm32")]
                    return Err(desktop_error(error));
                    #[cfg(not(target_arch = "wasm32"))]
                    {
                        record_error(world, &error);
                        return Ok(false);
                    }
                }
            };
            if self.renderer.is_none() {
                let requirements = world
                    .get_resource::<GpuDeviceRequirements>()
                    .cloned()
                    .unwrap_or_default();
                #[cfg(target_arch = "wasm32")]
                self.web.request_device(instance, requirements);
                #[cfg(not(target_arch = "wasm32"))]
                self.install_renderer(
                    world,
                    GpuContext::request_with_requirements(
                        instance,
                        Some(surface.compatible_surface()),
                        requirements,
                    )
                    .map_err(desktop_error)?,
                )?;
            }
            self.surface = Some(surface);
        }
        #[cfg(target_arch = "wasm32")]
        if self.renderer.is_none() {
            let Some(result) = self.web.take_device() else {
                return Ok(false);
            };
            self.install_renderer(world, result.map_err(desktop_error)?)?;
        }
        Ok(true)
    }

    fn install_renderer(
        &mut self,
        world: &mut World,
        context: GpuContext,
    ) -> Result<(), AppRunError> {
        let mut renderer = Renderer::new(context);
        renderer.adopt_passes(world).map_err(desktop_error)?;
        self.renderer = Some(renderer);
        Ok(())
    }

    fn adopt_late_passes(&mut self, world: &mut World) {
        if let Some(renderer) = &mut self.renderer
            && let Err(error) = renderer.adopt_passes(world)
        {
            // Reject the pending batch as a unit. The active registry can still render the frame.
            world.remove_non_send::<RenderPassRegistry>();
            let message = error.to_string();
            record_error(world, &message);
            self.pending_registration_error = Some(message);
        }
    }

    fn clear_display(&mut self, world: &mut World, window: WindowId) {
        clear_presented_window_frame(world, window);
        #[cfg(feature = "render-diagnostics")]
        if let Some(mut diagnostics) = world.get_resource_mut::<super::RenderDiagnostics>() {
            diagnostics.clear();
        }
        if let Some(renderer) = &mut self.renderer {
            renderer.passes_mut().on_surface_invalidated(world, window);
        }
    }

    fn detach_display(&mut self, world: &mut World) {
        clear_presented_world_frame(world);
        if let Some(renderer) = &mut self.renderer {
            renderer.passes_mut().on_surface_detached(world);
        }
    }

    fn discard_surface(&mut self, world: &mut World) -> Result<(), AppRunError> {
        if let Some(surface) = self.surface.take() {
            self.clear_display(world, surface.window);
            surface.release().map_err(desktop_error)?;
        }
        Ok(())
    }
}

impl WinitPresentationDriver for DesktopPresentationDriver {
    #[cfg(target_arch = "wasm32")]
    fn set_maintenance_wake(&mut self, wake: nara_window::winit::WinitMaintenanceWake) {
        self.web.set_maintenance_wake(wake);
    }

    fn maintain(
        &mut self,
        runtime: &mut RuntimeInstance,
        handles: &BackendWindowHandles,
        now: Instant,
    ) -> Result<WinitPresentationProgress, AppRunError> {
        if self.retiring || runtime.state() == RuntimeState::Stopped {
            return Ok(WinitPresentationProgress::default());
        }
        let generation = runtime.generation();
        let outcome = runtime
            .with_driver_scope(|scope| {
                let live = matches!(scope.state(), RuntimeState::Running | RuntimeState::Paused);
                scope.with_world_mut(|world| {
                    let progress = if live {
                        self.maintain_frame(world, handles, generation, now)
                    } else {
                        Ok(WinitPresentationProgress::default())
                    };
                    #[cfg(target_arch = "wasm32")]
                    if let Err(error) = &progress {
                        record_error(world, error);
                    }
                    if !live || progress.is_err() {
                        self.retiring = true;
                        self.device_loss_reported = progress.is_err()
                            && self
                                .renderer
                                .as_ref()
                                .is_some_and(|renderer| renderer.context().is_lost());
                        self.detach_display(world);
                    } else if let Some(renderer) = &mut self.renderer {
                        renderer.passes_mut().sync_window_input(world);
                    }
                    progress
                })
            })
            .map_err(|error| {
                error
                    .fault()
                    .map_or_else(|| desktop_error(&error), AppRunError::managed_runtime_fault)
            })?;
        match (outcome.output, outcome.post_operation_fault) {
            (progress, None) => progress,
            (Ok(_), Some(fault)) => Err(AppRunError::managed_runtime_fault(&fault)),
            (Err(error), Some(fault)) => Err(AppRunError::runner_teardown(
                error,
                AppRunError::managed_runtime_fault(&fault),
            )),
        }
    }

    fn retire(
        &mut self,
        runtime: &mut RuntimeInstance,
        _handles: &BackendWindowHandles,
        _window_ids: &[WindowId],
        _now: Instant,
    ) -> Result<bool, AppRunError> {
        self.retiring = true;
        let mut completion = Ok(());
        #[cfg(target_arch = "wasm32")]
        self.web.cancel_device_request();
        if let Some(renderer) = &mut self.renderer {
            if !renderer.context().is_lost() {
                #[cfg(target_arch = "wasm32")]
                if !self.web.is_queue_retired(renderer.context().queue()) {
                    return Ok(false);
                }
                #[cfg(not(target_arch = "wasm32"))]
                match renderer.context().device().poll(wgpu::PollType::Wait {
                    submission_index: None,
                    timeout: Some(GPU_POLL_INTERVAL),
                }) {
                    Ok(_) => {}
                    Err(wgpu::PollError::Timeout) => {
                        if !renderer.context().is_lost() {
                            return Ok(false);
                        }
                    }
                    Err(error) => completion = Err(desktop_error(error)),
                }
            }
            match renderer.check_errors() {
                Ok(()) => {}
                Err(WgpuRenderError::DeviceLost) if self.device_loss_reported => {}
                Err(error) => completion = completion.and(Err(desktop_error(error))),
            }
        }
        if runtime.state() != RuntimeState::Stopped {
            let withdrawn = runtime
                .with_driver_scope(|scope| scope.with_world_mut(|world| self.detach_display(world)))
                .map_err(desktop_error)
                .and_then(|outcome| match outcome.post_operation_fault {
                    Some(fault) => Err(AppRunError::managed_runtime_fault(&fault)),
                    None => Ok(()),
                });
            completion = completion.and(withdrawn);
        }
        let retired = self.surface.take().map(DesktopSurface::release).transpose();
        self.renderer = None;
        completion.and(retired.map_err(desktop_error)).map(|_| true)
    }
}

fn capture_desktop_frame(
    world: &World,
    generation: RuntimeGeneration,
    index: u64,
    window: &Window,
    passes: Option<&RenderPassRegistry>,
) -> Result<Option<RenderFrame>, RenderFramePacketError> {
    let Some(views) = world.get_resource::<ExtractedViews>() else {
        return Ok(None);
    };
    let mut builder = RenderFrameBuilder::new(generation.into(), index, views);
    builder.primary_window(
        world
            .get_resource::<PrimaryWindowId>()
            .map(|primary| primary.0),
    );
    builder.add_window(window, passes.is_some_and(RenderPassRegistry::has_overlays));
    builder.add_image_targets(views.image_targets());
    let frame = builder.build()?;
    Ok((!frame.packets().is_empty()).then_some(frame))
}

fn frame_error(world: &mut World, error: WgpuRenderError) -> Result<FrameProgress, AppRunError> {
    match error {
        WgpuRenderError::TargetsBusy => Ok(FrameProgress::Retry),
        WgpuRenderError::Device(_) | WgpuRenderError::DeviceLost => Err(desktop_error(error)),
        _ => {
            record_error(world, error);
            Ok(FrameProgress::Skipped)
        }
    }
}

fn desktop_error(error: impl Display) -> AppRunError {
    AppRunError::runner(format!("WGPU window presentation failed: {error}"))
}

fn new_instance() -> wgpu::Instance {
    #[cfg(target_arch = "wasm32")]
    let descriptor = wgpu::InstanceDescriptor {
        backends: wgpu::Backends::BROWSER_WEBGPU,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    };
    #[cfg(not(target_arch = "wasm32"))]
    let descriptor = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
    wgpu::Instance::new(descriptor)
}

fn record_error(world: &mut World, error: impl Display) {
    world
        .get_resource_or_init::<DesktopPresentation>()
        .last_error = Some(error.to_string());
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests;
