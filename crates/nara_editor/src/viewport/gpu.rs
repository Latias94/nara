use std::{
    path::Path,
    sync::{Arc, Mutex, PoisonError, Weak},
};

use anyhow::{Context as _, Result};
use fret_host::{DeviceErrorState, SharedGpuConfig, SharedGpuContext};
use fret_render::{AlphaMode, ColorTransfer, TextureId};
use fret_wgpu::{ExternalTextureDesc, TextureSamplerDesc, WgpuUiRenderer};
use nara_ecs::World;
use nara_editor_gizmo::{
    EditorOverlay3dPass, EditorOverlayPass, OverlayFrame, OverlayState, OverlayState3d,
};
use nara_render_2d::{gpu::SpriteTilePass, sprite_render::SpriteRenderStats};
use nara_render_core::gpu::{
    GpuContext, GpuDeviceErrors, GpuResidencySnapshot, RenderInput, RenderReport, Renderer,
    SharedGpuErrorObserver, TextureCacheStats, WgpuImageOutput, WgpuRenderError, readback_rgba8,
    request_native_device_raw,
};
use nara_render_host::encode_rgba8_png;

use super::ViewportError;

pub const SCENE_TEXTURE_ID: TextureId = TextureId(1);

/// Bridges `fret_host::DeviceErrorState` to Nara's `GpuDeviceErrors` trait with instant
/// callback forwarding for both uncaptured errors and device loss.
pub struct NaraDeviceErrors {
    state: Arc<DeviceErrorState>,
    inner: Mutex<NaraErrorObservers>,
    _wake: Mutex<Option<fret_host::surface::DeviceWakeSubscription>>,
}

#[derive(Default)]
struct NaraErrorObservers {
    lost: bool,
    seq: u64,
    latest: Option<(u64, String)>,
    loss_observers: Vec<Weak<dyn Fn() + Send + Sync>>,
    error_observers: Vec<Weak<SharedGpuErrorObserver>>,
}

impl NaraDeviceErrors {
    pub fn new(state: Arc<DeviceErrorState>) -> Arc<Self> {
        let adapter = Arc::new(Self {
            state: Arc::clone(&state),
            inner: Mutex::new(NaraErrorObservers::default()),
            _wake: Mutex::new(None),
        });
        let weak = Arc::downgrade(&adapter);
        let sub = state.attach(Arc::new(move |_device, error, lost| {
            let Some(adapter) = weak.upgrade() else {
                return;
            };
            let (loss_cbs, err_cbs) = {
                let mut guard = adapter.inner.lock().unwrap_or_else(PoisonError::into_inner);
                guard.seq += 1;
                guard.latest = Some((guard.seq, error.to_string()));
                let loss_cbs: Vec<_> = if lost {
                    guard.lost = true;
                    guard
                        .loss_observers
                        .drain(..)
                        .filter_map(|observer| observer.upgrade())
                        .collect()
                } else {
                    Vec::new()
                };
                guard.error_observers.retain(|w| w.strong_count() > 0);
                let err_cbs: Vec<_> = guard
                    .error_observers
                    .iter()
                    .filter_map(Weak::upgrade)
                    .collect();
                (loss_cbs, err_cbs)
            };
            for cb in err_cbs {
                cb(error.to_string());
            }
            for cb in loss_cbs {
                cb();
            }
        }));
        // attach can replay a pending loss synchronously. Reconcile after subscribing.
        {
            let mut guard = adapter.inner.lock().unwrap_or_else(PoisonError::into_inner);
            guard.lost |= state.is_lost();
        }
        *adapter._wake.lock().unwrap_or_else(PoisonError::into_inner) = Some(sub);
        adapter
    }
}

impl GpuDeviceErrors for NaraDeviceErrors {
    fn observe_error(&self, cursor: &mut u64) -> Option<String> {
        let guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((seq, msg)) = &guard.latest
            && *seq > *cursor
        {
            *cursor = *seq;
            return Some(msg.clone());
        }
        None
    }

    fn on_device_lost(&self, observer: &Arc<dyn Fn() + Send + Sync>) {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.lost || self.state.is_lost() {
            guard.lost = true;
            drop(guard);
            observer();
        } else {
            guard.loss_observers.push(Arc::downgrade(observer));
        }
    }

