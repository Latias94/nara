use super::*;

pub(super) fn stable_optional_features(
    supported: wgpu::Features,
    requested: wgpu::Features,
) -> wgpu::Features {
    (supported & requested) - wgpu::Features::all_experimental_mask()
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
    pub(super) fn supported_optional_features(
        &self,
        supported_features: wgpu::Features,
    ) -> wgpu::Features {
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
pub(super) fn web_device_features(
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
