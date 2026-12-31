use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

mod contract;
mod profile;
mod submission;
pub use contract::*;
use contract::{effective_contract, lacks_compute_storage, validate_core};
use nara_render_settings::{GpuShaderContract, PlatformTier, RuntimeRenderProfile};
use nara_window::backend::{WindowPresentationStamp, WindowSurfaceLease};
pub use profile::*;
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

/// Effective rendering tier after applying caller and environment ceilings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum GpuFeatureTier {
    /// WebGL2 or another adapter without usable compute shaders.
    DownlevelNoCompute,
    /// Compute shaders and storage buffers are available.
    FullCompute,
}

/// Negotiated capabilities. A tier cap disables compute without hiding
/// independent raster resources such as vertex storage buffers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuCapabilitiesSummary {
    pub tier: GpuFeatureTier,
    pub compute_shaders: bool,
    pub storage_buffers: bool,
    pub storage_textures: bool,
    pub max_storage_textures_per_shader_stage: u32,
    /// Four samples on the linear HDR scene format.
    pub msaa_4x: bool,
    pub timestamp_queries: bool,
    pub material_submission: MaterialSubmissionCaps,
}

fn device_supports_msaa_4x(
    adapter: &wgpu::Adapter,
    features: wgpu::Features,
    format: wgpu::TextureFormat,
) -> bool {
    let caps = super::texture_cache::device_format_features(adapter, features, format);
    supports_attachment(4, features, format, caps)
}

fn supports_attachment(
    samples: u32,
    features: wgpu::Features,
    format: wgpu::TextureFormat,
    caps: wgpu::TextureFormatFeatures,
) -> bool {
    features.contains(format.required_features())
        && caps
            .allowed_usages
            .contains(wgpu::TextureUsages::RENDER_ATTACHMENT)
        && supports_sample_count(samples, format, caps.flags)
}

fn supports_sample_count(
    samples: u32,
    format: wgpu::TextureFormat,
    flags: wgpu::TextureFormatFeatureFlags,
) -> bool {
    flags.sample_count_supported(samples)
        && (samples == 1
            || format.is_depth_stencil_format()
            || flags.contains(wgpu::TextureFormatFeatureFlags::MULTISAMPLE_RESOLVE))
}

#[cfg(not(target_family = "wasm"))]
fn validate_native_request(
    info: &wgpu::AdapterInfo,
    required: wgpu::Features,
    supported: wgpu::Features,
    limits: &wgpu::Limits,
) -> Result<(), WgpuRenderError> {
    let missing = required - supported;
    if !missing.is_empty() {
        return Err(WgpuRenderError::Device(format!(
            "required features unavailable: {missing:?}"
        )));
    }
    if required.contains(wgpu::Features::MULTI_DRAW_INDIRECT_COUNT)
        && !supports_safe_multi_draw_indirect_count(info)
    {
        return Err(WgpuRenderError::Device(
            "MULTI_DRAW_INDIRECT_COUNT unsafe on Lavapipe".into(),
        ));
    }
    if info.backend == wgpu::Backend::Dx12
        && limits.max_non_sampler_bindings > PlatformLimitProfile::DX12_MAX_NON_SAMPLER_BINDINGS
    {
        return Err(WgpuRenderError::Device(
            "DX12 max_non_sampler_bindings exceeds 65536".into(),
        ));
    }
    Ok(())
}

impl GpuCapabilitiesSummary {
    /// Shader ABI derived from the opened device, including externally owned devices.
    #[must_use]
    pub const fn contract(&self) -> GpuShaderContract {
        self.material_submission.contract
    }

    /// Returns whether compute shaders and storage buffers are usable on this context.
    #[must_use]
    pub const fn supports_compute(&self) -> bool {
        self.compute_shaders
    }

    /// Returns whether compute shaders and storage textures are both usable on this context.
    #[must_use]
    pub const fn supports_compute_storage_textures(&self) -> bool {
        self.supports_compute_storage_textures_count(1)
    }

    /// Checks the storage texture budget for one compute stage across all bind groups.
    #[must_use]
    pub const fn supports_compute_storage_textures_count(&self, min_per_stage: u32) -> bool {
        self.compute_shaders && self.max_storage_textures_per_shader_stage >= min_per_stage
    }

    fn capture(
        adapter: &wgpu::Adapter,
        device: &wgpu::Device,
        cap: Option<GpuFeatureTier>,
    ) -> Self {
        Self::derive(
            adapter.get_downlevel_capabilities().flags,
            &device.limits(),
            device.features(),
            adapter.get_info().transient_saves_memory == Some(true),
            device_supports_msaa_4x(adapter, device.features(), wgpu::TextureFormat::Rgba16Float),
            cap,
        )
    }