    fn on_uncaptured_error(&self, observer: &Arc<SharedGpuErrorObserver>) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        guard.error_observers.push(Arc::downgrade(observer));
        true
    }
}

/// Creates a shared WGPU instance, adapter, device, queue, and unified `DeviceErrorState`
/// satisfying both Nara's renderer and `fret-host`.
pub fn create_shared_gpu() -> Result<(SharedGpuConfig, wgpu::Instance)> {
    let instance =
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let (adapter, device, queue, required_features, required_limits) = request_native_device_raw(
        &instance,
        true,
        "Nara Editor Shared Device",
        |adapter| {
            let mut required_limits = wgpu::Limits::default().using_resolution(adapter.limits());
            if adapter.get_info().backend == wgpu::Backend::Dx12 {
                required_limits.max_non_sampler_bindings =
                    required_limits.max_non_sampler_bindings.min(65_536);
            }
            // Both passes target WebGPU core. Wireframe is shader-based, including on software adapters.
            let timestamps =
                wgpu::Features::TIMESTAMP_QUERY | wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS;
            (adapter.features() & timestamps, required_limits)
        },
        wgpu::MemoryHints::Performance,
    )
    .context("Could not create shared WGPU device for Nara Editor")?;

    let errors = Arc::new(DeviceErrorState::default());
    {
        let err_state = Arc::clone(&errors);
        device.on_uncaptured_error(Arc::new(move |error: wgpu::Error| {
            err_state.report_error(error.to_string());
        }));
        let lost_state = Arc::clone(&errors);
        device.set_device_lost_callback(move |reason, message| {
            lost_state.report_loss(reason, &message);
        });
    }

    let config = SharedGpuConfig::new(instance.clone(), adapter, device, queue, errors)
        .with_requirements(required_features, required_limits);
    Ok((config, instance))
}

pub struct RenderedFrame {
    pub output: WgpuImageOutput,
    pub report: RenderReport,
    pub texture_cache: TextureCacheStats,
    pub extraction: SpriteRenderStats,
    pub residency: Option<GpuResidencySnapshot>,
}

// The standalone graph omits timestamp-support. Feature-unified builds supply the
// inherent renderer method, which takes precedence over this empty observation.
#[allow(dead_code)]
trait OptionalPassTrace {
    fn latest_gpu_trace_spans(
        &self,
        _: &nara_app::profiling::ChromeTraceRecorder,
    ) -> Vec<nara_app::profiling::GpuTraceSpan> {
        Vec::new()
    }
}
impl OptionalPassTrace for Renderer {}

// The inner import resolves the renderer's config when compiled in. Otherwise
// this private type has no registered resource and the lookup is a no-op.
#[allow(dead_code)]
#[derive(nara_ecs::Resource)]
struct GpuProfilerConfig {
    pass_profiling: bool,
}
pub(super) fn enable_pass_profiling(app: &mut nara_app::App) -> Result<(), nara_app::PluginError> {
    use nara_render_core::gpu::*;
    init_telemetry_resources(app)?;
    if let Some(mut config) = app.world_mut()?.get_resource_mut::<GpuProfilerConfig>() {
        config.pass_profiling = true;
    }
    Ok(())
}

/// Owns the device-bound Nara `Renderer` attached to `fret-host`'s `SharedGpuContext`.
/// Dropped cleanly on `purge_gpu_resources` and rebuilt on `on_gpu_recovered`.
pub struct ViewportGpu {
    gpu: GpuContext,
    renderer: Renderer,
    timestamps: bool,
    trace: nara_app::profiling::ChromeTraceRecorder,
    // Match delayed timestamp readbacks to their original submission tickets.
    reports: std::collections::VecDeque<(u64, RenderReport)>,
    overlay: OverlayState,
    overlay_3d: OverlayState3d,
    pub(super) spatial_overlay_active: bool,
    registered_texture: Option<fret_wgpu::ExternalTextureHandle>,
    last_output: Option<Arc<WgpuImageOutput>>,
}

