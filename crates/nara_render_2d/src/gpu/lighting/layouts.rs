//! Lighting layouts shared by view selection, pipeline construction and budget tests.
use super::*;
use crate::gpu::admission::{compute, storage};
use nara_render_core::gpu::DeviceCapabilityLimits;

pub(super) const FRAGMENT: LayoutEntries = LayoutEntries(wgpu::ShaderStages::FRAGMENT);
pub(super) const COMPUTE: LayoutEntries = LayoutEntries(wgpu::ShaderStages::COMPUTE);
pub(super) const FLOAT: wgpu::BindingType = LayoutEntries::sampled(
    wgpu::TextureSampleType::Float { filterable: false },
    wgpu::TextureViewDimension::D2,
    false,
);
// The untyped view buffers keep their minimum binding sizes shader-defined.
pub(super) const UNIFORM: wgpu::BindingType = LayoutEntries::uniform::<()>(false);
pub(super) const READ_STORAGE: wgpu::BindingType = LayoutEntries::storage::<()>(true, false);

pub(in crate::gpu) fn normal_entries(tier: LightingTier) -> Vec<wgpu::BindGroupLayoutEntry> {
    let mut entries = lighting_entries(tier);
    if tier == LightingTier::Tiled {
        entries.push(FRAGMENT.at(GI, GI_ARRAY));
    }
    entries.extend([
        FRAGMENT.at(0, LayoutEntries::uniform::<LightingDraw2d>(true)),
        texture_layout_entry(NORMAL),
        texture_layout_entry(SPECULAR),
        texture_layout_entry(MASK),
    ]);
    entries
}

pub(super) fn composite_entries(tier: LightingTier) -> Vec<wgpu::BindGroupLayoutEntry> {
    let mut entries = lighting_entries(tier);
    entries.extend([FRAGMENT.at(0, FLOAT), FRAGMENT.at(2, FLOAT)]);
    entries
}

pub(super) fn unlit_entries() -> [wgpu::BindGroupLayoutEntry; 1] {
    [FRAGMENT.at(0, FLOAT)]
}

pub(super) fn composite_alpha_entries() -> [wgpu::BindGroupLayoutEntry; 1] {
    [FRAGMENT.at(6, FLOAT)]
}

pub(super) fn lighting_entries(tier: LightingTier) -> Vec<wgpu::BindGroupLayoutEntry> {
    let mut entries = vec![FRAGMENT.at(1, UNIFORM), FRAGMENT.at(8, FLOAT)];
    if tier == LightingTier::Raster {
        let records = LayoutEntries::sampled(
            wgpu::TextureSampleType::Uint,
            wgpu::TextureViewDimension::D2,
            false,
        );
        entries.extend([FRAGMENT.at(3, records), FRAGMENT.at(7, records)]);
    } else {
        entries.extend([
            FRAGMENT.at(3, READ_STORAGE),
            FRAGMENT.at(4, READ_STORAGE),
            FRAGMENT.at(5, FLOAT),
            FRAGMENT.at(7, READ_STORAGE),
        ]);
    }
    entries
}

pub(super) fn bin_entries() -> [wgpu::BindGroupLayoutEntry; 3] {
    [
        COMPUTE.at(1, UNIFORM),
        COMPUTE.at(3, READ_STORAGE),
        COMPUTE.at(4, LayoutEntries::storage::<()>(false, false)),
    ]
}

pub(super) fn shadow_entries() -> (
    [wgpu::BindGroupLayoutEntry; 3],
    [wgpu::BindGroupLayoutEntry; 4],
    [wgpu::BindGroupLayoutEntry; 3],
) {
    let output = |format| {
        LayoutEntries::storage_texture(
            wgpu::StorageTextureAccess::WriteOnly,
            format,
            wgpu::TextureViewDimension::D2,
        )
    };
    let params = COMPUTE.at(1, UNIFORM);
    let dest = COMPUTE.at(3, output(SEED_FORMAT));
    let source = COMPUTE.at(4, FLOAT);
    (
        [COMPUTE.at(0, READ_STORAGE), params, dest],
        [params, dest, source, COMPUTE.at(5, UNIFORM)],
        [params, source, COMPUTE.at(6, output(DISTANCE_FORMAT))],
    )
}

pub(in crate::gpu::lighting) fn raster_composite_supported(caps: &DeviceCapabilityLimits) -> bool {
    use nara_render_core::gpu::{PipelineRequirements, PipelineRequirementsExt};
    PipelineRequirements::from_bind_group_layouts(&[&composite_entries(LightingTier::Raster)])
        .check(caps)
        .is_ok()
}

pub(in crate::gpu::lighting) fn tiled_supported(
    caps: &DeviceCapabilityLimits,
    formats: impl Fn(wgpu::TextureFormat) -> wgpu::TextureFormatFeatures,
) -> bool {
    use crate::shader::builtin::{
        SHADOW_FIELD_2D_EVALUATE_REFLECTION, SHADOW_FIELD_2D_FLOOD_REFLECTION,
        SHADOW_FIELD_2D_SEED_REFLECTION, TILED_LIGHTS_2D_BIN_LIGHTS_REFLECTION,
    };
    let (seed, flood, evaluate) = shadow_entries();
    [
        (
            bin_entries().as_slice(),
            TILED_LIGHTS_2D_BIN_LIGHTS_REFLECTION,
        ),
        (&seed, SHADOW_FIELD_2D_SEED_REFLECTION),
        (&flood, SHADOW_FIELD_2D_FLOOD_REFLECTION),
        (&evaluate, SHADOW_FIELD_2D_EVALUATE_REFLECTION),
    ]
    .into_iter()
    .all(|(entries, entry)| {
        compute(entries, &entry).check(caps).is_ok() && storage(entries, &formats)
    })
}
