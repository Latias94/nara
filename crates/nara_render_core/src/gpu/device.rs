use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

mod capabilities;
mod contract;
#[cfg(not(target_family = "wasm"))]
mod native;
mod profile;
mod queue;
mod request;
mod requirements;
mod submission;

pub use capabilities::*;
pub use contract::*;
use contract::{effective_contract, lacks_compute_storage, validate_core};
use nara_render_settings::{GpuShaderContract, PlatformTier, RuntimeRenderProfile};
use nara_window::backend::{WindowPresentationStamp, WindowSurfaceLease};
#[cfg(not(target_family = "wasm"))]
pub use native::*;
pub use profile::*;
pub use requirements::*;
pub use submission::*;

use super::{
    GpuCallbackHub, GpuEpoch, GpuMap, GpuSubmission, PersistentPipelineCache, PipelineCacheConfig,
    WgpuImageOutput, WgpuRenderError,
    work::{GpuBoundary, GpuEvent},
};

/// Observes the callbacks installed by the owner of a shared device.
pub trait GpuDeviceErrors: Send + Sync {
    /// Returns the latest uncaptured error once for each observer's cursor.
    fn observe_error(&self, cursor: &mut u64) -> Option<String>;

    /// Registers a weak observer for device loss, invoking it immediately if already lost.
    fn on_device_lost(&self, observer: &Arc<dyn Fn() + Send + Sync>);

    /// Registers a weak observer when the host can forward errors directly from its callback.
    /// Hosts without callback forwarding can expose errors through `observe_error` instead.
    fn on_uncaptured_error(&self, _observer: &Arc<SharedGpuErrorObserver>) -> bool {
        false
    }
}

pub type SharedGpuErrorObserver = dyn Fn(String) + Send + Sync;

struct SharedSignals {
    source: Arc<dyn GpuDeviceErrors>,
    _loss_observer: Arc<dyn Fn() + Send + Sync>,
    error_observer: Option<Arc<SharedGpuErrorObserver>>,
    cursor: AtomicU64,
}

struct ManagedPipelineCache {
    cache: PersistentPipelineCache,
    path: PathBuf,
}

#[cfg(not(target_family = "wasm"))]
fn try_store_managed_pipeline_cache(
    slot: &OnceLock<ManagedPipelineCache>,
    cache: PersistentPipelineCache,
    path: PathBuf,
) -> bool {
    if cache.pipeline_cache().is_none() {
        return false;
    }
    slot.set(ManagedPipelineCache { cache, path }).is_ok()
}

struct DeviceBinding {
    memoryless_attachments: bool,
    capabilities: GpuCapabilitiesSummary,
    queue: wgpu::Queue,
    device: wgpu::Device,
    adapter: wgpu::Adapter,
    instance: wgpu::Instance,
    hub: Arc<GpuCallbackHub>,
    shared: Option<SharedSignals>,
    #[cfg(feature = "gpu-resource-stats")]
    compute_buffer_creations: AtomicU64,
    pipeline_cache: OnceLock<ManagedPipelineCache>,
}

/// The device, queue, and error callbacks used by a renderer for its entire lifetime.
#[derive(Clone)]
pub struct GpuContext {
    binding: Arc<DeviceBinding>,
}

/// Buffer allocated by the context and eligible for managed mapping in its epoch.
#[derive(Debug)]
pub struct GpuMapBuffer {
    buffer: wgpu::Buffer,
    epoch: GpuEpoch,
}

impl GpuMapBuffer {
    pub fn buffer(&self) -> &wgpu::Buffer {
        &self.buffer
    }
}

pub(super) type StagingMapResults = Vec<Result<GpuMap, WgpuRenderError>>;

impl GpuContext {
    /// True only when the adapter explicitly reports memory savings for transient attachments.
    pub fn transient_saves_memory(&self) -> bool {
        self.binding
            .capabilities
            .material_submission
            .transient_saves_memory
    }

    pub(super) fn memoryless_attachments(&self) -> bool {
        self.binding.memoryless_attachments
    }

    pub fn capabilities(&self) -> GpuCapabilitiesSummary {
        self.binding.capabilities
    }

    /// Returns the texture compression capabilities actually enabled on this device.
    #[must_use]
    pub fn texture_capabilities(&self) -> nara_asset::TextureCapabilities {
        texture_capabilities_from_features(self.device().features())
    }