    fn derive(
        flags: wgpu::DownlevelFlags,
        limits: &wgpu::Limits,
        features: wgpu::Features,
        transient_saves_memory: bool,
        msaa_4x: bool,
        cap: Option<GpuFeatureTier>,
    ) -> Self {
        let storage_buffers = limits.max_storage_buffers_per_shader_stage > 0;
        let compute_shaders = !lacks_compute_storage(flags, limits)
            && cap != Some(GpuFeatureTier::DownlevelNoCompute);
        Self {
            tier: if compute_shaders {
                GpuFeatureTier::FullCompute
            } else {
                GpuFeatureTier::DownlevelNoCompute
            },
            compute_shaders,
            storage_buffers,
            storage_textures: limits.max_storage_textures_per_shader_stage > 0,
            max_storage_textures_per_shader_stage: limits.max_storage_textures_per_shader_stage,
            msaa_4x,
            material_submission: MaterialSubmissionCaps {
                contract: effective_contract(limits, flags),
                ..MaterialSubmissionCaps::capture(features, limits, transient_saves_memory)
            },
            timestamp_queries: features.contains(wgpu::Features::TIMESTAMP_QUERY),
        }
    }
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

fn stable_optional_features(
    supported: wgpu::Features,
    requested: wgpu::Features,
) -> wgpu::Features {
    (supported & requested) - wgpu::Features::all_experimental_mask()
}

fn guarantees_memoryless(info: &wgpu::AdapterInfo) -> bool {
    // Vulkan may fall back to ordinary memory for a particular image.
    info.backend == wgpu::Backend::Metal && info.transient_saves_memory == Some(true)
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

/// Tested per-tier upper ceilings applied when promoting [`wgpu::Limits`] from `adapter.limits()`.
///
/// Desktop promotes high-headroom texture, array, and buffer ceilings while clamping
/// `max_non_sampler_bindings` to `<= 65_536` for DX12 descriptor-heap safety. Web/Wasm tiers
/// remain strictly within WebGPU Core minimums.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlatformLimitProfile {
    pub max_texture_dimension_2d: u32,
    pub max_texture_array_layers: u32,
    pub max_buffer_size: u64,
    pub max_storage_buffer_binding_size: u64,
    pub max_non_sampler_bindings: u32,
}

impl PlatformLimitProfile {
    /// Safety cap for DX12 non-sampler binding descriptor heaps.
    pub const DX12_MAX_NON_SAMPLER_BINDINGS: u32 = 65_536;

    /// Tested Desktop ceilings promoted from adapter capabilities.
    pub const DESKTOP: Self = Self {
        max_texture_dimension_2d: 16_384,
        max_texture_array_layers: 2_048,
        max_buffer_size: 1024 * 1024 * 1024,
        max_storage_buffer_binding_size: 512 * 1024 * 1024,
        max_non_sampler_bindings: Self::DX12_MAX_NON_SAMPLER_BINDINGS,
    };

    /// Strict WebGPU Core ceilings for browser targets.
    pub const WEBGPU_CORE: Self = Self {
        max_texture_dimension_2d: 8_192,
        max_texture_array_layers: 256,
        max_buffer_size: 256 * 1024 * 1024,
        max_storage_buffer_binding_size: 128 * 1024 * 1024,
        max_non_sampler_bindings: Self::DX12_MAX_NON_SAMPLER_BINDINGS,
    };

    #[must_use]
    pub const fn for_tier(tier: PlatformTier) -> Self {
        match tier {
            PlatformTier::Desktop => Self::DESKTOP,
            PlatformTier::WasmStandard
            | PlatformTier::WasmConstrained
            | PlatformTier::MinimalTest => Self::WEBGPU_CORE,
        }
    }
}

/// Returns the default `wgpu::MemoryHints` for `tier` (`Performance` on Desktop, `MemoryUsage`
/// on WebGPU/Wasm targets).
#[must_use]
pub const fn default_memory_hints_for_tier(tier: PlatformTier) -> wgpu::MemoryHints {
    match tier {
        PlatformTier::Desktop | PlatformTier::MinimalTest => wgpu::MemoryHints::Performance,
        PlatformTier::WasmStandard | PlatformTier::WasmConstrained => {
            wgpu::MemoryHints::MemoryUsage
        }
    }
}

/// Device capabilities requested by a renderer when opening its own device.
#[derive(Clone, Debug, nara_ecs::Resource)]
pub struct GpuDeviceRequirements {
    /// Optional ceiling on the effective tier. Never promotes adapter capabilities.
    pub max_feature_tier: Option<GpuFeatureTier>,
    /// Request experimental inline queries when supported. Always disabled on Wasm.
    pub experimental_ray_query: bool,
    /// Preferred shader ceiling for automatic device negotiation.
    pub contract: GpuShaderContract,
    /// Require the Core floor for portable and native contracts.
    pub strict_contract: bool,
    /// Mandatory bits survive optional submission policy or fail device creation.
    pub required_features: wgpu::Features,
    /// Candidates filtered by adapter support and native submission policy.
    pub optional_features: wgpu::Features,
    /// Permit automatic optional features such as profiling timestamps.
    pub allow_auto_optional_features: bool,
    pub required_limits: wgpu::Limits,
    /// Enable immediate data at this byte limit when the selected adapter supports it.
    pub optional_immediate_size: u32,
    /// Allocator hint passed to `wgpu::DeviceDescriptor`. Defaults to `Performance` on native
    /// desktop (`NARA_WGPU_MEMORY_SAVING=1` upgrades to `MemoryUsage`) and `MemoryUsage` on Wasm.
    pub memory_hints: wgpu::MemoryHints,
    /// Optional desktop GPU pipeline cache (`NPLC v1`) loaded when opening the device.
    pub pipeline_cache: Option<PipelineCacheConfig>,
}

impl GpuDeviceRequirements {
    fn supported_optional_features(&self, supported_features: wgpu::Features) -> wgpu::Features {
        let optional_features = self.optional_features;
        #[cfg(feature = "timestamp-support")]
        let optional_features = if self.allow_auto_optional_features && timestamp_policy_enabled() {
            optional_features
                | wgpu::Features::TIMESTAMP_QUERY
                | wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS
        } else {
            optional_features
        };
        stable_optional_features(supported_features, optional_features)
    }

