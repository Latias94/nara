use super::*;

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

pub(super) fn device_supports_msaa_4x(
    adapter: &wgpu::Adapter,
    features: wgpu::Features,
    format: wgpu::TextureFormat,
) -> bool {
    let caps = crate::gpu::texture_cache::device_format_features(adapter, features, format);
    supports_attachment(4, features, format, caps)
}

pub(super) fn supports_attachment(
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

pub(super) fn supports_sample_count(
    samples: u32,
    format: wgpu::TextureFormat,
    flags: wgpu::TextureFormatFeatureFlags,
) -> bool {
    flags.sample_count_supported(samples)
        && (samples == 1
            || format.is_depth_stencil_format()
            || flags.contains(wgpu::TextureFormatFeatureFlags::MULTISAMPLE_RESOLVE))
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

    pub(super) fn capture(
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

    pub(super) fn derive(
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

pub(super) fn guarantees_memoryless(info: &wgpu::AdapterInfo) -> bool {
    // Vulkan may fall back to ordinary memory for a particular image.
    info.backend == wgpu::Backend::Metal && info.transient_saves_memory == Some(true)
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
