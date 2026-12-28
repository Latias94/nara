use nara_pbr_shader::{
    CLOUD_SHADOW_BINDING, Material3dViewResources, WIND_NOISE_BINDING, WIND_SAMPLER_BINDING,
};

use super::{
    MaterialLayoutTier, PassPipeline, Pipelines, buffer_entry, depth_texture_entry, storage_entry,
};
use crate::gpu::{
    fog::froxel_lut_layout,
    frame::{SHADOW_UNIFORM_SIZE, SURFACE_VIEW_BINDING, SurfaceView},
    ibl::VIEW_LAYOUT_ENTRIES,
    instances::DrawData,
    lighting::LightData,
    local_shadows::TileData,
    motion::{self, MotionUniform},
    reflections::ProbeBufferLayout,
    scene::ViewData,
};
use nara_render_core::gpu::{sampler_layout_entry, texture_layout_entry};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(in crate::gpu) enum PbrViewPass {
    Lit,
    Unlit,
    Transmission,
    Depth,
    TransmissionMotion,
    LitMotion,
    UnlitMotion,
    Motion,
    Shadow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(in crate::gpu) struct PbrViewLayoutKey {
    pub(in crate::gpu) pass: PbrViewPass,
    pub(in crate::gpu) cloud_shadow: bool,
    pub(in crate::gpu) wind_field: bool,
}

impl PbrViewLayoutKey {
    pub(in crate::gpu) const COUNT: usize = 4 * (PbrViewPass::Shadow as usize + 1);
    pub(in crate::gpu) const LIT: Self = Self::new(PbrViewPass::Lit, false, false);

    pub(in crate::gpu) const fn new(
        pass: PbrViewPass,
        cloud_shadow: bool,
        wind_field: bool,
    ) -> Self {
        Self {
            pass,
            cloud_shadow,
            wind_field,
        }
    }

    pub(in crate::gpu) fn index(self) -> usize {
        self.pass as usize * 4 + usize::from(self.cloud_shadow) + 2 * usize::from(self.wind_field)
    }

    pub(in crate::gpu) fn lit(self) -> bool {
        matches!(
            self.pass,
            PbrViewPass::Lit
                | PbrViewPass::LitMotion
                | PbrViewPass::Transmission
                | PbrViewPass::TransmissionMotion
        )
    }

    pub(in crate::gpu) fn screen_ao(self) -> bool {
        !matches!(
            self.pass,
            PbrViewPass::Transmission | PbrViewPass::TransmissionMotion
        )
    }

    pub(in crate::gpu) fn shading(self) -> bool {
        self.lit() || matches!(self.pass, PbrViewPass::Unlit | PbrViewPass::UnlitMotion)
    }

    pub(in crate::gpu) fn mrt_velocity(self) -> bool {
        matches!(
            self.pass,
            PbrViewPass::LitMotion | PbrViewPass::UnlitMotion | PbrViewPass::TransmissionMotion
        )
    }

    fn entries(self) -> Vec<wgpu::BindGroupLayoutEntry> {
        const BOTH: wgpu::ShaderStages = wgpu::ShaderStages::VERTEX_FRAGMENT;
        const VERTEX: wgpu::ShaderStages = wgpu::ShaderStages::VERTEX;
        const FRAGMENT: wgpu::ShaderStages = wgpu::ShaderStages::FRAGMENT;
        const UNIFORM: wgpu::BufferBindingType = wgpu::BufferBindingType::Uniform;
        let mut entries = vec![buffer_entry::<ViewData>(0, BOTH, UNIFORM)];
        if self.lit() {
            entries.extend([
                storage_entry::<LightData>(1, FRAGMENT),
                depth_texture_entry(4, wgpu::TextureViewDimension::D2Array),
                wgpu::BindGroupLayoutEntry {
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Comparison),
                    ..sampler_layout_entry(5)
                },
                depth_texture_entry(7, wgpu::TextureViewDimension::D2),
                storage_entry::<TileData>(8, FRAGMENT),
            ]);
            entries.extend(VIEW_LAYOUT_ENTRIES);
            entries.extend([
                storage_entry::<u32>(13, FRAGMENT),
                wgpu::BindGroupLayoutEntry {
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2Array,
                        multisampled: false,
                    },
                    ..texture_layout_entry(15)
                },
                storage_entry::<ProbeBufferLayout>(16, FRAGMENT),
                crate::contact_shadow_layout(25),
            ]);
            if self.screen_ao() {
                entries.push(texture_layout_entry(14));
            }
        }
        if self.shading() {
            entries.extend([
                froxel_lut_layout(21),
                buffer_entry::<SurfaceView>(SURFACE_VIEW_BINDING, FRAGMENT, UNIFORM),
            ]);
        }
        match self.pass {
            PbrViewPass::Motion
            | PbrViewPass::LitMotion
            | PbrViewPass::UnlitMotion
            | PbrViewPass::TransmissionMotion => entries.extend([
                buffer_entry::<MotionUniform>(motion::VIEW_BINDING, BOTH, UNIFORM),
                storage_entry::<DrawData>(motion::POSE_BINDING, VERTEX),
                storage_entry::<[[f32; 4]; 4]>(motion::JOINT_BINDING, VERTEX),
            ]),
            PbrViewPass::Shadow => entries.push(wgpu::BindGroupLayoutEntry {
                binding: 6,
                visibility: BOTH,
                ty: wgpu::BindingType::Buffer {
                    ty: UNIFORM,
                    has_dynamic_offset: true,
                    min_binding_size: wgpu::BufferSize::new(SHADOW_UNIFORM_SIZE),
                },
                count: None,
            }),
            _ => {}
        }
        if self.cloud_shadow {
            // Cloud coverage and IBL share the filtering clamp sampler at binding 12.
            entries.push(texture_layout_entry(CLOUD_SHADOW_BINDING));
        }
        if self.wind_field {
            entries.extend([
                wgpu::BindGroupLayoutEntry {
                    visibility: VERTEX,
                    ..texture_layout_entry(WIND_NOISE_BINDING)
                },
                wgpu::BindGroupLayoutEntry {
                    visibility: VERTEX,
                    ..sampler_layout_entry(WIND_SAMPLER_BINDING)
                },
            ]);
        }
        entries
    }
}

