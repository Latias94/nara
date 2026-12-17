use std::{
    path::Path,
    sync::{
        Arc, Mutex, PoisonError, Weak,
        atomic::{AtomicU64, Ordering},
    },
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
    GpuContext, GpuDeviceErrors, RenderInput, RenderReport, Renderer, SharedGpuErrorObserver,
    TextureCacheStats, WgpuImageOutput, WgpuRenderError, readback_rgba8,
};
use nara_render_host::encode_rgba8_png;

use super::ViewportError;

pub const SCENE_TEXTURE_ID: TextureId = TextureId(1);

/// Bridges `fret_host::DeviceErrorState` to Nara's `GpuDeviceErrors` trait with instant
/// callback forwarding for both uncaptured errors and device loss.
pub struct NaraDeviceErrors {
    state: Arc<DeviceErrorState>,
    inner: Mutex<NaraErrorObservers>,
    seq: AtomicU64,
    _wake: Mutex<Option<fret_host::surface::DeviceWakeSubscription>>,
}

#[derive(Default)]
struct NaraErrorObservers {
    latest: Option<(u64, String)>,
    loss_observers: Vec<Weak<dyn Fn() + Send + Sync>>,
    error_observers: Vec<Weak<SharedGpuErrorObserver>>,
}

impl NaraDeviceErrors {
    pub fn new(state: Arc<DeviceErrorState>) -> Arc<Self> {
        let adapter = Arc::new(Self {
            state: Arc::clone(&state),
            inner: Mutex::new(NaraErrorObservers::default()),
            seq: AtomicU64::new(0),
            _wake: Mutex::new(None),
        });
        let weak = Arc::downgrade(&adapter);
        let sub = state.attach(Arc::new(move |_device, error, lost| {
            let Some(adapter) = weak.upgrade() else {
                return;
            };
            let seq = adapter.seq.fetch_add(1, Ordering::AcqRel) + 1;
            let (loss_cbs, err_cbs) = {
                let mut guard = adapter.inner.lock().unwrap_or_else(PoisonError::into_inner);
                guard.latest = Some((seq, error.to_string()));
                let loss_cbs: Vec<_> = if lost {
                    guard.loss_observers.retain(|w| w.strong_count() > 0);
                    guard
                        .loss_observers
                        .iter()
                        .filter_map(Weak::upgrade)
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
        if self.state.is_lost() {
            observer();
            return;
        }
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        guard.loss_observers.push(Arc::downgrade(observer));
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
    let force_fallback = std::env::var_os("NARA_WGPU_FORCE_FALLBACK")
        .is_some_and(|value| !value.is_empty() && value != "0");
    let backends = match std::env::var("WGPU_BACKEND").ok().as_deref() {
        Some("vulkan") => wgpu::Backends::VULKAN,
        Some("dx12") => wgpu::Backends::DX12,
        Some("metal") => wgpu::Backends::METAL,
        _ => wgpu::Backends::all(),
    };
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = backends;
    let instance = wgpu::Instance::new(descriptor);

    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        compatible_surface: None,
        force_fallback_adapter: force_fallback,
        apply_limit_buckets: false,
    }))
    .or_else(|_| {
        pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            compatible_surface: None,
            force_fallback_adapter: true,
            apply_limit_buckets: false,
        }))
    })
    .context("No compatible WGPU adapter available for Nara Editor")?;

    let mut required_limits = wgpu::Limits::default().using_resolution(adapter.limits());
    if adapter.get_info().backend == wgpu::Backend::Dx12 {
        required_limits.max_non_sampler_bindings =
            required_limits.max_non_sampler_bindings.min(65_536);
    }
    // Both passes target WebGPU core. Wireframe is shader-based, including on software adapters.
    let required_features = wgpu::Features::empty();
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some("Nara Editor Shared Device"),
        required_features,
        required_limits: required_limits.clone(),
        memory_hints: wgpu::MemoryHints::Performance,
        ..Default::default()
    }))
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
}

/// Owns the device-bound Nara `Renderer` attached to `fret-host`'s `SharedGpuContext`.
/// Dropped cleanly on `purge_gpu_resources` and rebuilt on `on_gpu_recovered`.
pub struct ViewportGpu {
    gpu: GpuContext,
    renderer: Renderer,
    overlay: OverlayState,
    overlay_3d: OverlayState3d,
    pub(super) spatial_overlay_active: bool,
    registered_texture: bool,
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
            overlay,
            registered_texture: false,
            last_output: None,
        })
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

        let imported = if self.registered_texture {
            ui_renderer
                .update_external_texture(SCENE_TEXTURE_ID, desc)
                .map_err(|error| ViewportError::FretTexture(error.to_string()))?;
            false
        } else {
            ui_renderer
                .register_external_texture(SCENE_TEXTURE_ID, desc)
                .map_err(|error| ViewportError::FretTexture(error.to_string()))?;
            self.registered_texture = true;
            true
        };
        self.last_output = Some(owner);

        Ok((
            RenderedFrame {
                output,
                report,
                texture_cache: self.renderer.texture_cache_stats(),
                extraction,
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