    /// Checks attachment and color resolve support on the opened device.
    #[must_use]
    pub fn supports_msaa_4x(&self, formats: &[wgpu::TextureFormat]) -> bool {
        let features = self.device().features();
        formats
            .iter()
            .all(|&format| device_supports_msaa_4x(self.adapter(), features, format))
    }

    pub fn feature_tier(&self) -> GpuFeatureTier {
        self.capabilities().tier
    }

    pub fn instance(&self) -> &wgpu::Instance {
        &self.binding.instance
    }

    pub fn adapter(&self) -> &wgpu::Adapter {
        &self.binding.adapter
    }

    pub fn device(&self) -> &wgpu::Device {
        &self.binding.device
    }

    /// Returns the effective format features for this device and backend.
    pub fn format_features(&self, format: wgpu::TextureFormat) -> wgpu::TextureFormatFeatures {
        super::texture_cache::device_format_features(
            self.adapter(),
            self.device().features(),
            format,
        )
    }

    pub fn queue(&self) -> &wgpu::Queue {
        &self.binding.queue
    }

    /// Loads and attaches a managed [`PersistentPipelineCache`] once for this device.
    ///
    /// Returns `true` if a live driver pipeline cache was installed, or `false` if disabled,
    /// unsupported on the current target/device (such as Wasm, non-Vulkan backends, or devices
    /// without `PIPELINE_CACHE`), or already installed.
    pub fn install_pipeline_cache(&self, config: &PipelineCacheConfig) -> bool {
        #[cfg(target_family = "wasm")]
        {
            let _ = config;
            false
        }
        #[cfg(not(target_family = "wasm"))]
        {
            let Some(path) = config.cache_path() else {
                return false;
            };
            if self.binding.pipeline_cache.get().is_some() {
                return false;
            }
            // SAFETY: `self.adapter()` created `self.device()`. The caller supplies a trusted
            // local cache directory through `PipelineCacheConfig`, and `PersistentPipelineCache`
            // verifies the NPLC v1 magic/version, adapter+shader identity, size, and digest.
            let cache = unsafe {
                PersistentPipelineCache::load_or_create(
                    self.device(),
                    self.adapter(),
                    &path,
                    config.shader_fingerprint,
                )
            };
            try_store_managed_pipeline_cache(&self.binding.pipeline_cache, cache, path)
        }
    }

    /// Returns the active driver pipeline cache handle for descriptors created on this device.
    #[must_use]
    pub fn pipeline_cache(&self) -> Option<&wgpu::PipelineCache> {
        self.binding
            .pipeline_cache
            .get()
            .and_then(|managed| managed.cache.pipeline_cache())
    }

    /// Returns the managed persistent pipeline cache wrapper when installed on this device.
    #[must_use]
    pub fn persistent_pipeline_cache(&self) -> Option<&PersistentPipelineCache> {
        self.binding
            .pipeline_cache
            .get()
            .map(|managed| &managed.cache)
    }

    /// Returns the target `.nplc` file path associated with the installed persistent cache.
    #[must_use]
    pub fn pipeline_cache_path(&self) -> Option<&Path> {
        self.binding
            .pipeline_cache
            .get()
            .map(|managed| managed.path.as_path())
    }