    /// Opt in to wgpu's experimental ray query API, including its potential for driver
    /// or implementation bugs. Unsupported adapters retain the normal rendering path.
    #[must_use]
    pub fn with_experimental_ray_query(mut self, enabled: bool) -> Self {
        self.experimental_ray_query = enabled;
        self
    }
}

impl Default for GpuDeviceRequirements {
    fn default() -> Self {
        Self {
            max_feature_tier: None,
            experimental_ray_query: false,
            contract: RuntimeRenderProfile::for_tier(PlatformTier::for_target()).contract,
            strict_contract: false,
            allow_auto_optional_features: true,
            required_features: wgpu::Features::default(),
            optional_features: wgpu::Features::TEXTURE_COMPRESSION_BC
                | wgpu::Features::TEXTURE_COMPRESSION_ETC2
                | wgpu::Features::TEXTURE_COMPRESSION_ASTC
                | wgpu::Features::PIPELINE_CACHE
                | submission::material_features(),
            required_limits: wgpu::Limits::default(),
            optional_immediate_size: 0,
            memory_hints: default_memory_hints_for_tier(PlatformTier::for_target()),
            pipeline_cache: None,
        }
    }
}

#[cfg(any(test, target_family = "wasm"))]
fn web_device_features(
    requirements: &GpuDeviceRequirements,
    adapter_features: wgpu::Features,
    adapter_limits: &wgpu::Limits,
    optional: wgpu::Features,
) -> Result<wgpu::Features, WgpuRenderError> {
    let supported = adapter_features
        & (wgpu::Features::all_webgpu_mask()
            - wgpu::Features::IMMEDIATES
            - wgpu::Features::INDIRECT_FIRST_INSTANCE);
    let missing = requirements.required_features - supported;
    if !missing.is_empty() {
        return Err(WgpuRenderError::Device(format!(
            "required WebGPU features unavailable: {missing:?}"
        )));
    }
    let mut allowed = adapter_limits.clone();
    allowed.zero_native_only();
    allowed.max_immediate_size = 0;
    allowed.max_buffers_and_acceleration_structures_per_shader_stage =
        wgpu::Limits::default().max_buffers_and_acceleration_structures_per_shader_stage;
    let mut result = Ok(());
    requirements.required_limits.check_limits_with_fail_fn(
        &allowed,
        true,
        |limit, requested, available| {
            result = Err(WgpuRenderError::Device(format!(
                "required WebGPU limit {limit} unavailable: requested {requested}, supported {available}"
            )));
        },
    );
    result?;
    Ok(requirements.required_features | (supported & optional))
}

pub(super) type StagingMapResults = Vec<Result<GpuMap, WgpuRenderError>>;

impl GpuContext {
    /// Imports a host-owned device once. Clone the returned context to share the device binding,
    /// callbacks, tickets, and owner boundary with additional renderers and host consumers.
    /// The host forwards loss notifications and exposes uncaptured errors through its observer.
    pub fn from_shared(
        instance: wgpu::Instance,
        adapter: wgpu::Adapter,
        device: wgpu::Device,
        queue: wgpu::Queue,
        errors: Arc<dyn GpuDeviceErrors>,
    ) -> Self {
        let epoch = GpuEpoch::next().expect("GPU epoch counter exhausted");
        let hub = Arc::new(GpuCallbackHub::new(epoch));
        let ingress = Arc::downgrade(&hub.ingress);
        let loss_observer: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Some(ingress) = ingress.upgrade() {
                ingress.device_lost();
            }
        });
        errors.on_device_lost(&loss_observer);
        let ingress = Arc::downgrade(&hub.ingress);
        let error_observer: Arc<SharedGpuErrorObserver> = Arc::new(move |error| {
            if let Some(ingress) = ingress.upgrade() {
                ingress.record_error(error);
            }
        });
        let error_observer = errors
            .on_uncaptured_error(&error_observer)
            .then_some(error_observer);
        #[cfg(not(target_family = "wasm"))]
        let cap = match force_no_compute() {
            Ok(force) => force.then_some(GpuFeatureTier::DownlevelNoCompute),
            Err(error) => {
                hub.ingress.record_error(error.to_string());
                Some(GpuFeatureTier::DownlevelNoCompute)
            }
        };
        #[cfg(target_family = "wasm")]
        let cap = None;
        Self {
            binding: Arc::new(DeviceBinding {
                memoryless_attachments: guarantees_memoryless(&adapter.get_info()),
                capabilities: GpuCapabilitiesSummary::capture(&adapter, &device, cap),
                instance,
                adapter,
                device,
                queue,
                hub,
                #[cfg(feature = "gpu-resource-stats")]
                compute_buffer_creations: AtomicU64::new(0),
                pipeline_cache: OnceLock::new(),
                shared: Some(SharedSignals {
                    source: errors,
                    _loss_observer: loss_observer,
                    error_observer,
                    cursor: AtomicU64::new(0),
                }),
            }),
        }
    }

    /// Requests an application-owned GPU context before starting native rendering.
    #[cfg(not(target_family = "wasm"))]
    pub fn request(
        instance: wgpu::Instance,
        compatible_surface: Option<&wgpu::Surface<'_>>,
    ) -> Result<Self, WgpuRenderError> {
        pollster::block_on(Self::request_async(instance, compatible_surface))
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn request_with_requirements(
        instance: wgpu::Instance,
        compatible_surface: Option<&wgpu::Surface<'_>>,
        requirements: GpuDeviceRequirements,
    ) -> Result<Self, WgpuRenderError> {
        pollster::block_on(Self::request_async_with_requirements(
            instance,
            compatible_surface,
            requirements,
        ))
    }

    /// Requests a native device and enables the given immediate byte limit when supported.
    #[cfg(not(target_family = "wasm"))]
    pub fn request_with_optional_immediates(
        instance: wgpu::Instance,
        compatible_surface: Option<&wgpu::Surface<'_>>,
        immediate_size: u32,
    ) -> Result<Self, WgpuRenderError> {
        Self::request_with_requirements(
            instance,
            compatible_surface,
            GpuDeviceRequirements {
                optional_immediate_size: immediate_size,
                ..Default::default()
            },
        )
    }

    pub async fn request_async(
        instance: wgpu::Instance,
        compatible_surface: Option<&wgpu::Surface<'_>>,
    ) -> Result<Self, WgpuRenderError> {
        Self::request_async_with_requirements(
            instance,
            compatible_surface,
            GpuDeviceRequirements::default(),
        )
        .await
    }

    pub async fn request_async_with_requirements(
        instance: wgpu::Instance,
        compatible_surface: Option<&wgpu::Surface<'_>>,
        requirements: GpuDeviceRequirements,
    ) -> Result<Self, WgpuRenderError> {
        Self::request_for_epoch(
            GpuEpoch::next()?,
            instance,
            compatible_surface,
            requirements,
            None,
            None,
        )
        .await
    }

    pub async fn request_for_epoch(
        epoch: GpuEpoch,
        instance: wgpu::Instance,
        compatible_surface: Option<&wgpu::Surface<'_>>,
        mut requirements: GpuDeviceRequirements,
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
        on_adapter: Option<&(dyn Fn() + Sync)>,
    ) -> Result<Self, WgpuRenderError> {
        #[cfg(target_family = "wasm")]
        let force_fallback_adapter = false;
        #[cfg(not(target_family = "wasm"))]
        let env = GpuEnvConfig::from_env()?;
        #[cfg(not(target_family = "wasm"))]
        let force_fallback_adapter = env.force_fallback_adapter;
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                compatible_surface,
                force_fallback_adapter,
                #[cfg(not(target_family = "wasm"))]
                power_preference: power_preference(force_fallback_adapter),
                #[cfg(target_family = "wasm")]
                power_preference: wgpu::PowerPreference::HighPerformance,
                ..Default::default()
            })
            .await
            .map_err(|error| WgpuRenderError::Device(error.to_string()))?;
        if let Some(on_adapter) = on_adapter {
            on_adapter();
        }
        let info = adapter.get_info();
        nara_app::diagnostics::emit_diagnostic_to_tracing(&nara_core::Diagnostic {
            code: Some("nara.render.adapter".into()),
            location: None,
            severity: nara_core::DiagnosticSeverity::Info,
            message: format!(
                "GPU name={} backend={:?} device_type={:?} driver={} driver_info={}",
                info.name, info.backend, info.device_type, info.driver, info.driver_info
            ),
        });
        let supported_features = adapter.features();
        let optional_features = requirements.supported_optional_features(supported_features);
        let supported_limits = adapter.limits();
        #[cfg(not(target_family = "wasm"))]
        if env.force_no_compute {
            requirements.max_feature_tier = Some(GpuFeatureTier::DownlevelNoCompute);
        }
        let flags = adapter.get_downlevel_capabilities().flags;
        let incompatible =
            |error: WgpuRenderError| WgpuRenderError::DeviceRequirements(error.to_string());
        #[cfg(not(target_family = "wasm"))]
        if requirements.required_limits != wgpu::Limits::default()
            && !requirements.required_limits.check_limits(&supported_limits)
        {
            return Err(WgpuRenderError::DeviceRequirements(
                "mandatory limits exceed adapter capabilities".into(),
            ));
        }
        if requirements.required_limits == wgpu::Limits::default() {
            requirements.required_limits = resolve_device_limits_for_contract(
                &supported_limits,
                flags,
                info.backend,
                requirements.contract,
                requirements.strict_contract,
            )
            .map_err(incompatible)?;
        } else if requirements.strict_contract
            && requirements.contract != GpuShaderContract::Restricted
        {
            validate_core(&supported_limits, flags).map_err(incompatible)?;
            validate_core(&requirements.required_limits, flags).map_err(incompatible)?;
        }
        #[cfg(not(target_family = "wasm"))]
        {
            validate_native_request(
                &info,
                requirements.required_features,
                supported_features,
                &requirements.required_limits,
            )
            .map_err(incompatible)?;
            requirements.required_features = submission::negotiate_native_material_submission(
                &info,
                optional_features,
                &supported_limits,
                flags,
                env.force_tier1
                    || requirements.max_feature_tier == Some(GpuFeatureTier::DownlevelNoCompute),
                requirements.required_features,
                &mut requirements.required_limits,
            );

            let optional_immediate_size = requirements.optional_immediate_size;
            if optional_immediate_size > requirements.required_limits.max_immediate_size
                && supported_features.contains(wgpu::Features::IMMEDIATES)
                && supported_limits.max_immediate_size >= optional_immediate_size
            {
                requirements
                    .required_features
                    .insert(wgpu::Features::IMMEDIATES);
                requirements.required_limits.max_immediate_size = optional_immediate_size;
            }
        }
        #[cfg(target_family = "wasm")]
        {
            requirements.required_features = web_device_features(
                &requirements,
                supported_features,
                &supported_limits,
                optional_features,
            )
            .map_err(incompatible)?;
        }
        #[cfg(not(target_family = "wasm"))]
        let experimental_features =
            requirements.negotiate_ray_query(info.backend, supported_features, &supported_limits);
        #[cfg(target_family = "wasm")]
        let experimental_features = wgpu::ExperimentalFeatures::disabled();
        #[cfg(not(target_family = "wasm"))]
        let memory_hints = env.resolve_memory_hints(requirements.memory_hints);
        #[cfg(target_family = "wasm")]
        let memory_hints = requirements.memory_hints;
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: Some("nara_render"),
                experimental_features,
                required_features: requirements.required_features,
                required_limits: requirements.required_limits,
                memory_hints,
                ..Default::default()
            })
            .await
            .map_err(|error| WgpuRenderError::Device(error.to_string()))?;

        let binding = Arc::new(DeviceBinding {
            memoryless_attachments: guarantees_memoryless(&adapter.get_info()),
            capabilities: GpuCapabilitiesSummary::capture(
                &adapter,
                &device,
                requirements.max_feature_tier,
            ),
            instance,
            adapter,
            device,
            queue,
            hub: Arc::new(GpuCallbackHub::new(epoch)),
            shared: None,
            #[cfg(feature = "gpu-resource-stats")]
            compute_buffer_creations: AtomicU64::new(0),
            pipeline_cache: OnceLock::new(),
        });
        binding.hub.set_wake_hook(wake);
        let hub = Arc::downgrade(&binding.hub.ingress);
        binding.device.set_device_lost_callback(move |_, _| {
            if let Some(hub) = hub.upgrade() {
                hub.device_lost();
            }
        });
        let hub = Arc::downgrade(&binding.hub.ingress);
        binding
            .device
            .on_uncaptured_error(Arc::new(move |error: wgpu::Error| {
                if let Some(hub) = hub.upgrade() {
                    hub.uncaptured_error(error);
                }
            }));

        let context = Self { binding };
        if let Some(config) = requirements.pipeline_cache.as_ref() {
            context.install_pipeline_cache(config);
        }
        Ok(context)
    }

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

    /// Submits work on the epoch's queue, retaining any same-epoch external images through
    /// verified consumer retirement. The producer must already have submitted its output.
    pub fn submit(
        &self,
        commands: impl IntoIterator<Item = wgpu::CommandBuffer>,
        images: &[WgpuImageOutput],
    ) -> Result<GpuSubmission, WgpuRenderError> {
        let owner = self.owner()?;
        self.collect(&owner)?;
        for image in images {
            image.texture_for_submission(self)?;
        }
        let retained = images
            .iter()
            .cloned()
            .map(|image| Box::new(image) as Box<dyn Send + Sync>)
            .collect();
        self.submit_owned(&owner, commands, retained)
            .map(|(submission, _)| submission)
    }

    pub(super) fn submit_owned(
        &self,
        owner: &GpuBoundary<'_>,
        commands: impl IntoIterator<Item = wgpu::CommandBuffer>,
        retained: Vec<Box<dyn Send + Sync>>,
    ) -> Result<(GpuSubmission, wgpu::SubmissionIndex), WgpuRenderError> {
        let (submission, raw, _) =
            self.submit_owned_with_staging(owner, commands, retained, std::iter::empty())?;
        Ok((submission, raw))
    }

    pub(super) fn submit_owned_with_staging<'a>(
        &self,
        owner: &GpuBoundary<'_>,
        commands: impl IntoIterator<Item = wgpu::CommandBuffer>,
        retained: Vec<Box<dyn Send + Sync>>,
        staging: impl IntoIterator<Item = &'a GpuMapBuffer>,
    ) -> Result<(GpuSubmission, wgpu::SubmissionIndex, StagingMapResults), WgpuRenderError> {
        self.collect(owner)?;
        #[cfg(target_arch = "wasm32")]
        let (commands, proof) = {
            let proof = self.device().create_buffer(&wgpu::BufferDescriptor {
                label: Some("nara_submission_proof"),
                size: 4,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: true,
            });
            proof
                .get_mapped_range_mut(..)
                .map_err(|error| WgpuRenderError::Device(error.to_string()))?
                .copy_from_slice(&[1; 4]);
            proof.unmap();
            let mut encoder = self.create_command_encoder("nara_device_sync");
            encoder.clear_buffer(&proof, 0, None);
            let commands = commands.into_iter().chain([encoder.finish()]);
            (commands, proof)
        };
        owner.check_live()?;
        let submission = owner.reserve_submission(retained)?;
        let ticket = submission.ticket();
        #[cfg(not(target_arch = "wasm32"))]
        let raw = {
            let (raw, error) =
                submit_in_error_scopes(self.device(), || self.queue().submit(commands));
            if let Some(error) = error {
                self.collect(owner)?;
                owner.reject_submission(ticket);
                return Err(error);
            }
            raw
        };
        #[cfg(target_arch = "wasm32")]
        let raw = self.queue().submit(commands);
        // Issue frame staging remaps before completion hooks and WebGPU proof readbacks so
        // staging maps precede proof replies on FIFO browser wire protocols and gate ticket
        // settlement until every upload buffer from this frame is reusable.
        let staging_maps = staging
            .into_iter()
            .map(|buffer| {
                self.map_buffer_inner(owner, &submission, buffer, wgpu::MapMode::Write, true)
            })
            .collect();
        let hub = Arc::downgrade(&self.binding.hub.ingress);
        let completion = submission.clone();
        self.queue().on_submitted_work_done(move || {
            completion.mark_completed();
            if let Some(hub) = hub.upgrade() {
                #[cfg(not(target_arch = "wasm32"))]
                hub.enqueue(GpuEvent::Verified(ticket));
                #[cfg(target_arch = "wasm32")]
                hub.enqueue(GpuEvent::QueueDrained(ticket));
            }
        });
        #[cfg(target_arch = "wasm32")]
        {
            owner.set_web_proof(ticket, proof.clone());
            let hub = Arc::downgrade(&self.binding.hub.ingress);
            proof.map_async(wgpu::MapMode::Read, .., move |result| {
                if let Some(hub) = hub.upgrade() {
                    hub.enqueue(GpuEvent::VerifyWeb {
                        ticket,
                        ok: result.is_ok(),
                    });
                }
            });
        }
        self.collect(owner)?;
        Ok((submission, raw, staging_maps))
    }

    /// Requests a map whose callback result is delivered through the epoch's owner boundary.
    pub fn map_buffer(
        &self,
        submission: &GpuSubmission,
        buffer: &GpuMapBuffer,
        mode: wgpu::MapMode,
    ) -> Result<GpuMap, WgpuRenderError> {
        let owner = self.owner()?;
        self.map_buffer_owned(&owner, submission, buffer, mode)
    }

    pub(super) fn map_buffer_owned(
        &self,
        owner: &GpuBoundary<'_>,
        submission: &GpuSubmission,
        buffer: &GpuMapBuffer,
        mode: wgpu::MapMode,
    ) -> Result<GpuMap, WgpuRenderError> {
        self.map_buffer_inner(owner, submission, buffer, mode, false)
    }

    fn map_buffer_inner(
        &self,
        owner: &GpuBoundary<'_>,
        submission: &GpuSubmission,
        buffer: &GpuMapBuffer,
        mode: wgpu::MapMode,
        gates_submission: bool,
    ) -> Result<GpuMap, WgpuRenderError> {
        self.validate_owner(owner)?;
        let epoch = self.epoch();
        if buffer.epoch != epoch {
            return Err(WgpuRenderError::StaleSubmission);
        }
        let (mapping, map) = if gates_submission {
            owner.reserve_submission_map(submission)?
        } else {
            owner.reserve_map(submission)?
        };
        let hub = Arc::downgrade(&self.binding.hub.ingress);
        buffer.buffer().map_async(mode, .., move |result| {
            if let Some(hub) = hub.upgrade() {
                hub.enqueue(GpuEvent::Mapped {
                    epoch,
                    map,
                    ok: result.is_ok(),
                });
            }
        });
        Ok(mapping)
    }

    pub fn create_map_buffer(&self, descriptor: &wgpu::BufferDescriptor<'_>) -> GpuMapBuffer {
        GpuMapBuffer {
            buffer: self.device().create_buffer(descriptor),
            epoch: self.epoch(),
        }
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

#[cfg(not(target_arch = "wasm32"))]
fn submit_in_error_scopes<T>(
    device: &wgpu::Device,
    submit: impl FnOnce() -> T,
) -> (T, Option<WgpuRenderError>) {
    use std::{
        future::Future,
        pin::pin,
        task::{Context, Poll, Waker},
    };

    let (result, scopes) = capture_gpu_errors(device, submit);
    let mut context = Context::from_waker(Waker::noop());
    let mut error = None;
    for scope in scopes {
        let outcome = match pin!(scope).poll(&mut context) {
            Poll::Ready(error) => error.map(scoped_gpu_error),
            Poll::Pending => Some(WgpuRenderError::Device(
                "native submission error scope pending".into(),
            )),
        };
        error = error.or(outcome);
    }
    (result, error)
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
#[allow(non_upper_case_globals)]
const render_stats_enabled: () = ();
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
/// Returns whether `MULTI_DRAW_INDIRECT_COUNT` is safe to enable on this adapter.
///
/// Mesa Lavapipe's `handle_draw_indirect` does not reset
/// `state->indirect_info.indirect_draw_count`, so a zero-count
/// `vkCmdDrawIndexedIndirectCount` leaks into subsequent `vkCmdDrawIndirect`
/// and `vkCmdDrawIndexedIndirect` calls in the same command buffer.
pub fn supports_safe_multi_draw_indirect_count(info: &wgpu::AdapterInfo) -> bool {
    let is_lavapipe = info.backend == wgpu::Backend::Vulkan
        && info.device_type == wgpu::DeviceType::Cpu
        && (info.driver.eq_ignore_ascii_case("llvmpipe")
            || info.driver.eq_ignore_ascii_case("lavapipe")
            || info.name.to_ascii_lowercase().contains("llvmpipe")
            || info.name.to_ascii_lowercase().contains("lavapipe"));
    !is_lavapipe
}

/// Native GPU overrides include `NARA_WGPU_FORCE_NO_COMPUTE`, `NARA_WGPU_FORCE_FALLBACK` and
/// `NARA_WGPU_MEMORY_SAVING` (each must be `0`, `1`, or unset).
#[cfg(not(target_family = "wasm"))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpuEnvConfig {
    pub force_fallback_adapter: bool,
    pub force_no_compute: bool,
    /// Disable native material submission extensions with NARA_WGPU_FORCE_TIER=1.
    pub force_tier1: bool,
    pub memory_saving: bool,
}

#[cfg(not(target_family = "wasm"))]
impl GpuEnvConfig {
    /// Parses the compute override, `NARA_WGPU_FORCE_FALLBACK` and `NARA_WGPU_MEMORY_SAVING`.
    pub fn from_env() -> Result<Self, WgpuRenderError> {
        Ok(Self {
            force_no_compute: force_no_compute()?,
            force_tier1: parse_force_tier(std::env::var("NARA_WGPU_FORCE_TIER").as_deref())?,
            force_fallback_adapter: parse_env_flag(
                "NARA_WGPU_FORCE_FALLBACK",
                std::env::var("NARA_WGPU_FORCE_FALLBACK").as_deref(),
            )?,
            memory_saving: parse_env_flag(
                "NARA_WGPU_MEMORY_SAVING",
                std::env::var("NARA_WGPU_MEMORY_SAVING").as_deref(),
            )?,
        })
    }

    /// Returns the `wgpu` power preference implied by `force_fallback_adapter`.
    #[must_use]
    pub fn power_preference(self) -> wgpu::PowerPreference {
        power_preference(self.force_fallback_adapter)
    }

    /// Applies `NARA_WGPU_MEMORY_SAVING=1` by upgrading default `Performance` hints to
    /// `MemoryUsage` while preserving explicit `MemoryUsage` or `Manual` hints.
    #[must_use]
    pub fn resolve_memory_hints(self, requested: wgpu::MemoryHints) -> wgpu::MemoryHints {
        if self.memory_saving && matches!(requested, wgpu::MemoryHints::Performance) {
            wgpu::MemoryHints::MemoryUsage
        } else {
            requested
        }
    }
}

#[cfg(not(target_family = "wasm"))]
fn parse_force_tier(value: Result<&str, &std::env::VarError>) -> Result<bool, WgpuRenderError> {
    match value {
        Ok("1") => Ok(true),
        Ok("auto") | Err(std::env::VarError::NotPresent) => Ok(false),
        _ => Err(WgpuRenderError::Device(
            "NARA_WGPU_FORCE_TIER must be 1 or unset".into(),
        )),
    }
}

#[cfg(not(target_family = "wasm"))]
fn force_no_compute() -> Result<bool, WgpuRenderError> {
    const NAME: &str = "NARA_WGPU_FORCE_NO_COMPUTE";
    parse_env_flag(NAME, std::env::var(NAME).as_deref())
}

#[cfg(not(target_family = "wasm"))]
fn parse_env_flag(
    name: &str,
    value: Result<&str, &std::env::VarError>,
) -> Result<bool, WgpuRenderError> {
    match value {
        Ok("1") => Ok(true),
        Ok("0") | Err(std::env::VarError::NotPresent) => Ok(false),
        _ => Err(WgpuRenderError::Device(format!(
            "{name} must be either 0 or 1"
        ))),
    }
}

/// Raw native adapter/device tuple returned by [`request_native_device_raw`].
#[cfg(not(target_family = "wasm"))]
pub type NativeDeviceBundle = (
    wgpu::Adapter,
    wgpu::Device,
    wgpu::Queue,
    wgpu::Features,
    wgpu::Limits,
);

/// Requests a native `wgpu` adapter and device using Nara's [`GpuEnvConfig`] contract.
///
/// Intended for host shells (such as `nara_editor`) that must attach their own error/device-loss
/// callbacks onto `device` before wrapping it into a [`GpuContext`].
#[cfg(not(target_family = "wasm"))]
pub fn request_native_device_raw(
    instance: &wgpu::Instance,
    fallback_on_failure: bool,
    label: &str,
    configure: impl FnOnce(&wgpu::Adapter) -> (wgpu::Features, wgpu::Limits),
    memory_hints: wgpu::MemoryHints,
) -> Result<NativeDeviceBundle, WgpuRenderError> {
    let env = GpuEnvConfig::from_env()?;
    let primary = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: env.power_preference(),
        compatible_surface: None,
        force_fallback_adapter: env.force_fallback_adapter,
        ..Default::default()
    }));
    let adapter = match primary {
        Ok(adapter) => adapter,
        Err(error) if fallback_on_failure && !env.force_fallback_adapter => {
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::LowPower,
                compatible_surface: None,
                force_fallback_adapter: true,
                ..Default::default()
            }))
            .map_err(|_| WgpuRenderError::Device(error.to_string()))?
        }
        Err(error) => return Err(WgpuRenderError::Device(error.to_string())),
    };
    let (mut required_features, mut required_limits) = configure(&adapter);
    validate_native_request(
        &adapter.get_info(),
        required_features,
        adapter.features(),
        &required_limits,
    )?;
    required_features = submission::negotiate_native_material_submission(
        &adapter.get_info(),
        adapter.features() & submission::material_features(),
        &adapter.limits(),
        adapter.get_downlevel_capabilities().flags,
        env.force_tier1 || env.force_no_compute,
        required_features,
        &mut required_limits,
    );
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some(label),
        required_features,
        required_limits: required_limits.clone(),
        memory_hints: env.resolve_memory_hints(memory_hints),
        ..Default::default()
    }))
    .map_err(|error| WgpuRenderError::Device(error.to_string()))?;
    Ok((adapter, device, queue, required_features, required_limits))
}

