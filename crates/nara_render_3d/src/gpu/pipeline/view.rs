use crate::gpu::bindings;
use nara_pbr_shader::{
    CLOUD_SHADOW_BINDING, Material3dViewResources, WIND_NOISE_BINDING, WIND_SAMPLER_BINDING,
};

use super::{
    MaterialLayoutTier, PassPipeline, Pipelines, buffer_entry, depth_texture_entry, storage_entry,
};
use crate::gpu::{
    fog::froxel_lut_layout,
    frame::{SHADOW_UNIFORM_SIZE, SURFACE_VIEW_BINDING, SurfaceView},
    ibl::{ProbeBufferLayout, VIEW_LAYOUT_ENTRIES},
    instances::DrawData,
    lighting::LightData,
    local_shadows::TileData,
    motion::{self, MotionUniform},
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

    pub(super) fn entries(self) -> Vec<wgpu::BindGroupLayoutEntry> {
        use nara_render_core::gpu::LayoutEntries as L;
        use wgpu::TextureViewDimension::{D2, D2Array};
        const BOTH: wgpu::ShaderStages = wgpu::ShaderStages::VERTEX_FRAGMENT;
        const VERTEX: wgpu::ShaderStages = wgpu::ShaderStages::VERTEX;
        const FRAGMENT: wgpu::ShaderStages = wgpu::ShaderStages::FRAGMENT;
        const UNIFORM: wgpu::BufferBindingType = wgpu::BufferBindingType::Uniform;
        let mut entries = vec![buffer_entry::<ViewData>(0, BOTH, UNIFORM)];
        if self.lit() {
            entries.extend([
                storage_entry::<LightData>(1, FRAGMENT),
                depth_texture_entry(4, D2Array),
                wgpu::BindGroupLayoutEntry {
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Comparison),
                    ..sampler_layout_entry(5)
                },
                depth_texture_entry(7, D2),
                storage_entry::<TileData>(8, FRAGMENT),
            ]);
            entries.extend(VIEW_LAYOUT_ENTRIES);
            entries.extend([
                storage_entry::<u32>(13, FRAGMENT),
                L(FRAGMENT).at(
                    15,
                    L::sampled(
                        wgpu::TextureSampleType::Float { filterable: true },
                        D2Array,
                        false,
                    ),
                ),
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
        if self.mrt_velocity() || self.pass == PbrViewPass::Motion {
            entries.extend([
                buffer_entry::<MotionUniform>(motion::VIEW_BINDING, BOTH, UNIFORM),
                storage_entry::<DrawData>(motion::POSE_BINDING, VERTEX),
                storage_entry::<[[f32; 4]; 4]>(motion::JOINT_BINDING, VERTEX),
            ]);
        } else if self.pass == PbrViewPass::Shadow {
            entries.push(L(BOTH).at(6, L::uniform::<[u8; SHADOW_UNIFORM_SIZE as usize]>(true)));
        }
        if self.cloud_shadow {
            // Cloud coverage and IBL share the filtering clamp sampler at binding 12.
            entries.push(texture_layout_entry(CLOUD_SHADOW_BINDING));
        }
        if self.wind_field {
            entries.push(L(VERTEX).at(WIND_NOISE_BINDING, texture_layout_entry(0).ty));
            entries.push(L(VERTEX).at(WIND_SAMPLER_BINDING, sampler_layout_entry(0).ty));
        }
        entries
    }
}

/// Entries of the scene lighting layout supplied to render features.
pub fn scene_lighting_layout_entries() -> Vec<wgpu::BindGroupLayoutEntry> {
    PbrViewLayoutKey::LIT.entries()
}

impl Pipelines {
    pub(in crate::gpu) fn scene_layout(&self) -> Option<&wgpu::BindGroupLayout> {
        use nara_render_core::gpu::{PipelineRequirements, PipelineRequirementsExt};
        let entries = scene_lighting_layout_entries();
        use crate::gpu::binding_budget::{formats, storage};
        storage(&entries, |f| formats(&self.gpu, f)).ok()?;
        PipelineRequirements::from_bind_group_layouts(&[&entries])
            .check(&self.limits)
            .ok()
            .map(|_| self.view_layout(PbrViewLayoutKey::LIT))
    }
    pub(in crate::gpu) fn view_layout(&self, key: PbrViewLayoutKey) -> &wgpu::BindGroupLayout {
        self.view_layouts[key.index()]
            .get_or_init(|| bindings::layout(&self.device, "nara_3d_pbr_view", &key.entries()))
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
            Self::Mesh(..) | Self::SurfaceReplay(..) | Self::MToonOutline(..) => {
                let transmission = transmission && matches!(self, Self::Mesh(..));
                let unlit = tier == MaterialLayoutTier::UnlitCustom;
                match (transmission, unlit, self.mrt().velocity) {
                    (true, _, true) => PbrViewPass::TransmissionMotion,
                    (true, _, false) => PbrViewPass::Transmission,
                    (_, true, true) => PbrViewPass::UnlitMotion,
                    (_, true, false) => PbrViewPass::Unlit,
                    (_, false, true) => PbrViewPass::LitMotion,
                    (_, false, false) => PbrViewPass::Lit,
                }
            }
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