    /// Safely creates any missing parent cache directory and atomically flushes the driver
    /// pipeline cache to disk on desktop targets. No-op returning `Ok(())` on Wasm or when disabled.
    pub fn flush_pipeline_cache(&self) -> std::io::Result<()> {
        #[cfg(any(
            windows,
            target_os = "android",
            target_os = "freebsd",
            target_os = "linux"
        ))]
        if let Some(managed) = self.binding.pipeline_cache.get()
            && managed.cache.pipeline_cache().is_some()
        {
            return managed.cache.flush_to_path_creating_dir(&managed.path);
        }
        Ok(())
    }

    /// Best-effort pipeline cache flush that emits a warning diagnostic on error instead of failing.
    pub fn flush_pipeline_cache_best_effort(&self, host_label: &str) {
        if let Err(error) = self.flush_pipeline_cache() {
            nara_app::diagnostics::emit_diagnostic_to_tracing(&nara_core::Diagnostic {
                code: Some("nara.render.pipeline_cache.flush_failed".into()),
                location: None,
                severity: nara_core::DiagnosticSeverity::Warning,
                message: format!("{host_label}: failed to flush GPU pipeline cache: {error}"),
            });
        }
    }

    pub(super) fn record_compute_buffer_creation(&self) {
        #[cfg(feature = "gpu-resource-stats")]
        self.binding
            .compute_buffer_creations
            .fetch_add(1, Ordering::Relaxed);
    }

    #[cfg(feature = "gpu-resource-stats")]
    pub(super) fn take_compute_buffer_creations(&self) -> u64 {
        self.binding
            .compute_buffer_creations
            .swap(0, Ordering::Relaxed)
    }

    pub fn is_lost(&self) -> bool {
        self.callbacks().is_lost()
    }

    pub fn epoch(&self) -> GpuEpoch {
        self.callbacks().epoch()
    }

    pub fn callbacks(&self) -> &GpuCallbackHub {
        &self.binding.hub
    }

    pub(super) fn unavailable_signal(&self) -> &Arc<AtomicBool> {
        &self.callbacks().ingress.unavailable
    }

    /// Acquires the exclusive owner boundary for this GPU epoch.
    pub fn owner(&self) -> Result<GpuBoundary<'_>, WgpuRenderError> {
        self.callbacks().owner()
    }

    /// Polls once to service native callbacks. Resource retirement uses the hub's verified
    /// completion events, including on browsers where the returned poll status is stateless.
    pub fn poll(&self) -> Result<wgpu::PollStatus, WgpuRenderError> {
        self.poll_owned(&self.owner()?)
    }

    fn validate_owner(&self, owner: &GpuBoundary<'_>) -> Result<(), WgpuRenderError> {
        if !owner.belongs_to(self.callbacks()) {
            return Err(WgpuRenderError::Validation(
                "GPU boundary belongs to a different callback hub".into(),
            ));
        }
        Ok(())
    }

    pub(super) fn poll_owned(
        &self,
        owner: &GpuBoundary<'_>,
    ) -> Result<wgpu::PollStatus, WgpuRenderError> {
        self.validate_owner(owner)?;
        self.bridge_shared_error();
        owner.poll_once(|| self.device_removed(), |mode| self.device().poll(mode))
    }

    /// Drains queued GPU callback events while holding the owner boundary.
    pub fn collect(&self, owner: &GpuBoundary<'_>) -> Result<(), WgpuRenderError> {
        self.validate_owner(owner)?;
        self.bridge_shared_error();
        owner.collect_checking(|| self.device_removed())
    }

    /// Checks whether the device epoch is still live and records device loss if removed.
    pub fn check_device_health(&self, owner: &GpuBoundary<'_>) -> Result<(), WgpuRenderError> {
        self.validate_owner(owner)?;
        owner.check_live()?;
        if self.device_removed() {
            self.callbacks().ingress.device_lost();
        }
        owner.check_live()
    }

    /// Keep both owners through handoff and confirmation. External texture producers
    /// supply the original revision in the stamp and perform the handoff in submit.
    pub fn present_with(
        &self,
        lease: &WindowSurfaceLease,
        permit: nara_window::PresentationPermit,
        stamp: WindowPresentationStamp,
        submit: impl FnOnce(&wgpu::Queue),
    ) -> Result<bool, WgpuRenderError> {
        let owner = self.owner()?;
        self.collect(&owner)?;
        let _operation = lease.lock_operations();
        self.check_device_health(&owner)?;
        let Some(receipt) = lease.consume_permit(permit, self.epoch().nonzero(), stamp) else {
            return Ok(false);
        };
        owner.check_live()?;
        submit(self.queue());
        self.check_device_health(&owner)?;
        Ok(lease.confirm_presented(receipt, self.unavailable_signal()))
    }

    fn device_removed(&self) -> bool {
        #[cfg(target_os = "windows")]
        {
            dx12_device_removed(self.device())
        }
        #[cfg(not(target_os = "windows"))]
        {
            false
        }
    }

    /// Closes the epoch at the owner boundary, cancelling any remaining work and revoking
    /// its leases. A borrowed context leaves destruction of the raw device to its host.
    pub fn retire(&self) -> Result<(), WgpuRenderError> {
        let owner = self.owner()?;
        owner.close();
        drop(owner);
        Ok(())
    }

    /// Observes a lost device or the latest error after the caller's last observation.
    pub fn check_signal(&self, cursor: &mut u64) -> Result<(), WgpuRenderError> {
        self.callbacks().check_live()?;
        self.bridge_shared_error();
        self.callbacks()
            .observe_error(cursor)
            .map_or(Ok(()), |error| Err(WgpuRenderError::Device(error)))
    }

    fn bridge_shared_error(&self) {
        if let Some(shared) = &self.binding.shared
            && shared.error_observer.is_none()
        {
            let previous = shared.cursor.load(Ordering::Acquire);
            let mut cursor = previous;
            if let Some(error) = shared.source.observe_error(&mut cursor)
                && shared
                    .cursor
                    .compare_exchange(previous, cursor, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                self.binding.hub.ingress.record_error(error);
            }
        }
    }

    /// Drops `resources` alongside this context on the GPU retirement worker.
    pub fn retire_on_worker(self, resources: impl Send + 'static) {
        super::work::retire_on_worker((resources, self));
    }
}