#[cfg(not(target_family = "wasm"))]
fn power_preference(force_fallback_adapter: bool) -> wgpu::PowerPreference {
    if force_fallback_adapter {
        wgpu::PowerPreference::None
    } else {
        wgpu::PowerPreference::from_env().unwrap_or(wgpu::PowerPreference::HighPerformance)
    }
}

/// Maps enabled `wgpu::Features` to GPU-free [`nara_asset::TextureCapabilities`].
#[must_use]
pub fn texture_capabilities_from_features(
    features: wgpu::Features,
) -> nara_asset::TextureCapabilities {
    nara_asset::TextureCapabilities {
        bc: features.contains(wgpu::Features::TEXTURE_COMPRESSION_BC),
        astc: features.contains(wgpu::Features::TEXTURE_COMPRESSION_ASTC),
        etc2: features.contains(wgpu::Features::TEXTURE_COMPRESSION_ETC2),
    }
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn degraded_features_only_include_explicitly_required_timestamps() {
    let supported =
        wgpu::Features::TIMESTAMP_QUERY | wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS;
    for required_features in [wgpu::Features::empty(), wgpu::Features::TIMESTAMP_QUERY] {
        let req = GpuDeviceRequirements {
            required_features,
            allow_auto_optional_features: false,
            optional_features: wgpu::Features::empty(),
            ..Default::default()
        };
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
        desc.backends = wgpu::Backends::NOOP;
        desc.backend_options.noop = wgpu::NoopBackendOptions::enabled();
        desc.backend_options.noop.features = Some(supported);
        let gpu =
            GpuContext::request_with_requirements(wgpu::Instance::new(desc), None, req).unwrap();
        assert_eq!(gpu.device().features(), required_features);
    }
}