/// Entries of the scene lighting layout supplied to render features.
pub fn scene_lighting_layout_entries() -> Vec<wgpu::BindGroupLayoutEntry> {
    PbrViewLayoutKey::LIT.entries()
}

impl Pipelines {
    pub(in crate::gpu) fn view_layout(&self, key: PbrViewLayoutKey) -> &wgpu::BindGroupLayout {
        self.view_layouts[key.index()].get_or_init(|| {
            self.device
                .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("nara_3d_pbr_view"),
                    entries: &key.entries(),
                })
        })
    }
}

impl PassPipeline {
    pub(super) fn view_key(
        self,
        tier: MaterialLayoutTier,
        resources: Material3dViewResources,
        transmission: bool,
    ) -> PbrViewLayoutKey {
        let shape = match self {
            Self::Mesh(..) if transmission && self.mrt().velocity => {
                PbrViewPass::TransmissionMotion
            }
            Self::Mesh(..) if self.mrt().velocity => match tier {
                MaterialLayoutTier::UnlitCustom => PbrViewPass::UnlitMotion,
                MaterialLayoutTier::FullPbr
                | MaterialLayoutTier::LeanPbr
                | MaterialLayoutTier::MToon => PbrViewPass::LitMotion,
            },
            Self::Mesh(..) if transmission => PbrViewPass::Transmission,
            Self::Mesh(..) | Self::SurfaceReplay(..) | Self::MToonOutline(..) => match tier {
                MaterialLayoutTier::FullPbr
                | MaterialLayoutTier::LeanPbr
                | MaterialLayoutTier::MToon => PbrViewPass::Lit,
                MaterialLayoutTier::UnlitCustom => PbrViewPass::Unlit,
            },
            Self::Motion(..) => PbrViewPass::Motion,
            Self::Shadow(..) => PbrViewPass::Shadow,
            _ => PbrViewPass::Depth,
        };
        let mut key = PbrViewLayoutKey::new(shape, false, resources.wind_field);
        key.cloud_shadow = tier != MaterialLayoutTier::UnlitCustom
            && key.lit()
            && !resources.cloud_slot_occupied
            && (self.has_cloud() || resources.cloud_shadow);
        key
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/gpu/pipeline/view.rs"]
mod tests;
