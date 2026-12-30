use wgpu::{Features, Limits};

pub const MAX_TEXTURE_BINDING_ARRAY_ELEMENTS: u32 = 4_096;
pub const MAX_SAMPLER_BINDING_ARRAY_ELEMENTS: u32 = 16;
pub const MIN_TEXTURE_BINDING_ARRAY_ELEMENTS: u32 = 16;
pub const MIN_SAMPLER_BINDING_ARRAY_ELEMENTS: u32 = 16;

pub(super) fn array_features() -> Features {
    Features::TEXTURE_BINDING_ARRAY
        | Features::SAMPLED_TEXTURE_AND_STORAGE_BUFFER_ARRAY_NON_UNIFORM_INDEXING
        | Features::PARTIALLY_BOUND_BINDING_ARRAY
}

/// Independent material submission capabilities of the opened device.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MaterialSubmissionCaps {
    pub contract: super::GpuShaderContract,
    pub texture_binding_array: bool,
    pub max_texture_binding_array_elements: u32,
    pub max_sampler_binding_array_elements: u32,
    pub indirect_first_instance: bool,
    /// Native GPU-driven indirect count draws (`MULTI_DRAW_INDIRECT_COUNT`).
    ///
    /// Tracked orthogonally from bindless arrays and `INDIRECT_FIRST_INSTANCE` because
    /// `wgpu-hal` Metal leaves `draw_indirect_count` / `draw_indexed_indirect_count`
    /// unimplemented (`//TODO`) through at least `wgpu` v31.0.1 / trunk (even though v31 added
    /// `icb::IcbContext` groundwork). Revisit Metal's per-draw indirect loop once upstream
    /// `wgpu` exposes `MULTI_DRAW_INDIRECT_COUNT` via Metal ICBs.
    pub multi_draw_indirect_count: bool,
    pub transient_saves_memory: bool,
}

impl MaterialSubmissionCaps {
    pub(super) fn capture(
        features: Features,
        limits: &Limits,
        transient_saves_memory: bool,
    ) -> Self {
        let textures = limits.max_binding_array_elements_per_shader_stage;
        let samplers = limits.max_binding_array_sampler_elements_per_shader_stage;
        let arrays = features.contains(array_features()) && textures > 0 && samplers > 0;
        Self {
            contract: Default::default(),
            texture_binding_array: arrays,
            max_texture_binding_array_elements: if arrays { textures } else { 0 },
            max_sampler_binding_array_elements: if arrays { samplers } else { 0 },
            indirect_first_instance: features.contains(Features::INDIRECT_FIRST_INSTANCE),
            multi_draw_indirect_count: features.contains(Features::MULTI_DRAW_INDIRECT_COUNT),
            transient_saves_memory,
        }
    }

    #[must_use]
    pub const fn supports_bindless_materials(&self) -> bool {
        self.texture_binding_array
    }
    #[must_use]
    pub const fn supports_shared_indirect_stream(&self) -> bool {
        self.indirect_first_instance
    }
    #[must_use]
    pub const fn supports_native_mdi_count(&self) -> bool {
        self.multi_draw_indirect_count
    }
}

pub(super) fn material_features() -> Features {
    array_features() | Features::INDIRECT_FIRST_INSTANCE | Features::MULTI_DRAW_INDIRECT_COUNT
}

#[cfg(not(target_family = "wasm"))]
pub(super) fn negotiate_native_material_submission(
    info: &wgpu::AdapterInfo,
    supported: Features,
    available: &Limits,
    flags: wgpu::DownlevelFlags,
    disabled: bool,
    required: Features,
    limits: &mut Limits,
) -> Features {
    let arrays = array_features();
    let mut features = required | (supported - material_features());
    let native = !disabled && !super::lacks_compute_storage(flags, available);
    if native {
        features |= supported & Features::INDIRECT_FIRST_INSTANCE;
        if super::supports_safe_multi_draw_indirect_count(info) {
            features |= supported & Features::MULTI_DRAW_INDIRECT_COUNT;
        }
    }
    // Bound descriptor allocation and Metal's per-resource residency work.
    let textures = available.max_binding_array_elements_per_shader_stage;
    let samplers = available.max_binding_array_sampler_elements_per_shader_stage;
    if native
        && supported.contains(arrays)
        && textures >= MIN_TEXTURE_BINDING_ARRAY_ELEMENTS
        && samplers >= MIN_SAMPLER_BINDING_ARRAY_ELEMENTS
    {
        features |= arrays;
        limits.max_binding_array_elements_per_shader_stage = limits
            .max_binding_array_elements_per_shader_stage
            .max(textures.min(MAX_TEXTURE_BINDING_ARRAY_ELEMENTS));
        limits.max_binding_array_sampler_elements_per_shader_stage = limits
            .max_binding_array_sampler_elements_per_shader_stage
            .max(samplers.min(MAX_SAMPLER_BINDING_ARRAY_ELEMENTS));
    }
    features
}