impl ViewportGpu {
    pub fn new(instance: wgpu::Instance, shared: &SharedGpuContext) -> Result<Self, ViewportError> {
        let errors = NaraDeviceErrors::new(Arc::clone(&shared.errors));
        let gpu = GpuContext::from_shared(
            instance,
            shared.adapter.clone(),
            shared.device.clone(),
            shared.queue.clone(),
            errors,
        );
        let mut renderer = Renderer::new(gpu.clone());
        nara_post_process::register_stock_post_process(renderer.passes_mut());
        SpriteTilePass::register(renderer.passes_mut())?;
        let (pass, overlay) = EditorOverlayPass::new();
        pass.register(renderer.passes_mut())
            .map_err(WgpuRenderError::from)?;
        nara_render_3d::Gpu3dPass::default().register(renderer.passes_mut())?;
        let (pass, overlay_3d) = EditorOverlay3dPass::new();
        pass.register(renderer.passes_mut())
            .map_err(WgpuRenderError::from)?;
        Ok(Self {
            overlay_3d,
            spatial_overlay_active: false,
            gpu,
            renderer,
            timestamps: false,
            trace: nara_app::profiling::ChromeTraceRecorder::new(0),
            reports: Default::default(),
            overlay,
            registered_texture: None,
            last_output: None,
        })
    }

    pub(super) fn timestamps_supported(&self) -> bool {
        self.timestamps
    }

    pub(super) fn retain_report(&mut self, frame_index: u64, report: RenderReport) {
        if self.timestamps {
            // Limit retention even if a driver stops delivering readbacks.
            if self.reports.len() >= 8 {
                self.reports.pop_front();
            }
            self.reports.push_back((frame_index, report));
        }
    }

    pub(super) fn sample_gpu(&mut self, sample: &mut nara_editor_core::ProfilerFrameSample) {
        sample.gpu_timestamps_supported = self.timestamps;
        if !self.timestamps {
            return;
        }
        let spans = self.renderer.latest_gpu_trace_spans(&self.trace);
        let Some(frame) = spans.first().map(|s| s.frame_index) else {
            return;
        };
        let Some(index) = self.reports.iter().position(|(id, _)| *id == frame) else {
            return;
        };
        let mut budget = nara_app::profiling::RuntimeBudgetSnapshot {
            frame_index: frame,
            ..Default::default()
        };
        if !matches!(
            self.renderer
                .populate_gpu_budget(&mut budget, &self.reports[index].1),
            nara_render_core::gpu::GpuTimingState::Collected
        ) {
            return;
        }
        self.reports.drain(..=index);
        sample.gpu_ms = budget.gpu_frame_ms.map(|ms| ms as f32);
        sample.gpu_passes = spans
            .into_iter()
            .map(|span| nara_editor_core::GpuPassTimingSample {
                label: span.label,
                gpu_ms: span.duration_us as f32 / 1000.,
            })
            .collect();
    }
    pub(super) fn update_spatial_overlay(
        &mut self,
        frame: Option<nara_editor_gizmo::OverlayFrame3d>,
    ) {
        if frame.is_some() || self.spatial_overlay_active {
            self.spatial_overlay_active = frame.is_some();
            self.overlay_3d.update(frame.unwrap_or_default());
        }
    }

    pub fn render_and_publish(
        &mut self,
        world: &World,
        input: &RenderInput,
        overlay: OverlayFrame,
        extraction: SpriteRenderStats,
        ui_renderer: &mut WgpuUiRenderer,
    ) -> Result<(RenderedFrame, bool), ViewportError> {
        self.overlay.update(overlay);
        let (output, report) = self
            .renderer
            .render_to_image(world, input)
            .map_err(|error| match error {
                WgpuRenderError::TargetsBusy => ViewportError::TargetsBusy,
                other => other.into(),
            })?;

        use nara_render_core::gpu::GpuTimingState;
        self.timestamps = matches!(
            self.renderer
                .populate_gpu_budget(&mut Default::default(), &report),
            GpuTimingState::Pending | GpuTimingState::Collected
        );
        let owner = Arc::new(output.clone());
        let texture = owner.native_texture().ok_or(ViewportError::InvalidOutput)?;
        if texture.format() != WgpuImageOutput::FORMAT
            || !texture.usage().contains(
                wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            )
        {
            return Err(ViewportError::InvalidOutput);
        }
        let owner_any: Arc<dyn std::any::Any + Send + Sync> = owner.clone();
        // `WgpuImageOutput::FORMAT` is `Rgba8UnormSrgb`, whose hardware texture
        // sampling already linearizes samples, so Fret requires `ColorTransfer::Linear`.
        let desc = ExternalTextureDesc::from_texture(
            texture.clone(),
            ColorTransfer::Linear,
            AlphaMode::Premultiplied,
            TextureSamplerDesc::LINEAR,
        )
        .with_owner(owner_any);

        let imported = self.registered_texture.is_none();
        if let Some(handle) = &self.registered_texture {
            handle
                .update(ui_renderer, desc)
                .map_err(|error| ViewportError::FretTexture(error.to_string()))?;
        } else {
            self.registered_texture = Some(
                ui_renderer
                    .register_external_texture_handle(SCENE_TEXTURE_ID, desc)
                    .map_err(|error| ViewportError::FretTexture(error.to_string()))?,
            );
        }
        if let Some(handle) = &self.registered_texture {
            handle.mark_updated(ui_renderer);
        }
        self.last_output = Some(owner);

        Ok((
            RenderedFrame {
                output,
                report,
                texture_cache: self.renderer.texture_cache_stats(),
                extraction,
                residency: self.renderer.residency_snapshot(),
            },
            imported,
        ))
    }

