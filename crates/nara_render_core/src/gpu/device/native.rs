use super::*;

pub(super) fn validate_native_request(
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

/// Native GPU overrides include `NARA_WGPU_FORCE_NO_COMPUTE`, `NARA_WGPU_FORCE_FALLBACK` and
/// `NARA_WGPU_MEMORY_SAVING` (each must be `0`, `1`, or unset).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpuEnvConfig {
    pub force_fallback_adapter: bool,
    pub force_no_compute: bool,
    /// Disable native material submission extensions with NARA_WGPU_FORCE_TIER=1.
    pub force_tier1: bool,
    pub memory_saving: bool,
}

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

pub(super) fn parse_force_tier(
    value: Result<&str, &std::env::VarError>,
) -> Result<bool, WgpuRenderError> {
    match value {
        Ok("1") => Ok(true),
        Ok("auto") | Err(std::env::VarError::NotPresent) => Ok(false),
        _ => Err(WgpuRenderError::Device(
            "NARA_WGPU_FORCE_TIER must be 1 or unset".into(),
        )),
    }
}

pub(super) fn force_no_compute() -> Result<bool, WgpuRenderError> {
    const NAME: &str = "NARA_WGPU_FORCE_NO_COMPUTE";
    parse_env_flag(NAME, std::env::var(NAME).as_deref())
}

pub(super) fn parse_env_flag(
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

pub(super) fn power_preference(force_fallback_adapter: bool) -> wgpu::PowerPreference {
    if force_fallback_adapter {
        wgpu::PowerPreference::None
    } else {
        wgpu::PowerPreference::from_env().unwrap_or(wgpu::PowerPreference::HighPerformance)
    }
}