pub(super) fn capture_gpu_errors<T>(
    device: &wgpu::Device,
    operation: impl FnOnce() -> T,
) -> (
    T,
    [impl std::future::Future<Output = Option<wgpu::Error>>; 3],
) {
    use wgpu::ErrorFilter::{Internal, OutOfMemory, Validation};
    let [oom, internal, validation] =
        [OutOfMemory, Internal, Validation].map(|filter| device.push_error_scope(filter));
    (
        operation(),
        [validation, internal, oom].map(wgpu::ErrorScopeGuard::pop),
    )
}

pub(super) fn scoped_gpu_error(error: wgpu::Error) -> WgpuRenderError {
    match error {
        wgpu::Error::Validation { description, .. } => WgpuRenderError::Validation(description),
        error => WgpuRenderError::Device(error.to_string()),
    }
}

#[cfg(target_os = "windows")]
fn dx12_device_removed(device: &wgpu::Device) -> bool {
    // SAFETY: wgpu checks the backend. We only borrow the DX12 handles under its guard.
    let hal = unsafe { device.as_hal::<wgpu::hal::api::Dx12>() };
    hal.is_some_and(|device| {
        // SAFETY: The HAL guard keeps this ID3D12Device alive for the read-only COM query.
        unsafe { device.raw_device().GetDeviceRemovedReason().is_err() }
    })
}

/// Uses a validation scope only for application-supplied shader code and its pipeline.
#[cfg(not(target_family = "wasm"))]
pub fn validate_custom_pipeline<T>(
    device: &wgpu::Device,
    create: impl FnOnce() -> T,
) -> Result<T, WgpuRenderError> {
    use std::{
        future::Future,
        pin::pin,
        task::{Context, Poll, Waker},
    };

    let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let result = create();
    let mut context = Context::from_waker(Waker::noop());
    match pin!(scope.pop()).poll(&mut context) {
        Poll::Ready(None) => Ok(result),
        Poll::Ready(Some(error)) => Err(WgpuRenderError::Validation(error.to_string())),
        Poll::Pending => Err(WgpuRenderError::Validation(
            "shader or pipeline validation is still pending".into(),
        )),
    }
}

/// Browser pipeline errors reach the device observer asynchronously after Naga validation.
#[cfg(target_family = "wasm")]
pub fn validate_custom_pipeline<T>(
    _device: &wgpu::Device,
    create: impl FnOnce() -> T,
) -> Result<T, WgpuRenderError> {
    Ok(create())
}

// The disabled binary must not contain an environment-based opt-in.
#[cfg(all(test, not(feature = "timestamp-support")))]
use DISABLED_PROFILER as render_stats_enabled;
#[cfg(all(test, not(feature = "timestamp-support")))]
const DISABLED_PROFILER: () = ();
#[cfg(all(test, not(feature = "timestamp-support")))]
#[test]
fn disabled_profiler_has_no_environment_reader() {
    let () = render_stats_enabled;
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "../../tests/unit/gpu/device.rs"]
mod tests;

#[cfg(feature = "timestamp-support")]
pub(super) fn timestamp_policy_enabled() -> bool {
    cfg!(feature = "gpu-timestamps") || render_stats_enabled()
}

#[cfg(all(test, feature = "timestamp-support"))]
thread_local! {
    pub(super) static STATS_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Returns whether periodic native render stats logging is requested via `NARA_RENDER_STATS=1`.
#[cfg(feature = "timestamp-support")]
pub fn render_stats_enabled() -> bool {
    #[cfg(test)]
    STATS_READS.update(|n| n + 1);
    cfg!(not(target_family = "wasm"))
        && std::env::var_os("NARA_RENDER_STATS").is_some_and(|v| v == "1")
}