    pub fn save_last_viewport_png(&self, path: &Path) -> Result<()> {
        let output = self
            .last_output
            .as_ref()
            .context("No viewport image has been rendered yet")?;
        let texture = output
            .native_texture()
            .context("Viewport output has no native WGPU texture")?;
        let extent = output.extent();
        let rgba = readback_rgba8(&self.gpu, texture)?;
        let png = encode_rgba8_png(extent.width, extent.height, &rgba)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, png)?;
        Ok(())
    }

    pub fn gpu_context(&self) -> &GpuContext {
        &self.gpu
    }
}

#[cfg(test)]
impl ViewportGpu {
    pub(super) fn read_pixels(&mut self) -> Vec<u8> {
        let texture = self.last_output.as_ref().unwrap().native_texture().unwrap();
        let bytes = readback_rgba8(&self.gpu, texture).unwrap();
        self.renderer.check_errors().unwrap();
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Barrier,
        atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn loss_fires_once_and_late_subscribers_run_immediately() {
        let state = Arc::new(DeviceErrorState::default());
        let errors = NaraDeviceErrors::new(state.clone());
        let calls = Arc::new(AtomicUsize::new(0));
        let observer: Arc<dyn Fn() + Send + Sync> = {
            let calls = calls.clone();
            let errors = errors.clone();
            Arc::new(move || {
                assert!(errors.observe_error(&mut 0).is_some());
                calls.fetch_add(1, Ordering::Relaxed);
            })
        };
        errors.on_device_lost(&observer);
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        state.request_recovery("loss");
        state.request_recovery("duplicate");
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        errors.on_device_lost(&observer);
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        NaraDeviceErrors::new(state).on_device_lost(&observer);
        assert_eq!(calls.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn concurrent_registration_cannot_miss_loss() {
        for _ in 0..64 {
            let state = Arc::new(DeviceErrorState::default());
            let errors = NaraDeviceErrors::new(state.clone());
            let calls = Arc::new(AtomicUsize::new(0));
            let observer: Arc<dyn Fn() + Send + Sync> = {
                let calls = calls.clone();
                Arc::new(move || {
                    calls.fetch_add(1, Ordering::Relaxed);
                })
            };
            let start = Barrier::new(2);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    start.wait();
                    state.request_recovery("loss");
                });
                start.wait();
                errors.on_device_lost(&observer);
            });
            assert_eq!(calls.load(Ordering::Relaxed), 1);
        }
    }

    #[test]
    fn concurrent_reports_publish_increasing_sequences() {
        let state = Arc::new(DeviceErrorState::default());
        let errors = NaraDeviceErrors::new(state.clone());
        let start = Barrier::new(5);
        let mut cursor = 0;
        std::thread::scope(|scope| {
            let writers: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        for _ in 0..512 {
                            state.report_error("diagnostic");
                        }
                    })
                })
                .collect();
            start.wait();
            while writers.iter().any(|writer| !writer.is_finished()) {
                let previous = cursor;
                if errors.observe_error(&mut cursor).is_some() {
                    assert!(cursor > previous);
                }
                let mut latest = 0;
                errors.observe_error(&mut latest);
                assert!(latest >= cursor);
                std::thread::yield_now();
            }
        });
        errors.observe_error(&mut cursor);
        assert_eq!(cursor, 4 * 512);
        assert!(errors.observe_error(&mut cursor).is_none());
    }
}
